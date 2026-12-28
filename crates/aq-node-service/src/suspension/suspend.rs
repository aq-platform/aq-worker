//! Physical suspension (spec 0004 §3). Every step journals its result before
//! the next effect, so a crash at any boundary resumes the same local
//! operation: no repeated stop after a durable stop record, uploads resume at
//! the journaled offset under the same operation id, and the parking report
//! reuses one message id.
//!
//! Agent-side mediation (design review rev-agile-falcon, Gap 4b):
//! - `request_checkpoint` obtains the harness's [`SummaryClaim`] and its
//!   central artifact receipt. The Suspender fetches and verifies the retained
//!   bytes before it trusts the claim ([`agent_checkpoint_claim`]).
//! - `close_input` records the last accepted operation id in the worker's
//!   [`InputGate`]. `reconcile_effects` reports the bound checkpoint and pending
//!   operations to `POST /v1/worker/lifecycle/effects`.
//! - `ReportedStopped` names a retained `result` artifact whose bytes are the
//!   canonical [`StopProof`] JSON; the Suspender retains it right after the
//!   stop is journaled so every parking report carries its receipt.
use super::archive::{SourceArchive, Unsupported};
use super::credentials::{self, CredentialLayout, ScrubbedSecrets};
use super::{Boundaries, CentralRetention, LifecycleApi, artifact_ref, require, send_exact, text};
use crate::lifecycle_journal::{Bound, Journal};
use anyhow::{Context, Result, bail};
use aq_lifecycle_protocol::{
    ArtifactRef, ArtifactRole, Binding, Checkpoint, CheckpointClaim, Digest, EffectsObservation,
    Message, Packet, ParkingReport, Receipt, RetentionReceipt, StopObservation, StopProof,
    SummaryClaim, SuspensionDisposition, SuspensionIntent, Validate, canonical_digest,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Every durable boundary, in order, at which a crash is recoverable.
pub const SUSPENSION_BOUNDARIES: &[&str] = &[
    "intent_journaled",
    "checkpoint_journaled",
    "checkpoint_recorded",
    "input_closed",
    "stop_recorded",
    "upload_journaled:result",
    "upload_chunk:result",
    "receipt_recorded:result",
    "snapshot_recorded",
    "credentials_scrubbed",
    "upload_journaled:source",
    "upload_chunk:source",
    "receipt_recorded:source",
    "upload_journaled:checkpoint",
    "upload_chunk:checkpoint",
    "receipt_recorded:checkpoint",
    "effects_recorded",
    "compute_released",
    "parking_report_journaled",
    "parking_reported",
];

const SOURCE_FILE: &str = "source.archive";

<<<<<<< HEAD:crates/aq-worker/src/hibernation/suspend.rs
pub use aq_node_service::agent_checkpoint::{
    AGENT_CHECKPOINT_MAX_BYTES, CheckpointRequest, InputFence, InputGate,
};
=======
pub use crate::agent_checkpoint::{
    AGENT_CHECKPOINT_MAX_BYTES, CheckpointRequest, InputFence, InputGate,
};

/// Worker-owned sibling of the durable checkout, shared with the pane driver.
pub fn checkpoint_directory(workspace: &Path, attempt: Uuid) -> PathBuf {
    workspace.with_extension(format!("owner-wait-{attempt}"))
}
>>>>>>> refs/remotes/central/main:crates/aq-node-service/src/suspension/suspend.rs

/// The guardian's answer to a writer stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriterStop {
    /// Stop could not be proven; suspension holds.
    Unknown { reason: String },
    /// Every owned writer stopped; `proof` becomes the retained `result` artifact.
    Stopped {
        proof: StopProof,
        writer_count: u32,
        observed_at_ms: u64,
    },
}

/// Node effects driven by an admitted suspension directive.
pub trait SuspensionPorts {
    /// Obtain the harness's `SummaryClaim` JSON and retain it under
    /// `request.artifact_id` with role `checkpoint`. Returns the receipt, or
    /// `None` if the harness did not answer by the deadline.
    fn request_checkpoint(
        &mut self,
        request: &CheckpointRequest,
    ) -> Result<Option<RetentionReceipt>>;
    /// Close new input and ordinary agent operations ([`InputGate::close`]).
    /// Must be idempotent and return the same fence on repeat.
    fn close_input(&mut self) -> Result<InputFence>;
    /// Stop every owned writer through the guardian.
    fn stop_writers(&mut self) -> Result<WriterStop>;
    /// Capture the stopped writer's source. Local hosts use their work root.
    fn capture_source(
        &mut self,
        layout: &CredentialLayout,
    ) -> Result<std::result::Result<SourceArchive, Unsupported>> {
        SourceArchive::capture(&layout.workspace())
    }
    /// Hand pending domain effects and the input fence to central
    /// reconciliation (`POST /v1/worker/lifecycle/effects`).
    fn reconcile_effects(
        &mut self,
        fence: &InputFence,
        pending: &[Uuid],
    ) -> Result<EffectsObservation>;
    /// Capture source from the writer-stopped workspace.
    fn capture_source(
        &mut self,
        layout: &CredentialLayout,
    ) -> Result<std::result::Result<SourceArchive, Unsupported>> {
        SourceArchive::capture(&layout.workspace())
    }
    /// Release compute after stopped-writer proof. Must be idempotent.
    fn release_compute(&mut self, stop: &StopObservation) -> Result<()>;
    /// Release protected disk under an explicit directive. Must be idempotent.
    fn release_disk(&mut self, directive: &ArtifactRef) -> Result<()>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Upload {
    role: ArtifactRole,
    operation_id: Uuid,
    artifact: ArtifactRef,
    total: u64,
    offset: u64,
    receipt: Option<RetentionReceipt>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    intent_digest: Digest,
    intent: SuspensionIntent,
    checkpoint_message_id: Uuid,
    parking_message_id: Uuid,
    disk_message_id: Uuid,
    stop_observation_id: Uuid,
    checkpoint: Option<Checkpoint>,
    checkpoint_recorded: bool,
    input_fence: Option<InputFence>,
    stop: Option<StopObservation>,
    stop_proof: Option<StopProof>,
    hold: Option<String>,
    source: Option<(Digest, u64)>,
    credential_fingerprints: Vec<String>,
    scrubbed: bool,
    uploads: Vec<Upload>,
    effects: Option<EffectsObservation>,
    compute_released: bool,
    #[serde(default)]
    pending_parking: Option<ParkingReport>,
    parking: Option<(ParkingReport, Receipt)>,
    disk: Option<(ParkingReport, Receipt)>,
}
impl Bound for State {
    fn bound_digest(&self) -> &Digest {
        &self.intent_digest
    }
}

/// The reported parking disposition and AQ's exact receipt for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suspended {
    pub report: ParkingReport,
    pub receipt: Receipt,
}

mod progress;

pub struct Suspender {
    dir: PathBuf,
    local: Binding,
    layout: CredentialLayout,
    chunk_bytes: usize,
    boundaries: Boundaries,
}

impl Suspender {
    /// `local` is this node's current binding (session, attempt, node, boot,
    /// assignment generation); a directive for any other binding is stale.
    pub fn new(dir: impl Into<PathBuf>, local: Binding, layout: CredentialLayout) -> Self {
        Self {
            dir: dir.into(),
            local,
            layout,
            chunk_bytes: 1024 * 1024,
            boundaries: Boundaries::default(),
        }
    }
    pub fn with_chunk_bytes(mut self, bytes: usize) -> Self {
        self.chunk_bytes = bytes.max(1);
        self
    }
    pub fn with_boundaries(mut self, boundaries: Boundaries) -> Self {
        self.boundaries = boundaries;
        self
    }

    fn journal(&self) -> Result<Journal> {
        Journal::new(&self.dir, "suspension")
    }

    fn save(&mut self, journal: &Journal, state: &State, boundary: &str) -> Result<()> {
        journal.store(state)?;
        self.boundaries.mark(boundary)
    }

    /// Run (or recover) the suspension named by an AQ `Suspend` directive.
    pub fn suspend(
        &mut self,
        directive: &Packet,
        ports: &mut impl SuspensionPorts,
        aq: &mut impl LifecycleApi,
        retention: &mut impl CentralRetention,
    ) -> Result<Suspended> {
        directive.validate()?;
        let Message::Suspend(intent) = &directive.body.message else {
            bail!("not a suspension directive");
        };
        require(
            intent.binding == self.local,
            "stale suspension directive: binding does not match this session, node, boot and assignment generation",
        )?;
        let _guard = self.journal()?.lock()?;
        progress::Suspension::open(self, intent)?.run(ports, aq, retention)
    }

<<<<<<< HEAD:crates/aq-worker/src/hibernation/suspend.rs
    /// Read the durable parking acknowledgment for this directive and binding.
    pub(crate) fn recorded(&self, packet: &Packet) -> Result<Option<Suspended>> {
        packet.validate()?;
        let Message::Suspend(intent) = &packet.body.message else {
            bail!("not a suspension directive");
        };
        let Some(state): Option<State> = self.journal()?.load()? else {
            return Ok(None);
        };
        require(
            intent.binding == self.local && state.intent_digest == canonical_digest(intent)?,
            "parking journal does not match the admitted directive",
        )?;
        state
            .parking
            .map(|(report, receipt)| {
                require(
                    report.binding == self.local && report.continuation == intent.continuation,
                    "parking report does not match the admitted directive",
                )?;
                let packet =
                    Packet::seal(state.parking_message_id, Message::Parking(report.clone()))?;
                receipt.validate_against(&packet)?;
                Ok(Suspended { report, receipt })
            })
            .transpose()
=======
    /// Continue the original authenticated directive from durable state.
    pub fn resume(
        &mut self,
        ports: &mut impl SuspensionPorts,
        aq: &mut impl LifecycleApi,
        retention: &mut impl CentralRetention,
    ) -> Result<Suspended> {
        let journal = self.journal()?;
        let _guard = journal.lock()?;
        let state: State = journal.load()?.context("suspension intent absent")?;
        let intent = state.intent;
        require(
            intent.binding == self.local,
            "retained suspension binding changed",
        )?;
        progress::Suspension::open(self, &intent)?.run(ports, aq, retention)
    }

    pub fn input_closed(dir: &std::path::Path) -> Result<bool> {
        Ok(Journal::new(dir, "suspension")?
            .load::<State>()?
            .is_some_and(|s| s.input_fence.is_some()))
    }

    pub fn verified_receipt(dir: &std::path::Path, binding: &Binding) -> Result<bool> {
        let Some(state) = Journal::new(dir, "suspension")?.load::<State>()? else {
            return Ok(false);
        };
        let Some((report, receipt)) = state.parking else {
            return Ok(false);
        };
        require(
            &report.binding == binding,
            "parking receipt binding changed",
        )?;
        report.validate()?;
        let retained = report.disposition == SuspensionDisposition::RetainedSuspended;
        let packet = Packet::seal(state.parking_message_id, Message::Parking(report))?;
        receipt.validate_against(&packet)?;
        Ok(retained)
>>>>>>> refs/remotes/central/main:crates/aq-node-service/src/suspension/suspend.rs
    }

    /// Release protected disk. Only an explicit directive after a retained
    /// suspension can do this; compute release never implies it.
    pub fn release_disk(
        &mut self,
        directive: &ArtifactRef,
        ports: &mut impl SuspensionPorts,
        aq: &mut impl LifecycleApi,
    ) -> Result<Suspended> {
        let journal = self.journal()?;
        let _guard = journal.lock()?;
        let mut state: State = journal.load()?.context("no suspension to release")?;
        if let Some((report, receipt)) = &state.disk {
            require(
                report.disk_release_directive.as_ref() == Some(directive),
                "protected disk already released under another directive",
            )?;
            return Ok(Suspended {
                report: report.clone(),
                receipt: receipt.clone(),
            });
        }
        let (parked, _) = state.parking.clone().context("suspension has not parked")?;
        require(
            parked.disposition == SuspensionDisposition::RetainedSuspended,
            "protected disk is released only after a retained suspension",
        )?;
        ports.release_disk(directive)?;
        match std::fs::remove_file(self.dir.join(SOURCE_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let report = ParkingReport {
            local_retained_bytes: 0,
            protected_disk_released: true,
            disk_release_directive: Some(directive.clone()),
            ..parked
        };
        report.validate()?;
        let packet = Packet::seal(state.disk_message_id, Message::Parking(report.clone()))?;
        let receipt = send_exact(aq, &packet)?;
        state.disk = Some((report.clone(), receipt.clone()));
        self.save(&journal, &state, "disk_released")?;
        Ok(Suspended { report, receipt })
    }
}

/// Turn the agent's retained checkpoint artifact into a claim. Anything the
/// agent got wrong (no answer, wrong role, artifact or attempt, digest or byte
/// mismatch, undecodable body) is an explicit missing claim, never an invented
/// one. Infrastructure failures (retention fetch) are errors so the step retries.
pub fn agent_checkpoint_claim(
    request: &CheckpointRequest,
    retained: Option<&RetentionReceipt>,
    retention: &impl CentralRetention,
) -> Result<CheckpointClaim> {
    let missing = |why: &str| -> Result<CheckpointClaim> {
        Ok(CheckpointClaim::Missing { reason: text(why)? })
    };
    let Some(receipt) = retained else {
        return missing("agent did not checkpoint before the directive deadline");
    };
    if !requested_receipt(request, receipt)? {
        return missing("agent checkpoint receipt does not match the requested artifact");
    }
    if receipt.bytes > AGENT_CHECKPOINT_MAX_BYTES {
        return missing("agent checkpoint exceeded the retained byte bound");
    }
    let bytes = retention
        .fetch(receipt)
        .context("fetch agent checkpoint artifact")?;
    if bytes.len() as u64 != receipt.bytes || Digest::of(&bytes) != receipt.artifact.digest {
        return missing("agent checkpoint bytes do not match the retention receipt");
    }
    let Ok(summary) = serde_json::from_slice::<SummaryClaim>(&bytes) else {
        return missing("agent checkpoint is not a summary claim");
    };
    if summary.validate().is_err() {
        return missing("agent checkpoint is not a valid summary claim");
    }
    Ok(CheckpointClaim::Supplied {
        summary_digest: canonical_digest(&summary)?,
        summary,
    })
}

fn requested_receipt(request: &CheckpointRequest, receipt: &RetentionReceipt) -> Result<bool> {
    if receipt.validate().is_err() || receipt.role != request.role {
        return Ok(false);
    }
    Ok(receipt.artifact.id == request.artifact_id
        && receipt.binding_digest == canonical_digest(&request.binding)?)
}

/// Enforce the directive's summary budget. An over-budget summary becomes an
/// explicit missing claim rather than a truncated (invented) one.
fn bounded_claim(claim: CheckpointClaim, intent: &SuspensionIntent) -> Result<CheckpointClaim> {
    claim.validate()?;
    if let CheckpointClaim::Supplied { summary, .. } = &claim
        && summary.text.as_str().len() > intent.max_summary_bytes as usize
    {
        return Ok(CheckpointClaim::Missing {
            reason: text("checkpoint summary exceeded the directive budget")?,
        });
    }
    Ok(claim)
}

fn role_name(role: &ArtifactRole) -> &'static str {
    match role {
        ArtifactRole::Source => "source",
        ArtifactRole::Checkpoint => "checkpoint",
        ArtifactRole::Transcript => "transcript",
        ArtifactRole::Result => "result",
    }
}
