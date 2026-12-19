use super::super::hold_code;
use super::super::recover_checkout::terminal_retention;
use super::super::recovery::SourceFailure;
use super::*;
use aq_node_service::session::{check_state_root, lock_state_root};
use aq_worker::native::{
    journal::{Limits, MAX_BYTES, State},
    result::history::ResultHistory,
};
use std::{
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
};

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
#[cfg(test)]
impl Retained {
    pub(super) fn for_test(
        root: PathBuf,
        held: std::fs::File,
        limits: Limits,
        state: State,
    ) -> Self {
        Self {
            root,
            held,
            limits,
            state,
        }
    }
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

fn is_lock_contention(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::WouldBlock)
    }) || format!("{error:#}").contains("native journal already owned")
}

/// Read the published snapshot of `current/journal/journal.json` without taking an exclusive
/// writer lock so a live unrelated occupant or active recovery pass is never disturbed.
fn inspect_current_snapshot(
    current: &Path,
    node_id: Uuid,
    limits: &Limits,
) -> Result<Option<State>> {
    let dir = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(current.join("journal"))
    {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let dir_meta = dir.metadata()?;
    ensure!(
        dir_meta.uid() == unsafe { libc::geteuid() } && dir_meta.mode() & 0o7777 == 0o700,
        "journal root is not private"
    );
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c"journal.json".as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err.into());
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o7777 == 0o600
            && meta.len() <= MAX_BYTES as u64,
        "journal member is not private regular file"
    );
    let mut raw = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut raw)?;
    ensure!(raw.len() <= MAX_BYTES, "journal byte limit");
    let state = Journal::inspect_snapshot(&raw, limits)?;
    ensure!(state.identity.node_id == node_id, "journal_node_mismatch");
    Ok(Some(state))
}

fn named_hold_attempt(reason: &str) -> Option<Option<Uuid>> {
    reason
        .split_once(':')
        .and_then(|(_, rest)| rest.trim_start().strip_prefix("attempt "))
        .map(|field| {
            field
                .split(':')
                .next()
                .and_then(|id| Uuid::parse_str(id.trim()).ok().filter(|id| !id.is_nil()))
        })
}

fn read_attempt_hold(layout: &Layout, root: &Path, binding: &Binding) -> Option<String> {
    if root != layout.current(binding.slot) {
        return None;
    }
    let bytes = terminal_retention::read(&layout.slot_held(binding.slot)).ok()??;
    let text = std::str::from_utf8(&bytes).ok()?;
    match named_hold_attempt(text) {
        Some(Some(id)) if id == binding.attempt_id => Some(text.to_owned()),
        Some(_) => None,
        None if hold_code(text) != "local_recovery" => Some(text.to_owned()),
        None => None,
    }
}

fn read_source_failures(root: &Path, attempt_id: Uuid) -> Option<(SourceFailure, String, bool)> {
    let path = root.join(format!("result-source-{attempt_id}.failures"));
    let bytes = terminal_retention::read(&path).ok()??;
    let saved = std::str::from_utf8(&bytes).ok()?;
    let (_, last) = saved.split_once('\n').unwrap_or((saved, ""));
    let held_tag = last.starts_with("held\n");
    let raw = last.strip_prefix("held\n").unwrap_or(last);
    let (kind, cause) = SourceFailure::saved(raw);
    Some((kind, cause.to_owned(), held_tag))
}

fn is_fenced_cause(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "recovery_blocked",
        "retain_ref",
        "retention_fence",
        "retention fence",
        "fenced",
        "gc outcome unconfirmed",
        "recovery passes used",
        "returned error: 403",
        "returned error: 409",
        "returned error: 423",
        "http 403",
        "http 409",
        "http 423",
        "refused (http 403)",
        "refused (http 409)",
        "refused (http 423)",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn read_attempt_hold_matches(layout: &Layout, root: &Path, binding: &Binding) -> bool {
    read_attempt_hold(layout, root, binding).is_some_and(
        |text| matches!(named_hold_attempt(&text), Some(Some(id)) if id == binding.attempt_id),
    )
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

fn current_has_journal(current: &Path) -> bool {
    current.join("journal/journal.json").exists()
        || current.join("journal/journal.pending").exists()
}

fn check_contended_current(
    layout: &Layout,
    current: &Path,
    binding: &Binding,
    limits: &Limits,
    has_match: bool,
) -> Result<()> {
    let in_progress = || {
        refuse(if has_match {
            "ambiguous_attempt_history"
        } else {
            "recovery_in_progress"
        })
    };
    match inspect_current_snapshot(current, binding.node_id, limits) {
        Ok(Some(state)) => {
            if state.attempts.contains_key(&binding.attempt_id) {
                return Err(in_progress());
            }
            Ok(())
        }
        Ok(None) => {
            if read_attempt_hold_matches(layout, current, binding) {
                return Err(in_progress());
            }
            Ok(())
        }
        Err(_) => {
            if read_attempt_hold_matches(layout, current, binding) {
                return Err(in_progress());
            }
            if has_match {
                return Ok(());
            }
            Err(refuse(if current_has_journal(current) {
                "history_unreadable"
            } else {
                "history_unavailable"
            }))
        }
    }
}

fn classify_missing_result_blocker(
    context: Option<(&Layout, &Path)>,
    binding: &Binding,
    result: Option<&ResultHistory>,
) -> &'static str {
    let hold = context.and_then(|(layout, root)| read_attempt_hold(layout, root, binding));
    let failures = context.and_then(|(_, root)| read_source_failures(root, binding.attempt_id));
    let source_started = result.is_some_and(|r| {
        r.claim.is_some()
            || r.source.checkpoint.is_some()
            || r.source.export.is_some()
            || r.source.transfer.is_some()
            || !r.source.operations.is_empty()
    });
    let source_unretained = source_started
        && result.is_some_and(|r| r.source.pushed.is_none() && r.source.receipt.is_none());
    let source_unknown = result.is_some_and(|r| {
        r.failure == Some(aq_agent_result_local::RecoveryCode::SourceRetentionUnknown)
    });
    let fenced_by_failures = failures.as_ref().is_some_and(|(kind, cause, held_tag)| {
        *kind == SourceFailure::Refused
            || (*held_tag && *kind != SourceFailure::Transient)
            || is_fenced_cause(cause)
    });

    if let Some(held_text) = &hold {
        match hold_code(held_text) {
            "result_source_workspace_missing" => return "result_source_workspace_missing",
            "result_source_workspace_changed" => return "result_source_workspace_changed",
            "copy_back_refused"
            | "credential_in_workspace"
            | "sandbox_absent"
            | "sandbox_ambiguous"
            | "sandbox_staging_unproven"
            | "no_sandbox_executor"
            | "result_scope_absent" => return "local_recovery_held",
            "result_source_retention_failed" => {
                if fenced_by_failures
                    || is_fenced_cause(held_text)
                    || failures
                        .as_ref()
                        .is_some_and(|(kind, _, _)| *kind != SourceFailure::Transient)
                {
                    return "source_retention_fenced";
                }
                return "source_retention_pending";
            }
            "terminal_retention_pending"
            | "terminal_detach_failed"
            | "terminal_retention_journaled" => {
                if fenced_by_failures || is_fenced_cause(held_text) {
                    return "source_retention_fenced";
                }
                return "source_retention_pending";
            }
            "recovery_exhausted" => {
                if fenced_by_failures || is_fenced_cause(held_text) {
                    return "source_retention_fenced";
                }
                if source_unretained || source_unknown {
                    return "source_retention_pending";
                }
                return "local_recovery_held";
            }
            _ => {}
        }
    }

    if fenced_by_failures && (result.is_none() || source_unretained || source_unknown) {
        return "source_retention_fenced";
    }
    if source_unknown || source_unretained {
        return "source_retention_pending";
    }
    if result.is_some_and(|r| r.claim.is_some()) {
        return "result_outbox_missing";
    }
    "result_evidence_missing"
}

fn scan_retained_roots(
    layout: &Layout,
    binding: &Binding,
    limits: &Limits,
    skipped: &mut Vec<SkippedArchive>,
) -> Result<Option<Retained>> {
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
        match root.canonicalize() {
            Ok(canon) if canon == root => {}
            Ok(_) => return Err(refuse("history_path_changed")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(refuse("history_unavailable")),
        }
        let held = match lock_state_root(&root) {
            Ok(held) => held,
            Err(e) if is_not_found(&e) => continue,
            Err(e) if is_lock_contention(&e) => {
                if matches!(
                    inspect_current_snapshot(&root, binding.node_id, limits),
                    Ok(Some(ref state)) if state.attempts.contains_key(&binding.attempt_id)
                ) || root == custody
                {
                    return Err(refuse(if matched.is_some() {
                        "ambiguous_attempt_history"
                    } else {
                        "recovery_in_progress"
                    }));
                }
                let reason = "history_unavailable";
                eprintln!(
                    "receipt recovery: skipping archive {}: {reason}",
                    root.display()
                );
                skipped.push(SkippedArchive { path: root, reason });
                continue;
            }
            Err(_) => return Err(refuse("history_unavailable")),
        };
        // EMPTY archives are polling journals and cannot contain terminal evidence.
        if root.join("EMPTY").exists() {
            continue;
        }
        let state = match Journal::inspect(&root.join("journal"), binding.node_id, limits.clone()) {
            Ok(state) => state,
            Err(e) if is_lock_contention(&e) => {
                drop(held);
                if matches!(
                    inspect_current_snapshot(&root, binding.node_id, limits),
                    Ok(Some(ref state)) if state.attempts.contains_key(&binding.attempt_id)
                ) || root == custody
                {
                    return Err(refuse(if matched.is_some() {
                        "ambiguous_attempt_history"
                    } else {
                        "recovery_in_progress"
                    }));
                }
                let reason = "history_unavailable";
                eprintln!(
                    "receipt recovery: skipping archive {}: {reason}",
                    root.display()
                );
                skipped.push(SkippedArchive { path: root, reason });
                continue;
            }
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
    Ok(matched)
}

pub(super) fn locate(
    layout: &Layout,
    binding: &Binding,
    limits: Limits,
    skipped: &mut Vec<SkippedArchive>,
) -> Result<Retained> {
    let mut matched = scan_retained_roots(layout, binding, &limits, skipped)?;

    // Also inspect `current` so a stopped attempt still held on this slot (e.g. awaiting
    // source retention or terminal detach) is reconciled or reports a typed blocker instead
    // of `archived_attempt_missing` (`stale_attempt`), while never disturbing a reused slot.
    let current = layout.current(binding.slot);
    let mut current_vanished = false;
    match current.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => current_vanished = true,
        Err(_) if matched.is_some() => {}
        Err(_) => return Err(refuse("history_unavailable")),
        Ok(_) => match current.canonicalize() {
            Ok(canon) if canon != current => return Err(refuse("history_path_changed")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => current_vanished = true,
            Err(_) if matched.is_some() => {}
            Err(_) => return Err(refuse("history_unavailable")),
            Ok(_) => match lock_state_root(&current) {
                Ok(held) => {
                    if !current.join("EMPTY").exists() {
                        match Journal::inspect(
                            &current.join("journal"),
                            binding.node_id,
                            limits.clone(),
                        ) {
                            Ok(state) => {
                                if state.attempts.contains_key(&binding.attempt_id) {
                                    if matched.is_some() {
                                        return Err(refuse("ambiguous_attempt_history"));
                                    }
                                    matched = Some(Retained {
                                        root: current,
                                        held,
                                        state,
                                        limits: limits.clone(),
                                    });
                                }
                            }
                            Err(e) if is_lock_contention(&e) => {
                                drop(held);
                                check_contended_current(
                                    layout,
                                    &current,
                                    binding,
                                    &limits,
                                    matched.is_some(),
                                )?;
                            }
                            Err(_) => {
                                if !current.exists() {
                                    current_vanished = true;
                                } else if current_has_journal(&current) && matched.is_none() {
                                    return Err(refuse("history_unreadable"));
                                }
                            }
                        }
                    }
                }
                Err(e) if is_not_found(&e) => current_vanished = true,
                Err(e) if is_lock_contention(&e) => {
                    check_contended_current(layout, &current, binding, &limits, matched.is_some())?;
                }
                Err(_) if matched.is_some() => {}
                Err(_) => return Err(refuse("history_unavailable")),
            },
        },
    }

    if matched.is_none() && current_vanished {
        skipped.clear();
        matched = scan_retained_roots(layout, binding, &limits, skipped)?;
    }

    matched.ok_or_else(|| {
        refuse(if skipped.is_empty() {
            "archived_attempt_missing"
        } else if skipped.iter().any(|s| s.reason == "history_unreadable") {
            "history_unreadable"
        } else {
            skipped[0].reason
        })
    })
}

pub(super) fn plan_for_slot(
    layout: &Layout,
    retained: &Retained,
    binding: Binding,
) -> Result<Plan> {
    plan_core(&retained.state, binding, Some((layout, &retained.root)))
}

#[cfg(test)]
pub(super) fn plan(state: &State, binding: Binding) -> Result<Plan> {
    plan_core(state, binding, None)
}

fn plan_core(state: &State, binding: Binding, context: Option<(&Layout, &Path)>) -> Result<Plan> {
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
    if &host.intent.binding != launch {
        return Err(refuse("launch_or_stop_evidence_conflict"));
    }
    if host.stopped.is_none() {
        return Err(refuse("physical_stop_missing"));
    }
    let mut plan = Plan {
        binding: binding.clone(),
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
    let Some(result) = a.result.as_ref() else {
        return Err(refuse(classify_missing_result_blocker(
            context, &binding, None,
        )));
    };
    result
        .validate()
        .map_err(|_| refuse("result_evidence_conflict"))?;
    let Some(report) = result.report.as_ref() else {
        return Err(refuse(classify_missing_result_blocker(
            context,
            &binding,
            Some(result),
        )));
    };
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
