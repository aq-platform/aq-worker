//! Available inventory is not stop proof. Inspect only this slot's sealed history.
use super::*;
use aq_worker::native::journal::State;

#[derive(Serialize)]
pub(super) struct Evidence {
    pub state: &'static str,
    pub reason: Option<&'static str>,
    pub launched: Option<bool>,
    pub boot_id: Option<Uuid>,
    pub generation: Option<u64>,
    pub journal_revision: Option<u64>,
    pub stop_proof_digest: Option<Digest>,
    pub reused_by_attempt_id: Option<Uuid>,
    pub inventory_stale: Option<bool>,
}

impl Evidence {
    fn unknown() -> Self {
        Self {
            state: "unknown",
            reason: Some("journal_attempt_missing"),
            launched: None,
            boot_id: None,
            generation: None,
            journal_revision: None,
            stop_proof_digest: None,
            reused_by_attempt_id: None,
            inventory_stale: None,
        }
    }
}

// Double-read the sealed revision and verify directory identity. Unlike recovery,
// this does not take the running owner's lock or open a writable journal.
fn snapshot(
    root: &Path,
    query: &DiagnoseHold,
    limits: Limits,
) -> std::result::Result<State, &'static str> {
    use std::os::unix::fs::MetadataExt;
    let before = std::fs::symlink_metadata(root).map_err(|_| "journal_missing")?;
    if !before.is_dir() || root.canonicalize().ok().as_deref() != Some(root) {
        return Err("slot_state_unavailable");
    }
    let path = root.join("journal");
    let first = Journal::inspect(&path, query.node_id, limits.clone())
        .map_err(|e| journal_gap(&path, &e))?;
    let second =
        Journal::inspect(&path, query.node_id, limits).map_err(|e| journal_gap(&path, &e))?;
    let after = std::fs::symlink_metadata(root).map_err(|_| "slot_state_changed")?;
    if before.dev() != after.dev()
        || before.ino() != after.ino()
        || first.revision != second.revision
    {
        return Err("slot_state_changed");
    }
    Ok(second)
}

pub(super) fn observe(query: &DiagnoseHold, layout: &Layout, limits: Limits) -> Evidence {
    let mut evidence = Evidence::unknown();
    let current = layout.current(query.slot);
    let mut roots = vec![current.clone()];
    if let Some(generation) = query.expected_generation {
        let retained = layout.terminal_custody(query.slot, query.expected_attempt_id, generation);
        if retained.exists() {
            roots.push(retained);
        }
    }
    match std::fs::read_dir(layout.archive_dir(query.slot)) {
        Ok(entries) => {
            for (index, entry) in entries.take(257).enumerate() {
                let Ok(entry) = entry else {
                    evidence.reason = Some("journal_unreadable");
                    return evidence;
                };
                if index == 256 {
                    evidence.reason = Some("history_scan_limit");
                    return evidence;
                }
                roots.push(entry.path());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            evidence.reason = Some("journal_unreadable");
            return evidence;
        }
    }
    let mut matched = None;
    for root in &roots {
        let journal = match snapshot(root, query, limits.clone()) {
            Ok(journal) => journal,
            Err(gap) => {
                // Missing empty polls are normal, unreadable histories are not proof.
                if root == &current {
                    evidence.reason = Some(gap);
                }
                continue;
            }
        };
        if root == &current {
            evidence.reused_by_attempt_id = journal
                .attempts
                .keys()
                .find(|id| **id != query.expected_attempt_id)
                .copied();
        }
        if journal.attempts.contains_key(&query.expected_attempt_id) {
            if matched.is_some() {
                evidence.reason = Some("ambiguous_attempt_history");
                return evidence;
            }
            matched = Some((root, journal));
        }
    }
    let Some((root, journal)) = matched else {
        return evidence;
    };
    evidence.boot_id = Some(journal.identity.boot_id);
    evidence.journal_revision = Some(journal.revision);
    let attempt = &journal.attempts[&query.expected_attempt_id];
    let generation = attempt
        .reservation
        .offer
        .offered
        .offer
        .binding
        .assignment_generation;
    evidence.generation = Some(generation);
    if query.expected_boot_id != Some(journal.identity.boot_id) {
        evidence.reason = Some("expected_boot_mismatch");
        return evidence;
    }
    if query.expected_generation != Some(generation) {
        evidence.reason = Some("expected_generation_mismatch");
        return evidence;
    }
    let host = attempt.native_host.as_ref();
    // No host record cannot exclude a launch that failed before journaling.
    evidence.launched =
        host.and_then(|h| (h.running.is_some() || h.stopped.is_some()).then_some(true));
    let stop = host
        .and_then(|h| h.stopped.as_ref())
        .map(|s| s.proof_digest.clone());
    let live = host.is_some_and(|h| {
        h.stopped.is_none()
            && h.guardian.as_ref().is_some_and(|guardian| {
                aq_session_host::SessionHost::observe_existing(&h.intent.host_root, guardian)
                    .is_ok()
            })
    });
    // Revalidate after observing the host and after any slot reuse/rename.
    if !matches!(snapshot(root, query, limits), Ok(after) if after.revision == journal.revision)
        || !matches!(
            terminal_retention::read(&layout.slot_held(query.slot)),
            Ok(None)
        )
    {
        evidence.reason = Some("slot_state_changed");
        return evidence;
    }
    if live {
        evidence.launched = Some(true);
    }
    evidence.state = state(stop.as_ref(), live);
    // This compares the available inventory claim with unresolved journal custody,
    // independently of whether the process tree can currently be observed.
    evidence.inventory_stale = if root == &current {
        Some(stop.is_none())
    } else {
        live.then_some(true)
    };
    evidence.stop_proof_digest = stop;
    evidence.reason = (evidence.state == "unknown").then_some("physical_stop_missing");
    evidence
}

fn state(stop: Option<&Digest>, live: bool) -> &'static str {
    if stop.is_some() {
        "stopped"
    } else if live {
        "running"
    } else {
        "unknown"
    }
}

#[cfg(test)]
#[test]
fn available_slot_requires_positive_stop_or_live_observation() {
    assert_eq!(state(None, false), "unknown");
    assert_eq!(state(None, true), "running");
    assert_eq!(state(Some(&Digest::of(b"stop proof")), false), "stopped");
}
