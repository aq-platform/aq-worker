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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnavailableSlot {
    pub slot: u32,
    pub code: String,
    pub since_ms: u64,
}

/// Keep first-observed times per node boot. Repeated recovery passes rewrite
/// the on-disk marker even when the reason is unchanged.
#[derive(Default)]
pub struct SlotHistory(BTreeMap<u32, UnavailableSlot>);

impl SlotHistory {
    pub fn snapshot(
        &mut self,
        node_id: Uuid,
        boot_id: Uuid,
        now: u64,
        holds: BTreeMap<u32, &'static str>,
    ) -> SlotAvailability {
        self.0.retain(|slot, _| holds.contains_key(slot));
        for (slot, code) in holds {
            let entry = self.0.entry(slot).or_insert_with(|| UnavailableSlot {
                slot,
                code: code.into(),
                since_ms: now,
            });
            if entry.code != code {
                entry.code = code.into();
                entry.since_ms = now;
            }
            entry.since_ms = entry.since_ms.min(now);
        }
        SlotAvailability {
            node_id,
            boot_id,
            observed_at_ms: now,
            unavailable: self.0.values().cloned().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_holds_keep_their_age_and_recovered_slots_clear() {
        let (node, boot) = (Uuid::new_v4(), Uuid::new_v4());
        let mut history = SlotHistory::default();
        history.snapshot(
            node,
            boot,
            10,
            [(2, "local_recovery"), (8, "recovery_retry")].into(),
        );
        let report = history.snapshot(node, boot, 20, [(2, "local_recovery")].into());
        assert_eq!(report.unavailable.len(), 1);
        assert_eq!(report.unavailable[0].since_ms, 10);
        let changed = history.snapshot(node, boot, 30, [(2, "copy_back_refused")].into());
        assert_eq!(changed.unavailable[0].since_ms, 30);
        assert!(
            history
                .snapshot(node, boot, 40, BTreeMap::new())
                .unavailable
                .is_empty()
        );
    }
}
