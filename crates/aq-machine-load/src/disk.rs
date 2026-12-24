//! Node storage accounting. Unknown measurements stay absent rather than reporting zero.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskCapacity {
    pub free_bytes: u64,
    pub launch_floor_bytes: Option<u64>,
    pub reclaim_margin_bytes: u64,
    pub disk_below_floor: bool,
    pub usage: DiskUsage,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskUsage {
    pub slot_workspaces: u64,
    pub slot_archives: u64,
    pub kept_refs_objects: Option<u64>,
    pub harness_bundles: u64,
    pub sandbox_images_caches: Option<u64>,
    pub logs: u64,
}

impl DiskCapacity {
    pub fn new(
        free_bytes: u64,
        launch_floor_bytes: Option<u64>,
        reclaim_margin_bytes: u64,
        usage: DiskUsage,
    ) -> Self {
        Self {
            free_bytes,
            launch_floor_bytes,
            reclaim_margin_bytes,
            disk_below_floor: launch_floor_bytes.is_some_and(|floor| free_bytes < floor),
            usage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_reports_numbers_categories_and_floor_boundary() {
        let usage = DiskUsage {
            slot_workspaces: 11,
            slot_archives: 12,
            kept_refs_objects: Some(13),
            harness_bundles: 14,
            sandbox_images_caches: Some(15),
            logs: 16,
        };
        let report = DiskCapacity::new(99, Some(100), 10, usage);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["free_bytes"], 99);
        assert_eq!(json["launch_floor_bytes"], 100);
        assert_eq!(json["disk_below_floor"], true);
        for (category, bytes) in [
            ("slot_workspaces", 11),
            ("slot_archives", 12),
            ("kept_refs_objects", 13),
            ("harness_bundles", 14),
            ("sandbox_images_caches", 15),
            ("logs", 16),
        ] {
            assert_eq!(json["usage"][category], bytes);
        }
        assert!(!DiskCapacity::new(100, Some(100), 10, report.usage.clone()).disk_below_floor);
        assert!(!DiskCapacity::new(99, None, 10, report.usage).disk_below_floor);
    }
}
