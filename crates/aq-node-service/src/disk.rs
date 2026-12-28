//! Reclaim only archives sealed by the native backend after confirmed source retention.
use crate::{Layout, write_private};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::{
    fs,
    path::{Path, PathBuf},
};

const RECEIPTS: &str = "reclaim-receipts.json";
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetainedSource {
    pub attempt: uuid::Uuid,
    pub receipt: serde_json::Value,
}

pub fn seal_archive(path: &Path, receipts: &[RetainedSource]) -> Result<()> {
    if !receipts.is_empty() {
        write_private(&path.join(RECEIPTS), &serde_json::to_vec(receipts)?)?;
    }
    Ok(())
}

fn receipts(path: &Path) -> Option<Vec<RetainedSource>> {
    let marker = path.join(RECEIPTS);
    let meta = fs::symlink_metadata(&marker).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let receipts: Vec<RetainedSource> = serde_json::from_slice(&fs::read(marker).ok()?).ok()?;
    (!receipts.is_empty()
        && receipts
            .iter()
            .all(|r| !r.attempt.is_nil() && r.receipt.is_object()))
    .then_some(receipts)
}

/// Allocated bytes, without following symlinks. Shared/hard-linked files can be counted
/// in more than one category; object pools are reported separately from slot workspaces.
pub fn bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_symlink() {
        return 0;
    }
    let own = meta.blocks().saturating_mul(512);
    if !meta.is_dir() {
        return own;
    }
    own.saturating_add(children(path).iter().map(|p| bytes(p)).sum::<u64>())
}
fn children(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect()
}
pub fn slots(layout: &Layout) -> Vec<PathBuf> {
    let mut slots = children(&layout.state_root.join("slots"));
    for node in children(&layout.state_root.join("nodes")) {
        slots.extend(children(&node.join("slots")));
    }
    slots
        .into_iter()
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
        .collect()
}

pub fn usage(layout: &Layout) -> aq_machine_load::disk::DiskUsage {
    let mut usage = aq_machine_load::disk::DiskUsage::default();
    for slot in slots(layout) {
        usage.slot_workspaces += bytes(&slot.join("current"));
        usage.slot_workspaces += children(&slot)
            .iter()
            .filter(|p| {
                p.file_name().is_some_and(|n| {
                    n == ".terminal-moving" || n.to_string_lossy().starts_with("terminal-")
                })
            })
            .map(|p| bytes(p))
            .sum::<u64>();
        usage.slot_archives += bytes(&slot.join("archive")) + bytes(&slot.join("reconciliation"));
    }
    usage.harness_bundles = bytes(&layout.state_root.join("harnesses"));
    usage.logs = bytes(&layout.state_root.join("logs"))
        + bytes(&layout.state_root.join("attempt-conversations"));
    usage
}

/// Never inspect or delete current, terminal custody, kept Git refs, or unknown archives.
/// A held slot also keeps its archives. The per-archive state lock excludes recovery.
pub fn reclaim_archive(path: &Path) -> Result<bool> {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    }
    let Some(slot) = path.parent().and_then(Path::parent) else {
        return Ok(false);
    };
    if slot.join("held").exists() {
        return Ok(false);
    }
    let Some(receipts) = receipts(path) else {
        return Ok(false);
    };
    let _held = match crate::session::own_state_root(path) {
        Ok(held) => held,
        Err(error)
            if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::NotFound
                )
            }) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let size = bytes(path);
    fs::remove_dir_all(path)?;
    tracing::info!(category = "slot_archives", path = %path.display(), bytes = size,
        retention_receipts = %serde_json::to_string(&receipts)?, "reclaimed retention-confirmed slot data");
    Ok(true)
}

pub fn reclaim(layout: &Layout) -> Result<u32> {
    let mut removed = 0;
    for slot in slots(layout) {
        for path in children(&slot.join("archive")) {
            removed += u32::from(reclaim_archive(&path)?);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reclaim_requires_receipts_and_keeps_held_owed_and_unknown_data() {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout {
            node: None,
            state_root: root.path().into(),
            config_dir: root.path().join("config"),
            runtime_root: root.path().join("run"),
        };
        let proof = [RetainedSource {
            attempt: uuid::Uuid::new_v4(),
            receipt: serde_json::json!({"receipt_id":uuid::Uuid::new_v4()}),
        }];
        for slot in 1..=4 {
            let archive = root.path().join(format!("slots/{slot}/archive/finished"));
            fs::create_dir_all(archive.join("git/workspaces")).unwrap();
            fs::write(archive.join("git/workspaces/source"), vec![0; 8192]).unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&archive, fs::Permissions::from_mode(0o700)).unwrap();
            if slot <= 2 {
                seal_archive(&archive, &proof).unwrap();
            }
            if slot == 2 {
                fs::write(root.path().join("slots/2/held"), "retention hold").unwrap();
            }
            if slot == 3 {
                fs::write(archive.join("owed-push"), "pending").unwrap();
            }
        }
        // Refs are never collected by the slot sweep, including a newly created kept ref.
        let kept_ref = root
            .path()
            .join("repositories/project.git/refs/aq-kept/attempt");
        fs::create_dir_all(kept_ref.parent().unwrap()).unwrap();
        fs::write(&kept_ref, "retained object").unwrap();
        let staging = root.path().join("slots/1/.terminal-moving/git/workspaces");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("source"), vec![0; 8192]).unwrap();
        let before = usage(&layout);
        assert!(before.slot_archives >= 32768);
        assert!(before.slot_workspaces >= 8192);
        assert_eq!(reclaim(&layout).unwrap(), 1);
        assert!(!root.path().join("slots/1/archive/finished").exists());
        for slot in 2..=4 {
            assert!(
                root.path()
                    .join(format!(
                        "slots/{slot}/archive/finished/git/workspaces/source"
                    ))
                    .exists()
            );
        }
        assert_eq!(reclaim(&layout).unwrap(), 0);
        assert!(staging.join("source").exists());
        assert_eq!(fs::read_to_string(kept_ref).unwrap(), "retained object");
    }
}
