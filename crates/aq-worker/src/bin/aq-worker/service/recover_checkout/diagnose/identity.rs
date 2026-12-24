//! Read-only identity projection shared with held-slot machine reports.
use super::*;
use aq_machine_load::slot_availability::HeldSlotIdentity;

pub(in crate::service) fn held_identity(
    layout: &Layout,
    node_id: Uuid,
    slot: u32,
    limits: Option<Limits>,
    reported_code: &str,
) -> HeldSlotIdentity {
    match inspect(layout, node_id, slot, limits, reported_code) {
        Ok(identity) => identity,
        Err(reason) => HeldSlotIdentity::Unknown {
            missing_evidence: reason.into(),
        },
    }
}

fn inspect(
    layout: &Layout,
    node_id: Uuid,
    slot: u32,
    limits: Option<Limits>,
    reported_code: &str,
) -> std::result::Result<HeldSlotIdentity, &'static str> {
    let mut limits = limits.ok_or("native_template_unavailable")?;
    limits.slots = 1;
    let slot_root = layout.slot_state(slot);
    if slot_root.canonicalize().ok().as_ref() != Some(&slot_root) {
        return Err("slot_state_unavailable");
    }
    let marker = layout.slot_held(slot);
    let bytes = terminal_retention::read(&marker)
        .map_err(|_| "hold_unreadable")?
        .ok_or("hold_absent")?;
    let reason = std::str::from_utf8(&bytes).map_err(|_| "hold_unreadable")?;
    if public_code(reason) != reported_code {
        return Err("slot_state_changed");
    }
    let current = layout.current(slot);
    let held = inspect_state_root(&current).map_err(|e| {
        match e.downcast_ref::<std::io::Error>().map(std::io::Error::kind) {
            Some(std::io::ErrorKind::NotFound) => "current_state_missing",
            Some(std::io::ErrorKind::WouldBlock) => "recovery_in_progress",
            _ => "current_state_unavailable",
        }
    })?;
    let root = current.join("journal");
    let journal = Journal::inspect(&root, node_id, limits);
    let unchanged = check_state_root(&current, &held).is_ok()
        && matches!(terminal_retention::read(&marker), Ok(Some(after)) if after == bytes);
    fs2::FileExt::unlock(&held).map_err(|_| "current_state_unavailable")?;
    if !unchanged {
        return Err("slot_state_changed");
    }
    let journal = journal.map_err(|e| journal_gap(&root, &e))?;
    let found = journal
        .attempts
        .values()
        .next()
        .ok_or("journal_attempt_missing")?;
    let binding = &found.reservation.offer.offered.offer.binding;
    Ok(HeldSlotIdentity::Known {
        attempt_id: binding.attempt_id,
        assignment_generation: binding.assignment_generation,
        boot_id: journal.identity.boot_id,
    })
}
