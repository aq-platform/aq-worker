//! Worker-machine/v1 journal coverage for one enrolled node and execution boot.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotAvailability {
    pub node_id: Uuid,
    pub boot_id: Uuid,
    pub observed_at_ms: u64,
    pub unavailable: Vec<UnavailableSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_incidents: Vec<RecoveryIncident>,
}

/// Bounded recovery evidence, independent of whether the slot is now available.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryIncident {
    pub slot: u32,
    pub attempt_id: Option<Uuid>,
    pub archive_id: Option<Uuid>,
    pub code: String,
    pub cause: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnavailableSlot {
    pub slot: u32,
    pub code: String,
    pub since_ms: u64,
    /// The held journal's session, which can precede the reporting boot.
    #[serde(default)]
    pub identity: HeldSlotIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum HeldSlotIdentity {
    Known {
        attempt_id: Uuid,
        assignment_generation: u64,
        boot_id: Uuid,
    },
    Unknown {
        missing_evidence: String,
    },
}

impl Default for HeldSlotIdentity {
    fn default() -> Self {
        Self::Unknown {
            missing_evidence: "identity_not_observed".into(),
        }
    }
}

/// Observations belong to a single node session and start empty on every boot. They are
/// recorded by the supervisor where it refuses or resumes work on a slot, so the reported
/// list is the supervisor's own state.
#[derive(Default)]
pub struct SlotHistory {
    observed: BTreeMap<u32, Option<UnavailableSlot>>,
    last_report: Option<u64>,
    current_failures: BTreeMap<u32, RecoveryIncident>,
    archived_failures: BTreeMap<u32, RecoveryIncident>,
}

impl SlotHistory {
    /// Unknown slots are never available for unattended recovery.
    pub fn observed_available(&self, slot: u32) -> bool {
        matches!(self.observed.get(&slot), Some(None))
    }

    pub fn observe(&mut self, slot: u32, reason: Option<&str>, now: u64) {
        if !(1..=1024).contains(&slot) {
            return;
        }
        if reason.is_none() {
            self.current_failures.remove(&slot);
        }
        let state = self.observed.entry(slot).or_default();
        let code = reason.map(public_code);
        if state.as_ref().map(|s| s.code.as_str()) != code {
            *state = code.map(|code| UnavailableSlot {
                slot,
                code: code.into(),
                since_ms: now,
                identity: HeldSlotIdentity::default(),
            });
        }
    }

    pub fn clear_archive(&mut self, slot: u32) {
        self.archived_failures.remove(&slot);
    }

    pub fn incident(&mut self, incident: RecoveryIncident) {
        let entries = if incident.archive_id.is_some() {
            &mut self.archived_failures
        } else {
            &mut self.current_failures
        };
        entries.insert(incident.slot, incident);
    }

    pub fn snapshot(
        &mut self,
        node_id: Uuid,
        boot_id: Uuid,
        slots: u32,
        now: u64,
    ) -> Option<SlotAvailability> {
        if !(1..=1024).contains(&slots)
            || self.last_report.is_some_and(|last| now <= last)
            || self.observed.range(..=slots).count() != slots as usize
        {
            return None;
        }
        // Coverage is of the advertised slots, but every slot the supervisor refuses work on is
        // listed: a slot above a lowered count keeps its hold (and its loop) until it is
        // released, and the server releases only a slot this list names.
        let unavailable: Vec<_> = self.observed.values().filter_map(Option::clone).collect();
        if unavailable.iter().any(|s| s.since_ms > now) {
            return None;
        }
        self.last_report = Some(now);
        Some(SlotAvailability {
            node_id,
            boot_id,
            observed_at_ms: now,
            unavailable,
            recovery_incidents: self
                .current_failures
                .values()
                .chain(self.archived_failures.values())
                .cloned()
                .collect(),
        })
    }
}

/// Project a private recovery message onto the worker-machine wire allowlist.
pub fn public_code(reason: &str) -> &'static str {
    match reason.split(':').next() {
        Some("sandbox_absent") => "sandbox_absent",
        Some("copy_back_refused") => "copy_back_refused",
        Some("credential_in_workspace") => "credential_in_workspace",
        Some("journal_inconsistent") => "journal_inconsistent",
        Some("journal_unreadable") => "journal_unreadable",
        Some("prepare_disposition_unknown") => "prepare_disposition_unknown",
        Some("recovery_retry") => "recovery_retry",
        Some("observation_refusal") => "observation_refusal",
        Some("recovery_exhausted") => "recovery_exhausted",
        Some("result_source_retention_failed") => "result_source_retention_failed",
        Some("result_source_workspace_missing") => "result_source_workspace_missing",
        Some("result_source_workspace_changed") => "result_source_workspace_changed",
        Some("no_sandbox_executor") => "no_sandbox_executor",
        Some("result_scope_absent") => "result_scope_absent",
        Some("sandbox_ambiguous") => "sandbox_ambiguous",
        Some("sandbox_staging_unproven") => "sandbox_staging_unproven",
        Some("finishing_attempt") => "finishing_attempt",
        _ => "local_recovery",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_complete_coverage_and_preserves_hold_onset() {
        let (node, boot) = (Uuid::new_v4(), Uuid::new_v4());
        let mut h = SlotHistory::default();
        h.observe(2, Some("copy_back_refused: private details"), 5);
        assert!(h.snapshot(node, boot, 2, 7).is_none());
        h.observe(1, None, 8);
        h.observe(2, Some("copy_back_refused: updated message"), 9);
        let report = h.snapshot(node, boot, 2, 10).unwrap();
        assert_eq!(
            report.unavailable,
            vec![UnavailableSlot {
                slot: 2,
                code: "copy_back_refused".into(),
                since_ms: 5,
                identity: HeldSlotIdentity::default(),
            }]
        );
        assert!(h.snapshot(node, boot, 2, 9).is_none());
        h.observe(2, Some("private diagnostic"), 11);
        assert_eq!(
            h.snapshot(node, boot, 2, 12).unwrap().unavailable[0].code,
            "local_recovery"
        );
        h.observe(2, None, 13);
        assert!(
            h.snapshot(node, boot, 2, 14)
                .unwrap()
                .unavailable
                .is_empty()
        );
    }

    #[test]
    fn a_held_slot_above_the_advertised_count_is_still_reported() {
        let (node, boot) = (Uuid::new_v4(), Uuid::new_v4());
        let mut h = SlotHistory::default();
        h.observe(1, None, 1);
        h.observe(2, Some("recovery_exhausted: attempt x: cause"), 2);
        h.observe(3, Some("result_source_retention_failed: attempt y: 403"), 3);
        let report = h.snapshot(node, boot, 2, 4).unwrap();
        let listed: Vec<_> = report
            .unavailable
            .iter()
            .map(|s| (s.slot, s.code.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                (2, "recovery_exhausted"),
                (3, "result_source_retention_failed")
            ]
        );
        h.observe(3, None, 5);
        assert_eq!(h.snapshot(node, boot, 2, 6).unwrap().unavailable.len(), 1);
    }
}
