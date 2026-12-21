//! Who may run a stopped result's source and report steps: the live original
//! owner, or after a node restart the salvage owner (W4). The salvage owner
//! writes only through `Journal::salvage_result`'s gate and checks the original
//! source directories against the pins the journal recorded at launch.
use super::*;
use crate::native::journal::{Attempt, RecoveryHold};
use crate::{source::GitClient, transfer_client::TransferClient};
use aq_worker_protocol::CentralRetentionReceipt;
use serde::Serialize;
use std::{future::Future, pin::Pin};

type Job<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

pub(super) trait ResultJournal: Sync {
    fn journal<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Job<'_, T>;
}
pub(super) trait StoppedOwner: ResultJournal {
    fn attempt_id(&self) -> Uuid;
    fn verify(&self) -> Result<()>;
    fn roots(&self) -> Arc<roots::SourceRoots>;
    fn git(&self) -> GitClient;
    fn source_lane(&self) -> Result<Option<tokio::sync::SemaphorePermit<'_>>> {
        Ok(None)
    }
}
impl ResultJournal for InputPipeline {
    fn journal<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Job<'_, T> {
        Box::pin(self.storage(move |owner| f(&mut owner.journal)))
    }
}
pub(super) struct Live<'a>(
    pub(super) &'a InputPipeline,
    pub(super) &'a DurableStoppedResult,
);
impl ResultJournal for Live<'_> {
    fn journal<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Job<'_, T> {
        self.0.journal(f)
    }
}
impl StoppedOwner for Live<'_> {
    fn attempt_id(&self) -> Uuid {
        self.1.attempt_id()
    }
    fn verify(&self) -> Result<()> {
        self.1.verify(self.0)
    }
    fn roots(&self) -> Arc<roots::SourceRoots> {
        self.1.custody.roots.clone()
    }
    fn git(&self) -> GitClient {
        self.1.custody.scope.inputs.workspace().git().clone()
    }
    fn source_lane(&self) -> Result<Option<tokio::sync::SemaphorePermit<'_>>> {
        Ok(Some(
            self.0
                .bulk_slots
                .try_acquire()
                .context("native source capture or transfer overloaded")?,
        ))
    }
}

/// The live owner of a stop without a result claim (see [`super::UnclaimedStop`]).
pub(super) struct UnclaimedLive<'a>(pub(super) &'a InputPipeline, pub(super) &'a UnclaimedStop);
impl ResultJournal for UnclaimedLive<'_> {
    fn journal<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Job<'_, T> {
        self.0.journal(f)
    }
}
impl StoppedOwner for UnclaimedLive<'_> {
    fn attempt_id(&self) -> Uuid {
        self.1.attempt_id()
    }
    fn verify(&self) -> Result<()> {
        self.1.verify(self.0)
    }
    fn roots(&self) -> Arc<roots::SourceRoots> {
        self.1.custody.roots.clone()
    }
    fn git(&self) -> GitClient {
        self.1.custody.scope.inputs.workspace().git().clone()
    }
    fn source_lane(&self) -> Result<Option<tokio::sync::SemaphorePermit<'_>>> {
        Ok(Some(
            self.0
                .bulk_slots
                .try_acquire()
                .context("native source capture or transfer overloaded")?,
        ))
    }
}

/// The original source directories of a result, opened after a restart and
/// checked against the journal's launch pins.
pub struct SalvageRoots(Arc<roots::SourceRoots>);
pub fn salvage_roots(h: &ResultHistory) -> Result<SalvageRoots> {
    let roots = roots::SourceRoots::reopen(
        &h.scope.managed_root,
        &h.scope.workspace.path,
        (&h.scope.git_pin, &h.scope.workspace_pin),
    )?;
    Ok(SalvageRoots(Arc::new(roots)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StoppedWorkspaceState {
    Present,
    RecordedPathMissing,
    Unverified,
}

#[derive(Debug, Serialize)]
pub struct StoppedWorkspaceEvidence {
    pub state: StoppedWorkspaceState,
    pub stopped_receipt_digest: Digest,
}

/// Observe launch-pinned source from a validated journal attempt with a physical
/// stop and its acknowledged receipt. The result describes only the recorded
/// path at inspection time. Central retention and alternate custody are separate.
pub fn observe_stopped_workspace(attempt: &Attempt) -> Option<StoppedWorkspaceEvidence> {
    let host = attempt.native_host.as_ref()?;
    host.stopped.as_ref()?;
    let receipt = terminal_retention::stopped_receipt(host)?.artifact().ok()?;
    let result = attempt.result.as_ref()?;
    let state = match salvage_roots(result) {
        Ok(_) => StoppedWorkspaceState::Present,
        Err(error)
            if matches!(
                error.downcast_ref::<RecoveryHold>(),
                Some(RecoveryHold("result_source_workspace_missing", _))
            ) =>
        {
            StoppedWorkspaceState::RecordedPathMissing
        }
        Err(_) => StoppedWorkspaceState::Unverified,
    };
    Some(StoppedWorkspaceEvidence {
        state,
        stopped_receipt_digest: receipt.digest,
    })
}

struct Salvage {
    journal: Arc<Mutex<Journal>>,
    id: Uuid,
    roots: Arc<roots::SourceRoots>,
    git: GitClient,
}
impl ResultJournal for Salvage {
    fn journal<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Job<'_, T> {
        let journal = self.journal.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                f(&mut *journal
                    .lock()
                    .map_err(|_| anyhow::anyhow!("salvage journal poisoned"))?)
            })
            .await?
        })
    }
}
impl StoppedOwner for Salvage {
    fn attempt_id(&self) -> Uuid {
        self.id
    }
    fn verify(&self) -> Result<()> {
        self.roots.verify()
    }
    fn roots(&self) -> Arc<roots::SourceRoots> {
        self.roots.clone()
    }
    fn git(&self) -> GitClient {
        self.git.clone()
    }
}
impl Salvage {
    fn new(journal: Journal, id: Uuid, roots: SalvageRoots, git: GitClient) -> Result<Self> {
        ensure!(
            git.root() == journal.state().result_history(id)?.scope.managed_root,
            "salvage aq-git root differs from the launch"
        );
        Ok(Self {
            journal: Arc::new(Mutex::new(journal)),
            id,
            roots: roots.0,
            git,
        })
    }
}
/// Records the salvage (`claim` is None to keep a retained claim; `outcome` is the stop's),
/// then runs the live stop's source and report steps: checkpoint, export, bounded transfer and
/// the exact report. Repeated calls resume from the journal.
pub async fn finish_salvage(
    mut journal: Journal,
    id: Uuid,
    (claim, outcome): (
        Option<aq_agent_result_local::Submission>,
        aq_admission::transport::ProcessOutcome,
    ),
    roots: SalvageRoots,
    git: GitClient,
    transfer: &TransferClient,
    client: &NativeClient,
) -> Result<aq_admission::result_record::Receipt> {
    journal.salvage_result(id, claim, outcome)?;
    let owner = Salvage::new(journal, id, roots, git)?;
    super::source::retain(&owner, transfer, client).await?;
    let receipt = super::report::record_report(&owner, client).await?;
    super::source::cleanup(&owner).await;
    Ok(receipt)
}

/// After a restart: retains the worktree source of a physically stopped attempt that has no
/// result claim (checkpoint commit, push to its task branch, durable terminal-retention
/// receipt) and records no claim and no report. Repeated calls resume from the journal and
/// the terminal-retention outbox. `None`: the attempt has no linked worktree.
pub async fn retain_unclaimed_after_restart(
    journal: Journal,
    id: Uuid,
    roots: SalvageRoots,
    git: GitClient,
    client: &NativeClient,
) -> Result<Option<super::source::UnclaimedRetention>> {
    let a = journal.state().result_attempt(id)?;
    let h = a.result.as_ref().context("result history absent")?;
    ensure!(
        h.claim.is_none()
            && h.salvaged.is_none()
            && a.native_host.as_ref().is_some_and(|n| n.stopped.is_some()),
        "unclaimed retention needs a physically stopped attempt without a result claim"
    );
    let owner = Salvage::new(journal, id, roots, git)?;
    super::source::retain_unclaimed(&owner, client).await
}

/// Reconcile the original stopped upload through the node-authenticated transfer API.
pub async fn resume_frozen_output(
    mut journal: Journal,
    id: Uuid,
    roots: SalvageRoots,
    git: GitClient,
    transfer: &TransferClient,
) -> Result<CentralRetentionReceipt> {
    roots.0.verify()?;
    let h = journal.state().result_history(id)?;
    ensure!(
        h.claim.is_some() && h.stop.is_some() && h.source.pushed.is_none(),
        "frozen output needs its original result claim, stop and bundle source"
    );
    let transfer_id = h.scope.operations.transfer;
    if h.source.receipt.is_none() && h.salvaged.is_none() {
        journal.salvage_result(id, None, aq_admission::transport::ProcessOutcome::Failed)?;
    }
    let owner = Salvage::new(journal, id, roots, git)?;
    reconcile_upload(&owner, transfer).await.with_context(|| {
        format!("original output transfer {transfer_id}: preserve the checkout and reconcile custody with the AQ owner")
    })
}

async fn reconcile_upload(
    owner: &Salvage,
    transfer: &TransferClient,
) -> Result<CentralRetentionReceipt> {
    let h = super::source::prepare_upload(owner).await?;
    if let Some(receipt) = &h.source.receipt {
        let confirmed = super::source::inspect_frozen_upload(transfer, &h).await?;
        owner.verify()?;
        ensure!(
            confirmed.is_some_and(|s| s.receipt.as_ref() == Some(receipt)),
            "AQ server could not confirm the journaled output receipt; inspect central Git custody"
        );
        return Ok(receipt.clone());
    }
    super::source::verify_upload_replay(transfer, &h).await?;
    super::source::complete_upload(owner, transfer).await?;
    snapshot(owner)
        .await?
        .source
        .receipt
        .context("exact output retention receipt missing")
}
