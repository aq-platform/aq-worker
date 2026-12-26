//! Slot state with unresolved custody is retained until recovery settles it.
use super::*;
use uuid::Uuid;

const RECORD: &str = "reconciliation.json";
const RETRY: &str = "reconciliation-retry";

#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    id: Uuid,
    reason: String,
    attempt_id: Option<Uuid>,
}

impl Layout {
    /// Generations archived with unresolved custody. Nothing prunes them.
    pub fn reconciliation_dir(&self, slot: u32) -> PathBuf {
        self.slot_state(slot).join("reconciliation")
    }

    pub(crate) fn archive_for_reconciliation(
        &self,
        slot: u32,
        attempt_id: Option<Uuid>,
        reason: &str,
    ) -> Result<PathBuf> {
        let current = self.current(slot);
        // A completion bound may have returned while its original owner still
        // drains queued Git/fsync effects. Keep its route and runtime in place.
        let _held = crate::session::own_state_root(&current)?;
        let archived = self.reconciliation_dir(slot);
        private_dir(&archived)?;
        wipe_materials(&current)?;
        let record = Record {
            id: Uuid::new_v4(),
            reason: reason.into(),
            attempt_id,
        };
        write_private(&current.join(RECORD), &serde_json::to_vec(&record)?)?;
        std::fs::File::open(&current)?.sync_all()?;
        let destination = archived.join(record.id.to_string());
        std::fs::rename(&current, &destination)?;
        std::fs::File::open(&archived)?.sync_all()?;
        std::fs::File::open(self.slot_state(slot))?.sync_all()?;
        if let Err(error) = self.remove_slot_runtime(slot) {
            tracing::warn!(slot, %error, "archived slot runtime cleanup deferred");
        }
        Ok(destination)
    }

    pub(crate) fn last_reconciliation(&self, slot: u32) -> Option<(Uuid, Option<Uuid>, String)> {
        let path = dirs(&self.reconciliation_dir(slot))
            .into_iter()
            .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())?;
        let record: Record =
            serde_json::from_slice(&std::fs::read(path.join(RECORD)).ok()?).ok()?;
        Some((record.id, record.attempt_id, record.reason))
    }

    /// Queue a retained generation for its own slot to reconcile when it is idle.
    pub fn request_archived_recovery(&self, slot: u32, archive: Uuid) -> Result<()> {
        let retained = self.reconciliation_dir(slot).join(archive.to_string());
        let record: Record = serde_json::from_slice(&std::fs::read(retained.join(RECORD))?)?;
        ensure!(
            record.id == archive,
            "reconciliation archive identity mismatch"
        );
        write_private(&retained.join(RETRY), b"")?;
        std::fs::File::open(retained)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn restore_requested_recovery(&self, slot: u32) -> Result<bool> {
        let current = self.current(slot);
        if current.exists() {
            return Ok(false);
        }
        let archived = self.reconciliation_dir(slot);
        let mut requested = dirs(&archived);
        requested.sort();
        let Some(path) = requested
            .into_iter()
            .find(|path| path.join(RETRY).is_file())
        else {
            return Ok(false);
        };
        // The request stays visible until the rename. Replaying after an interruption
        // before that boundary just clears the same old pass counts again.
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (name.starts_with("result-source-") || name.starts_with("owed-push-"))
                && name.ends_with(".failures")
            {
                std::fs::remove_file(entry.path())?;
            }
        }
        self.remove_slot_runtime(slot)?;
        std::fs::rename(path, &current)?;
        std::fs::File::open(&archived)?.sync_all()?;
        std::fs::File::open(self.slot_state(slot))?.sync_all()?;
        std::fs::remove_file(current.join(RETRY))?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custody_survives_archive_pruning_and_can_be_queued_again() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout {
            node: None,
            config_dir: temp.path().join("cfg"),
            state_root: temp.path().join("state"),
            runtime_root: temp.path().join("run"),
        };
        let current = layout.current(1);
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("journal"), b"kept journal").unwrap();
        std::fs::write(current.join("result-source-test.failures"), b"5").unwrap();
        let owner = crate::session::own_state_root(&current).unwrap();
        assert!(
            layout
                .archive_for_reconciliation(1, None, "completion pending")
                .is_err()
        );
        assert!(
            current.exists(),
            "a pending source owner keeps its original route"
        );
        assert!(!current.join(RECORD).exists());
        drop(owner);
        let archive = layout
            .archive_for_reconciliation(1, None, "retention failed")
            .unwrap();
        assert!(!current.exists());
        assert_eq!(layout.prune_kept(0, 0).unwrap(), 0);
        let id = archive
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        layout.request_archived_recovery(1, id).unwrap();
        layout.restore_requested_recovery(1).unwrap();
        assert_eq!(
            std::fs::read(current.join("journal")).unwrap(),
            b"kept journal"
        );
        assert!(!current.join("result-source-test.failures").exists());
        assert!(!archive.exists());
    }
}
