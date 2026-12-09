//! Single-owner versioned journal. Every acknowledged mutation has crossed file
//! and directory fsync. Spawn and network actions remain separate transactions.
use crate::owner_lock::OwnerLock;
use anyhow::{Context, Result, bail, ensure};
use aq_worker_protocol::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

mod open;
mod source;
pub const STATE_FORMAT: u32 = 4;
pub const MAX_JOURNAL_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_DIRECTIVES_PER_ATTEMPT: usize = 64;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub capacity: Resources,
    pub max_pending_results: usize,
    pub max_pending_bytes: u64,
    pub max_preparing: usize,
    pub minimum_free_disk_bytes: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptRecord {
    pub offer: Offer,
    pub acceptance: AcceptRequest,
    pub acceptance_sent_at_ms: u64,
    pub grant: Option<Grant>,
    pub grant_deadline_ms: Option<u64>,
    pub phase: Phase,
    pub launch_id: Option<Uuid>,
    pub process: Option<ProcessEvidence>,
    pub stop_certainty: StopCertainty,
    pub observation_sequence: u64,
    pub pending_observations: BTreeMap<u64, Observation>,
    pub report: Option<ResultReport>,
    pub result: Option<ResultResponse>,
    pub pending_bytes: u64,
    pub stop_reason: Option<ProcessOutcome>,
    #[serde(default)]
    pub ownership_profile: Option<String>,
    #[serde(default)]
    pub guardian: Option<crate::guardian::GuardianIdentity>,
    #[serde(default)]
    pub start_intent: bool,
    #[serde(default)]
    pub stopped_proof: Option<crate::guardian::GuardianState>,
    #[serde(default)]
    pub unstarted_decline: Option<DeclineRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::source::SourceState>,
}
impl AttemptRecord {
    fn has_protected_resources(&self) -> bool {
        self.phase != Phase::Retired
            || self
                .source
                .as_ref()
                .is_some_and(|s| !s.cache_evicted || self.pending_bytes > 0)
    }
    fn needs_compute(&self) -> bool {
        !matches!(
            self.stop_certainty,
            StopCertainty::ConfirmedStopped | StopCertainty::NotStarted
        ) || self
            .source
            .as_ref()
            .is_some_and(|s| s.operations.values().any(|o| o.result.is_none()))
            || matches!(
                self.phase,
                Phase::Reserved | Phase::Authorized | Phase::Preparing
            )
    }
    fn protected_disk_bytes(&self) -> u64 {
        if self.phase == Phase::Retired {
            self.pending_bytes
        } else {
            self.offer.spec.resources.disk_bytes.max(
                self.pending_bytes
                    .saturating_add(self.source.as_ref().map_or(0, |s| s.workspace_bytes)),
            )
        }
    }
}
pub use aq_session_host::ownership::ProcessEvidence;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub format_version: u32,
    pub identity: NodeIdentity,
    pub inventory_sequence: u64,
    pub attempts: BTreeMap<Uuid, AttemptRecord>,
    pub directive_receipts: BTreeMap<Uuid, DirectiveAck>,
    pub directive_contents: BTreeMap<Uuid, Directive>,
    pub reconciliation_required: bool,
    #[serde(default)]
    pub local_drain: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFault {
    BeforeWrite,
    AfterFileSync,
    AfterRename,
}

pub struct Journal {
    root: PathBuf,
    _owner: OwnerLock,
    state: State,
    limits: Limits,
    next_fault: Option<WriteFault>,
    poisoned: bool,
}
impl Journal {
    pub fn open(root: &Path, identity: NodeIdentity, limits: Limits) -> Result<Self> {
        identity.validate()?;
        limits.capacity.validate()?;
        ensure!(
            limits.max_pending_results > 0
                && limits.max_pending_bytes > 0
                && limits.max_preparing > 0,
            "invalid local limits"
        );
        let owner = open::lock(root)?;
        let state = open::load(&root.join("journal.json"), &identity)?;
        let mut journal = Self {
            root: root.into(),
            _owner: owner,
            state,
            limits,
            next_fault: None,
            poisoned: false,
        };
        let changed_boot = journal.state.identity.boot_id != identity.boot_id;
        journal.transaction(|s| {
            if changed_boot {
                s.identity = identity;
                s.reconciliation_required = s.attempts.values().any(|r| r.phase != Phase::Retired);
            }
            Ok(())
        })?;
        Ok(journal)
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    pub fn limits(&self) -> &Limits {
        &self.limits
    }
    pub fn inject_write_fault(&mut self, fault: WriteFault) {
        self.next_fault = Some(fault);
    }
    pub fn transaction<T>(&mut self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        ensure!(
            !self.poisoned,
            "journal durability uncertain; restart required"
        );
        let mut candidate = self.state.clone();
        let value = f(&mut candidate)?;
        let bytes = serde_json::to_vec(&candidate)?;
        ensure!(
            bytes.len() as u64 <= MAX_JOURNAL_BYTES,
            "journal retained-state byte bound reached"
        );
        let fault = self.next_fault.take();
        let tmp = self.root.join(format!(".journal.{}.tmp", Uuid::new_v4()));
        let result = (|| -> Result<()> {
            if fault == Some(WriteFault::BeforeWrite) {
                bail!("injected full disk before write");
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            if fault == Some(WriteFault::AfterFileSync) {
                bail!("injected failure after file fsync");
            }
            std::fs::rename(&tmp, self.root.join("journal.json"))?;
            // Any subsequent failure is ambiguous: prohibit action until reopened.
            self.poisoned = true;
            if fault == Some(WriteFault::AfterRename) {
                bail!("injected directory sync failure");
            }
            File::open(&self.root)?.sync_all()?;
            Ok(())
        })();
        let _ = std::fs::remove_file(&tmp);
        result?;
        self.state = candidate;
        self.poisoned = false;
        Ok(value)
    }
    pub fn protected_usage(&self) -> Result<Resources> {
        let mut total = Resources {
            slots: 0,
            cpu_millis: 0,
            memory_bytes: 0,
            disk_bytes: 0,
        };
        let mut pools = BTreeMap::new();
        for r in self
            .state
            .attempts
            .values()
            .filter(|r| r.has_protected_resources())
        {
            if r.needs_compute() {
                total.slots = total
                    .slots
                    .checked_add(r.offer.spec.resources.slots)
                    .context("slot accounting overflow")?;
                total.cpu_millis = total
                    .cpu_millis
                    .checked_add(r.offer.spec.resources.cpu_millis)
                    .context("CPU accounting overflow")?;
                total.memory_bytes = total
                    .memory_bytes
                    .checked_add(r.offer.spec.resources.memory_bytes)
                    .context("memory accounting overflow")?;
            }
            total.disk_bytes = total
                .disk_bytes
                .checked_add(r.protected_disk_bytes())
                .context("disk accounting overflow")?;
            if let Some(source) = &r.source
                && !source.cache_evicted
            {
                let key = (source.managed_root.clone(), source.binding.repository_id);
                let bytes = pools.entry(key).or_insert(0u64);
                *bytes = (*bytes).max(source.pool_reservation_bytes);
            }
        }
        for bytes in pools.values() {
            total.disk_bytes = total
                .disk_bytes
                .checked_add(*bytes)
                .context("source pool accounting overflow")?;
        }
        Ok(total)
    }
    pub fn available(&self) -> Result<Resources> {
        let used = self.protected_usage()?;
        let cap = &self.limits.capacity;
        Ok(Resources {
            slots: cap.slots.saturating_sub(used.slots),
            cpu_millis: cap.cpu_millis.saturating_sub(used.cpu_millis),
            memory_bytes: cap.memory_bytes.saturating_sub(used.memory_bytes),
            disk_bytes: cap.disk_bytes.saturating_sub(used.disk_bytes),
        })
    }
}
