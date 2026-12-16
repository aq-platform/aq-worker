use super::*;
use aq_node_service::session::{check_state_root, lock_state_root};
use aq_worker::native::journal::{Limits, State};

fn canonical_digest(value: &impl Serialize) -> Result<Digest> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(Digest::of(&serde_json::to_vec(&value)?))
}

pub(super) struct Retained {
    root: PathBuf,
    held: std::fs::File,
    limits: Limits,
    pub state: State,
}
impl Retained {
    pub fn check(&self) -> Result<()> {
        check_state_root(&self.root, &self.held).map_err(|_| refuse("history_changed"))?;
        let after = Journal::inspect(
            &self.root.join("journal"),
            self.state.identity.node_id,
            self.limits.clone(),
        )
        .map_err(|_| refuse("history_changed"))?;
        if canonical_digest(&after)? != canonical_digest(&self.state)? {
            return Err(refuse("history_changed"));
        }
        Ok(())
    }
}

pub(super) fn locate(
    layout: &Layout,
    binding: &Binding,
    limits: Limits,
    skipped: &mut Vec<SkippedArchive>,
) -> Result<Retained> {
    // Never inspect or lock `current`: an unrelated live occupant is immaterial.
    // Only this node/slot's retained roots can supply original acknowledged history.
    let mut roots = vec![];
    let custody = layout.terminal_custody(binding.slot, binding.attempt_id, binding.generation);
    if custody.try_exists()? {
        roots.push(custody.clone());
    }
    match std::fs::read_dir(layout.archive_dir(binding.slot)) {
        Ok(entries) => {
            for (index, entry) in entries.take(257).enumerate() {
                if index == 256 {
                    return Err(refuse("history_scan_limit"));
                }
                roots.push(entry.map_err(|_| refuse("history_unreadable"))?.path());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(refuse("history_unreadable")),
    }
    let mut matched = None;
    for root in roots {
        if root.canonicalize().ok().as_ref() != Some(&root) {
            return Err(refuse("history_path_changed"));
        }
        let held = lock_state_root(&root).map_err(|_| refuse("history_unavailable"))?;
        // EMPTY archives are polling journals and cannot contain terminal evidence.
        if root.join("EMPTY").exists() {
            continue;
        }
        let state = match Journal::inspect(&root.join("journal"), binding.node_id, limits.clone()) {
            Ok(state) => state,
            Err(_) if root == custody => return Err(refuse("history_unreadable")),
            Err(_) => {
                // Archive names carry no attempt identity. An unreadable archive
                // cannot supply evidence; only a fully validated match can.
                let reason = "history_unreadable";
                // Keep stdout as a single JSON report for the enrolled receiver.
                eprintln!(
                    "receipt recovery: skipping archive {}: {reason}",
                    root.display()
                );
                skipped.push(SkippedArchive { path: root, reason });
                continue;
            }
        };
        if !state.attempts.contains_key(&binding.attempt_id) {
            continue;
        }
        if matched.is_some() {
            return Err(refuse("ambiguous_attempt_history"));
        }
        matched = Some(Retained {
            root,
            held,
            state,
            limits: limits.clone(),
        });
    }
    matched.ok_or_else(|| {
        refuse(if skipped.is_empty() {
            "archived_attempt_missing"
        } else {
            "history_unreadable"
        })
    })
}

pub(super) fn plan(state: &State, binding: Binding) -> Result<Plan> {
    let a = state
        .attempts
        .get(&binding.attempt_id)
        .ok_or_else(|| refuse("archived_attempt_missing"))?;
    let launch = &a.reservation.offer.offered.offer.binding;
    if state.identity.node_id != binding.node_id || launch.attempt_id != binding.attempt_id {
        return Err(refuse("local_identity_conflict"));
    }
    if state.identity.boot_id != binding.boot_id {
        return Err(refuse("local_boot_mismatch"));
    }
    if launch.assignment_generation != binding.generation {
        return Err(refuse("local_generation_mismatch"));
    }
    let host = a
        .native_host
        .as_ref()
        .ok_or_else(|| refuse("launch_evidence_missing"))?;
    if &host.intent.binding != launch || host.stopped.is_none() {
        return Err(refuse("launch_or_stop_evidence_conflict"));
    }
    let mut plan = Plan {
        binding,
        journal_digest: canonical_digest(state)?,
        started_sequence: 0,
        started_request: vec![],
        started_receipt: vec![],
        outboxes: vec![],
    };
    macro_rules! terminal {
        ($t:expr) => {{
            let t = $t;
            let started = t
                .started
                .receipt
                .as_ref()
                .ok_or_else(|| refuse("started_ack_missing"))?;
            started
                .validate_for(&t.started.request)
                .map_err(|_| refuse("started_ack_conflict"))?;
            let q = &t.started.request.original;
            if q.binding != *launch
                || q.operation_id != host.intent.started_operation_id
                || q.launch_id != host.intent.launch_id
                || q.grant_id != host.intent.grant_id
                || q.guardian_id != host.intent.logical_guardian_id
                || q.reservation_id != host.intent.reservation_id
            {
                return Err(refuse("local_started_lineage_conflict"));
            }
            plan.started_sequence = t.started.recorded_revision;
            plan.started_request = serde_json::to_vec(&t.started.request)?;
            plan.started_receipt = serde_json::to_vec(started)?;
            let stop = t
                .stopped
                .as_ref()
                .ok_or_else(|| refuse("stopped_outbox_missing"))?;
            let receipt = stop
                .receipt
                .as_ref()
                .ok_or_else(|| refuse("stopped_ack_missing"))?;
            receipt
                .validate_for(&stop.request)
                .map_err(|_| refuse("stopped_ack_conflict"))?;
            if stop.request.original.evidence.stop_operation_id != host.intent.stopped_operation_id
            {
                return Err(refuse("local_stopped_operation_conflict"));
            }
            let bytes = serde_json::to_vec(&stop.request)?;
            plan.outboxes.push(Outbox {
                kind: Kind::Stopped,
                sequence: stop.recorded_revision,
                digest: Digest::of(&bytes),
                bytes,
                receipt: serde_json::to_vec(receipt)?,
                headers: vec![],
            });
        }};
    }
    match (&host.terminal, &host.refresh_terminal) {
        (Some(t), None) => terminal!(t),
        (None, Some(t)) => terminal!(t),
        _ => return Err(refuse("terminal_profile_conflict")),
    }
    let result = a
        .result
        .as_ref()
        .ok_or_else(|| refuse("result_evidence_missing"))?;
    result
        .validate()
        .map_err(|_| refuse("result_evidence_conflict"))?;
    let report = result
        .report
        .as_ref()
        .ok_or_else(|| refuse("result_outbox_missing"))?;
    let receipt = result
        .receipt
        .as_ref()
        .ok_or_else(|| refuse("result_ack_missing"))?;
    if &report.request.binding != launch || report.bytes != serde_json::to_vec(&report.request)? {
        return Err(refuse("result_outbox_changed"));
    }
    plan.outboxes.push(Outbox {
        kind: Kind::Result,
        sequence: report.recorded_revision,
        digest: Digest::of(&report.bytes),
        bytes: report.bytes.clone(),
        receipt: serde_json::to_vec(receipt)?,
        headers: result.source.pushed_headers(),
    });
    Ok(plan)
}
