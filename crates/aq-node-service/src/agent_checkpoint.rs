//! The harness authors the summary over its own agent socket. Admission and
//! checkpoint acceptance share one durable transaction with the input fence.
use crate::artifacts::{ArtifactRoutes, retain_artifact};
use crate::lifecycle_journal::Journal;
use anyhow::{Context, Result, ensure};
use aq_lifecycle_protocol::{
    ArtifactRole, Binding, Checkpoint, CheckpointClaim, ContinuationRef, Digest,
    EffectsObservation, RetentionReceipt, SummaryClaim, SuspensionIntent, Text, Validate,
    canonical_digest,
};
use serde::{Deserialize, Serialize};
use std::{fs::File, future::Future, path::Path, sync::Arc, time::Duration};
use uuid::Uuid;
use zeroize::Zeroizing;

/// The agent-side effects of a journaled suspension.
pub trait AgentLifecycle {
    /// Obtain and retain the harness's summary under `request`. The Suspender
    /// verifies the receipt against the retained bytes.
    fn request_checkpoint(
        &mut self,
        request: &CheckpointRequest,
    ) -> Result<Option<RetentionReceipt>>;
    /// Close the worker-local input gate. Idempotent.
    fn close_input(&mut self) -> Result<InputFence>;
    /// Hand pending domain effects, under `fence`, to central reconciliation.
    fn reconcile_effects(
        &mut self,
        fence: &InputFence,
        pending: &[Uuid],
    ) -> Result<EffectsObservation>;
}

/// Upper bound on the agent's retained checkpoint artifact (a [`SummaryClaim`]
/// JSON body: 16 KiB of summary text plus bounded references and ids).
pub const AGENT_CHECKPOINT_MAX_BYTES: u64 = 64 * 1024;

/// What the agent is asked to retain for a checkpoint. The artifact id is
/// deterministic per continuation generation so a repeated request after a
/// crash names the same artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRequest {
    pub binding: Binding,
    pub continuation: ContinuationRef,
    pub artifact_id: Text,
    pub role: ArtifactRole,
    pub deadline_ms: u64,
    pub max_summary_bytes: u32,
}
impl CheckpointRequest {
    pub fn for_intent(intent: &SuspensionIntent) -> Result<Self> {
        let c = &intent.continuation;
        Ok(Self {
            binding: intent.binding.clone(),
            continuation: c.clone(),
            artifact_id: Text::new(format!(
                "hibernation-agent-checkpoint-{}-g{}",
                c.continuation_id, c.generation
            ))?,
            role: ArtifactRole::Checkpoint,
            deadline_ms: intent.deadline_ms,
            max_summary_bytes: intent.max_summary_bytes,
        })
    }
}

/// The worker-local input fence: the last agent operation accepted before
/// input closed (`None` if none was accepted).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputFence {
    pub last_accepted_operation_id: Option<Uuid>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GateState {
    last_accepted_operation_id: Option<Uuid>,
    closed: bool,
    #[serde(default)]
    checkpoint: Option<Exchange>,
}

/// Durable worker-local admission gate for agent operations. `admit` records
/// each accepted operation id; `close` fences input and returns the fence.
/// Closing is idempotent, and no operation is admitted after it.
pub struct InputGate {
    journal: Journal,
}
impl InputGate {
    pub fn new(dir: impl AsRef<std::path::Path>) -> Result<Self> {
        Ok(Self {
            journal: Journal::new(dir.as_ref(), "input-fence")?,
        })
    }
    fn state(&self) -> Result<GateState> {
        Ok(self.journal.load()?.unwrap_or_default())
    }
    /// Admit one agent operation, journaled before the caller acts on it.
    pub fn admit(&self, operation_id: Uuid) -> Result<()> {
        self.admit_input(operation_id).map(drop)
    }
    /// Hold admission through the physical write to the harness.
    pub fn admit_input(&self, operation_id: Uuid) -> Result<File> {
        let guard = self.journal.lock()?;
        let mut state = self.state()?;
        require(!state.closed, "agent input is closed for suspension")?;
        state.last_accepted_operation_id = Some(operation_id);
        self.journal.store(&state)?;
        Ok(guard)
    }
    /// Close input and return the fence. Repeats return the same fence.
    pub fn close(&self) -> Result<InputFence> {
        let _guard = self.journal.lock()?;
        let mut state = self.state()?;
        if !state.closed {
            state.closed = true;
            self.journal.store(&state)?;
        }
        Ok(InputFence {
            last_accepted_operation_id: state.last_accepted_operation_id,
        })
    }
<<<<<<< HEAD
=======
    /// Automated input must defer as soon as checkpointing starts, including
    /// the period before the harness submits its summary and closes input.
    pub fn quiescing(&self) -> Result<bool> {
        let _guard = self.journal.lock()?;
        let state = self.state()?;
        Ok(state.closed || state.checkpoint.is_some())
    }
>>>>>>> refs/remotes/central/main
    /// The recorded fence, if input has closed.
    pub fn fence(&self) -> Result<Option<InputFence>> {
        let _guard = self.journal.lock()?;
        let state = self.state()?;
        Ok(state.closed.then_some(InputFence {
            last_accepted_operation_id: state.last_accepted_operation_id,
        }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Challenge {
    request: CheckpointRequest,
    last_accepted_operation_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    challenge: Challenge,
    summary: SummaryClaim,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Exchange {
    request: CheckpointRequest,
    submission: Option<Submission>,
    receipt: Option<RetentionReceipt>,
}

pub struct HarnessCheckpoint {
    gate: InputGate,
    binding: Binding,
    logins: Vec<Zeroizing<Vec<u8>>>,
}

impl HarnessCheckpoint {
    pub fn open(
        directory: &Path,
        binding: Binding,
        logins: Vec<Zeroizing<Vec<u8>>>,
    ) -> Result<Self> {
        binding.validate()?;
        Ok(Self {
            gate: InputGate::new(directory)?,
            binding,
            logins,
        })
    }

<<<<<<< HEAD
=======
    pub fn fence(&self) -> Result<Option<InputFence>> {
        self.gate.fence()
    }

    pub fn contains_credential(&self, bytes: &[u8]) -> bool {
        let logins = self.logins.iter().map(|token| token.as_slice()).collect();
        aq_handoff_note::Secrets::of_tokens(logins, []).holds(bytes)
            || aq_agent_channel::holds_claude_token_shape(bytes)
            || aq_agent_channel::holds_agent_credential(bytes)
    }

>>>>>>> refs/remotes/central/main
    fn exchange(&self, state: &GateState) -> Result<Option<Exchange>> {
        if let Some(exchange) = &state.checkpoint {
            require(
                exchange.request.binding == self.binding,
                "checkpoint journal binding mismatch",
            )?;
        }
        Ok(state.checkpoint.clone())
    }

    fn prepare(&self, request: &CheckpointRequest) -> Result<()> {
        require(
            request.binding == self.binding,
            "checkpoint request binding mismatch",
        )?;
        require(
            request.role == ArtifactRole::Checkpoint,
            "invalid harness checkpoint role",
        )?;
        let _guard = self.gate.journal.lock()?;
        let mut state = self.gate.state()?;
        if let Some(exchange) = self.exchange(&state)? {
            return require(
                &exchange.request == request,
                "checkpoint journal has a different request",
            );
        }
        require(!state.closed, "input gate already closed")?;
        state.checkpoint = Some(Exchange {
            request: request.clone(),
            submission: None,
            receipt: None,
        });
        self.gate.journal.store(&state)
    }

    fn submitted(&self) -> Result<Option<Exchange>> {
        let _guard = self.gate.journal.lock()?;
        let state = self.gate.state()?;
        Ok(self
            .exchange(&state)?
            .filter(|ex| ex.submission.is_some() && state.closed))
    }

    fn retain_receipt(&self, submission: &Submission, receipt: &RetentionReceipt) -> Result<()> {
        let _guard = self.gate.journal.lock()?;
        let mut state = self.gate.state()?;
        let mut exchange = self
            .exchange(&state)?
            .context("checkpoint journal absent")?;
        require(
            state.closed && exchange.submission.as_ref() == Some(submission),
            "checkpoint changed during retention",
        )?;
        if let Some(previous) = &exchange.receipt {
            return require(previous == receipt, "checkpoint receipt changed");
        }
        exchange.receipt = Some(receipt.clone());
        state.checkpoint = Some(exchange);
        self.gate.journal.store(&state)
    }
}

impl aq_agent_channel::SuspensionEndpoint for HarnessCheckpoint {
    fn admit(&self, operation_id: Uuid) -> Result<()> {
        self.gate.admit(operation_id)
    }

    fn checkpoint(&self, bytes: Option<&[u8]>) -> Result<Vec<u8>> {
        let _guard = self.gate.journal.lock()?;
        let mut state = self.gate.state()?;
        let Some(mut exchange) = self.exchange(&state)? else {
            require(bytes.is_none(), "no checkpoint requested")?;
            return Ok(b"null".to_vec());
        };
        let challenge = Challenge {
            request: exchange.request.clone(),
            last_accepted_operation_id: state.last_accepted_operation_id,
        };
        let live = !state.closed && aq_handoff_note::now_ms() < exchange.request.deadline_ms;
        let Some(bytes) = bytes else {
            return Ok(serde_json::to_vec(&live.then_some(challenge))?);
        };
        require(
            bytes.len() as u64 <= AGENT_CHECKPOINT_MAX_BYTES,
            "checkpoint submission too large",
        )?;
        let submitted: Submission = serde_json::from_slice(bytes)?;
        if let Some(previous) = &exchange.submission {
            require(
                previous == &submitted,
                "checkpoint submission already sealed",
            )?;
        } else {
            require(
                live && challenge == submitted.challenge,
                "checkpoint expired or input changed",
            )?;
            submitted.summary.validate()?;
            require(
                submitted.summary.text.as_str().len()
                    <= exchange.request.max_summary_bytes as usize,
                "checkpoint exceeded the directive budget",
            )?;
            let summary = serde_json::to_vec(&submitted.summary)?;
<<<<<<< HEAD
            let logins = self.logins.iter().map(|token| token.as_slice()).collect();
            require(
                !aq_handoff_note::Secrets::of_tokens(logins, []).holds(&summary)
                    && !aq_agent_channel::holds_claude_token_shape(&summary),
=======
            require(
                !self.contains_credential(&summary),
>>>>>>> refs/remotes/central/main
                "checkpoint contains a credential",
            )?;
            exchange.submission = Some(submitted);
            state.closed = true;
            state.checkpoint = Some(exchange);
            self.gate.journal.store(&state)?;
        }
        Ok(br#"{"accepted":true}"#.to_vec())
    }
}

/// Agent-side ports for a live or recovered predecessor. The coordinator still
/// owns the stop and retention of source. Use on the suspender's blocking lane.
pub struct HarnessLifecycle<R> {
    harness: Arc<HarnessCheckpoint>,
    routes: R,
<<<<<<< HEAD
    runtime: Arc<tokio::runtime::Runtime>,
=======
    runtime: tokio::runtime::Runtime,
>>>>>>> refs/remotes/central/main
}

impl<R: CheckpointRoutes> HarnessLifecycle<R> {
    pub fn new(harness: Arc<HarnessCheckpoint>, routes: R) -> Result<Self> {
<<<<<<< HEAD
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self::on_runtime(harness, routes, Arc::new(runtime)))
    }

    /// Share the blocking lane with clients that use the same HTTP pool.
    pub fn on_runtime(
        harness: Arc<HarnessCheckpoint>,
        routes: R,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Self {
        Self {
            harness,
            routes,
            runtime,
        }
    }

    /// The live producer still holds the original provider login in memory.
    pub fn holds_login(&self, bytes: &[u8]) -> bool {
        self.harness
            .logins
            .iter()
            .any(|token| aq_handoff_note::holds_token(bytes, token))
=======
        Ok(Self {
            harness,
            routes,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        })
>>>>>>> refs/remotes/central/main
    }
}

impl<R: CheckpointRoutes> AgentLifecycle for HarnessLifecycle<R> {
    fn request_checkpoint(
        &mut self,
        request: &CheckpointRequest,
    ) -> Result<Option<RetentionReceipt>> {
        self.harness.prepare(request)?;
        loop {
            if let Some(exchange) = self.harness.submitted()? {
                if let Some(receipt) = exchange.receipt {
                    return Ok(Some(receipt));
                }
                let submission = exchange
                    .submission
                    .context("checkpoint submission absent")?;
                let bytes = serde_json::to_vec(&submission.summary)?;
                let receipt = self.runtime.block_on(retain_artifact(
                    &self.routes,
                    &request.binding,
                    request.role.clone(),
                    request.artifact_id.as_str(),
                    &bytes,
                ))?;
                self.harness.retain_receipt(&submission, &receipt)?;
                return Ok(Some(receipt));
            }
            let remaining = request
                .deadline_ms
                .saturating_sub(aq_handoff_note::now_ms());
            if remaining == 0 {
                // A submission may have won the journal lock just before the deadline.
                if self.harness.submitted()?.is_some() {
                    continue;
                }
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(remaining.min(50)));
        }
    }

    fn close_input(&mut self) -> Result<InputFence> {
        let exchange = self
            .harness
            .submitted()?
            .context("harness has not fenced input")?;
        require(
            exchange.receipt.is_some(),
            "harness checkpoint has no retention receipt",
        )?;
        self.harness
            .gate
            .fence()?
            .context("harness input fence absent")
    }

    fn reconcile_effects(
        &mut self,
        fence: &InputFence,
        pending: &[Uuid],
    ) -> Result<EffectsObservation> {
        require(
            self.close_input()? == *fence,
            "harness input fence mismatch",
        )?;
        let exchange = self
            .harness
            .submitted()?
            .context("harness checkpoint absent")?;
        let summary = exchange
            .submission
            .context("harness summary absent")?
            .summary;
        require(
            summary.pending_operation_ids == pending,
            "pending effects differ from the harness checkpoint",
        )?;
        let checkpoint = Checkpoint {
            binding: exchange.request.binding,
            continuation: exchange.request.continuation,
            claim: CheckpointClaim::Supplied {
                summary_digest: canonical_digest(&summary)?,
                summary,
            },
        };
        self.runtime
            .block_on(reconcile(&self.routes, &checkpoint, pending))
    }
}

// Wire shape shared with the directive transport in Worker PR #176.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct EffectsFence {
    binding: Binding,
    continuation: ContinuationRef,
    checkpoint_digest: Digest,
}
#[derive(Serialize)]
pub struct EffectsRequest {
    fence: EffectsFence,
    operation_ids: Vec<Uuid>,
}
impl Validate for EffectsRequest {
    fn validate(&self) -> Result<(), aq_lifecycle_protocol::ContractError> {
        self.fence.binding.validate()?;
        self.fence.continuation.validate()?;
        aq_lifecycle_protocol::unique_ids(&self.operation_ids, aq_lifecycle_protocol::MAX_REFS)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectsResponse {
    fence: EffectsFence,
    observation: EffectsObservation,
}

pub trait CheckpointRoutes: ArtifactRoutes {
    fn effects(
        &self,
        request: &EffectsRequest,
    ) -> impl Future<Output = Result<EffectsResponse>> + Send;
}

async fn reconcile(
    routes: &impl CheckpointRoutes,
    checkpoint: &Checkpoint,
    pending: &[Uuid],
) -> Result<EffectsObservation> {
    let mut operation_ids = pending.to_vec();
    operation_ids.sort_unstable();
    let request = EffectsRequest {
        fence: EffectsFence {
            binding: checkpoint.binding.clone(),
            continuation: checkpoint.continuation.clone(),
            checkpoint_digest: canonical_digest(checkpoint)?,
        },
        operation_ids,
    };
    let result = routes.effects(&request).await?;
    ensure!(
        result.fence == request.fence,
        "effects response fence mismatch"
    );
    result.observation.validate()?;
    match &result.observation {
        EffectsObservation::Pending { operation_ids } => ensure!(
            !operation_ids.is_empty()
                && operation_ids
                    .iter()
                    .all(|id| request.operation_ids.contains(id)),
            "pending effects response differs from the fenced operations",
        ),
        EffectsObservation::Reconciled { receipt } => ensure!(
            receipt.digest == canonical_digest(&request)?,
            "effects receipt digest mismatch",
        ),
    }
    Ok(result.observation)
}

fn require(ok: bool, reason: &str) -> Result<()> {
    ensure!(ok, "{reason}");
    Ok(())
}
