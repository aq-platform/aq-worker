//! Fsync-gated observation over the original retained phase physical owners.
use super::*;
use aq_session_protocol::Digest;
#[derive(Clone)]
pub(super) enum RetainedPhaseInputs {
    Frozen(Arc<PreparedPhaseInputs>),
    Refresh(Arc<PreparedRefreshInputs>),
}
impl RetainedPhaseInputs {
    pub(super) fn artifacts(&self) -> &[super::super::VerifiedArtifact] {
        match self {
            Self::Frozen(i) => i.artifacts(),
            Self::Refresh(i) => i.artifacts(),
        }
    }
    pub(super) fn same_owner(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Frozen(a), Self::Frozen(b)) => Arc::ptr_eq(a, b),
            (Self::Refresh(a), Self::Refresh(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    pub(super) fn startup(&self) -> &aq_session_host::RenderedStartup {
        match self {
            Self::Frozen(i) => i.startup(),
            Self::Refresh(i) => i.startup(),
        }
    }
    pub(super) fn workspace(&self) -> &HydratedWorkspace {
        match self {
            Self::Frozen(i) => i.workspace(),
            Self::Refresh(i) => i.workspace(),
        }
    }
    pub(super) fn materials(&self) -> &[InstalledMaterial] {
        match self {
            Self::Frozen(i) => i.materials(),
            Self::Refresh(i) => i.materials(),
        }
    }
    fn verify_execution_inputs(&self, j: &Journal, s: &MaterialStore, d: u64) -> Result<()> {
        match self {
            Self::Frozen(i) => i.verify_execution_inputs(j, s, d),
            Self::Refresh(i) => i.verify_execution_inputs(j, s, d),
        }
    }
}

pub struct RetainedPhaseExecutionHistory {
    attempt: Uuid,
    record_digest: Digest,
    observed_after_sync_ns: u64,
    owner: Arc<Mutex<Owned>>,
    resources: Arc<Mutex<granted::RetainedOwners>>,
    inputs: RetainedPhaseInputs,
}
impl RetainedPhaseExecutionHistory {
    pub fn attempt_id(&self) -> Uuid {
        self.attempt
    }
    pub fn record_digest(&self) -> &Digest {
        &self.record_digest
    }
    pub fn observed_after_sync_ns(&self) -> u64 {
        self.observed_after_sync_ns
    }
    /// The prepared attempt workspace the launch uploads to its sandbox.
    pub fn workspace_path(&self) -> &std::path::Path {
        &self.inputs.workspace().workspace().path
    }
}
/// No host or renewal interface. Future effects require their own durable intent.
pub struct DurablePhaseExecution {
    history: RetainedPhaseExecutionHistory,
    deadline_ns: u64,
    hard_deadline_ns: u64,
}
impl DurablePhaseExecution {
    pub fn history(&self) -> &RetainedPhaseExecutionHistory {
        &self.history
    }
    pub fn deadline_ns(&self) -> u64 {
        self.deadline_ns
    }
    pub fn hard_deadline_ns(&self) -> u64 {
        self.hard_deadline_ns
    }
}
pub enum PhaseExecutionCommit {
    Usable(DurablePhaseExecution),
    HistoryOnly(RetainedPhaseExecutionHistory),
}
impl InputPipeline {
    pub(crate) async fn phase_permission_digest(
        &self,
        grant: &DurablePhaseExecution,
    ) -> Result<Digest> {
        self.check_phase_execution(grant).await?;
        let scope = self.launch_scope(grant)?;
        self.storage(move |owner| {
            scope.check(owner)?;
            let attempt = owner
                .journal
                .state()
                .attempts
                .get(&scope.id)
                .context("result attempt absent")?;
            super::super::journal::canonical_digest(
                &attempt.reservation.offer.offered.offer.manifest.permissions,
            )
        })
        .await
    }

    pub async fn check_phase_execution(&self, grant: &DurablePhaseExecution) -> Result<()> {
        ensure!(
            Arc::ptr_eq(&self.owned, &grant.history.owner)
                && Arc::ptr_eq(&self.retained, &grant.history.resources),
            "phase execution belongs to another owner"
        );
        let scope = LaunchExecutionScope::from_grant(grant);
        self.storage(move |owner| scope.check(owner)).await
    }
}

pub(super) struct LaunchExecutionScope {
    pub(super) id: Uuid,
    pub(super) digest: Digest,
    pub(super) deadline: u64,
    pub(super) hard: u64,
    pub(super) inputs: RetainedPhaseInputs,
}
impl LaunchExecutionScope {
    pub(super) fn check(&self, owner: &Owned) -> Result<()> {
        self.check_journal(&owner.journal)?;
        self.inputs.verify_execution_inputs(
            &owner.journal,
            &owner.materials,
            self.deadline.min(self.hard),
        )?;
        self.check_journal(&owner.journal)
    }
    fn check_journal(&self, journal: &Journal) -> Result<()> {
        match &self.inputs {
            RetainedPhaseInputs::Frozen(_) => {
                journal.check_phase_execution(self.id, &self.digest, self.deadline, self.hard)
            }
            RetainedPhaseInputs::Refresh(_) => {
                journal.check_refresh_execution(self.id, &self.digest, self.deadline, self.hard)
            }
        }
    }
    fn from_grant(grant: &DurablePhaseExecution) -> Self {
        Self {
            id: grant.history.attempt,
            digest: grant.history.record_digest.clone(),
            deadline: grant.deadline_ns,
            hard: grant.hard_deadline_ns,
            inputs: grant.history.inputs.clone(),
        }
    }
}
impl InputPipeline {
    pub(super) fn launch_scope(
        &self,
        grant: &DurablePhaseExecution,
    ) -> Result<LaunchExecutionScope> {
        ensure!(
            Arc::ptr_eq(&self.owned, &grant.history.owner)
                && Arc::ptr_eq(&self.retained, &grant.history.resources),
            "phase launch foreign execution owner"
        );
        Ok(LaunchExecutionScope::from_grant(grant))
    }
}

mod frozen_commit {
    use super::*;
    crate::native::phase_profile_shared::execution_commit! { PreparedPhaseInputs, super::super::PhasePreparation, crate::native::http::preparation_v2::ExecutionObservation, Frozen, request_phase_execution, prepare_execution, record_phase_execution, retry_phase_execution, commit_phase_execution, retain_phase, phase, record_phase_execution, check_phase_execution }
}
mod refresh_commit {
    use super::*;
    crate::native::phase_profile_shared::execution_commit! { PreparedRefreshInputs, super::super::RefreshPreparation, crate::native::http::preparation_refresh_v1::ExecutionObservation, Refresh, request_refresh_execution, prepare_refresh_execution, record_refresh_execution, retry_refresh_execution, commit_refresh_execution, retain_refresh, refresh, record_refresh_execution, check_refresh_execution }
}
