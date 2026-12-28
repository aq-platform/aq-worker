//! Docker-local suspension uses the live native host and the staged sandbox
//! as separate writer owners. Parking never enters normal result settlement.
use super::*;
use crate::artifact_client::{ArtifactClient, CHUNK_BYTES};
use crate::backend::{
    Ownership, PlacementBackend, SandboxIdentity, SandboxState,
    docker_local::{DockerLocalBackend, DockerLocalConfig},
};
use crate::hibernation::{
    AgentLifecycle, CheckpointRequest, CredentialLayout, HarnessCheckpoint, HarnessLifecycle,
    InputFence, Suspended, Suspender, SuspensionPorts, Woken, WriterStop,
    archive::{MAX_SOURCE_BYTES, SourceArchive, Unsupported},
    http::{HttpLifecycleApi, HttpRetention, LifecycleClient},
};
use crate::native::launch::NativeStopOutcome;
use crate::native::result::history::StorageStage;
use aq_lifecycle_protocol::{
    ArtifactRef, Binding, Digest, EffectsObservation, Packet, RetentionReceipt, StopObservation,
    StopProof, SuspensionDisposition,
};
use aq_session_host::{HostObservation, HostPhase};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) fn directory(root: &Path, attempt: Uuid) -> PathBuf {
    root.join("owner-wait").join(attempt.to_string())
}

/// A successor's continuation journal and hydrated state, beside its parking.
pub(super) fn continuation_directory(root: &Path, attempt: Uuid) -> PathBuf {
    root.join("continuation").join(attempt.to_string())
}

pub(super) fn retained_parking(
    dir: &Path,
    attempt: &crate::native::journal::Attempt,
) -> Result<Option<Suspended>> {
    if !dir.join("suspension.json").try_exists()? {
        return Ok(None);
    }
    let binding = &attempt.reservation.offer.offered.lifecycle_binding;
    let Some(parked) = Suspender::retained_parking(dir, binding)? else {
        return Ok(None);
    };
    let stopped = attempt
        .native_host
        .as_ref()
        .and_then(|h| h.stopped.as_ref())
        .context("parking receipt lacks a journaled native host stop")?;
    ensure!(
        matches!(&parked.report.stop, StopObservation::ReportedStopped { guardian_instance_id, .. }
            if *guardian_instance_id == stopped.observation.guardian.intent.launch_id),
        "parking receipt names a different native host guardian"
    );
    ensure!(
        attempt.result.as_ref().is_some_and(|h| h.claim.is_none()),
        "parking receipt conflicts with result custody"
    );
    Ok(Some(parked))
}

/// The successor Binding and fresh offer digest a granted attempt was offered
/// under, the keys of the worker-lifecycle/v1 continuation lookup.
pub(super) fn offered_successor(
    attempt: &crate::native::journal::Attempt,
) -> Result<(Binding, Digest)> {
    let offered = &attempt.reservation.offer.offered;
    Ok((
        offered.lifecycle_binding.clone(),
        aq_lifecycle_protocol::canonical_digest(&offered.offer)?,
    ))
}

#[derive(Clone)]
pub(crate) struct Transport {
    pub client: LifecycleClient,
    artifacts: ArtifactClient,
}
impl Transport {
    pub(super) fn new(worker: &WorkerConfig) -> Result<Self> {
        Ok(Self {
            client: LifecycleClient::new(
                &worker.server_url,
                &worker.credential,
                worker
                    .cf_client_id
                    .as_deref()
                    .zip(worker.cf_client_secret.as_deref()),
            )?,
            artifacts: ArtifactClient::from_config(worker)?,
        })
    }

    /// Successor discovery for an executor that cannot continue a retained
    /// session: a continuation refuses the launch before attachment
    /// (`hibernation::successor::refuse_continuation`).
    pub(super) async fn refuse_successor(
        &self,
        successor: &Binding,
        fresh_offer_digest: &Digest,
        executor: &'static str,
    ) -> Result<()> {
        crate::hibernation::successor::refuse_continuation(
            &self.client,
            successor,
            fresh_offer_digest,
            executor,
        )
        .await
    }

    /// Successor discovery and continuation bootstrap before a native launch
    /// (`hibernation::successor`). Retained artifacts are read as the successor.
    pub(super) async fn continue_successor(
        &self,
        successor: &Binding,
        fresh_offer_digest: &Digest,
        dir: PathBuf,
    ) -> Result<Option<Woken>> {
        let (client, artifacts, reader) = (
            self.client.clone(),
            self.artifacts.clone(),
            successor.clone(),
        );
        crate::hibernation::successor::before_launch(
            &self.client,
            successor,
            fresh_offer_digest,
            dir,
            move || {
                let runtime = Arc::new(
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?,
                );
                Ok(HttpRetention::new(
                    HttpLifecycleApi::with_runtime(client, runtime),
                    artifacts,
                    reader,
                ))
            },
        )
        .await
    }

    /// After a successor launch, in the background: read AQ's agent
    /// acknowledgment receipt and forward it as the BootstrapAck that opens
    /// the continuation gate (`hibernation::successor::forward_acknowledgment`),
    /// resuming from the continuation journal in `dir`. A refusal is logged and
    /// leaves the gate closed; nothing here stops the running session.
    pub(super) fn forward_acknowledgment(&self, successor: Binding, dir: PathBuf) -> Forwarding {
        let client = self.client.clone();
        let task = tokio::spawn(async move {
            let attempt_id = successor.attempt_id;
            match crate::hibernation::successor::forward_acknowledgment(&client, &successor, dir)
                .await
            {
                Ok(Some(gate)) => tracing::info!(
                    %attempt_id,
                    ?gate,
                    "native successor bootstrap acknowledgment recorded"
                ),
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    %attempt_id,
                    "native successor continuation gate stays closed: {error:#}"
                ),
            }
        });
        Forwarding(task.abort_handle())
    }
}

/// The background forwarding of a successor's agent acknowledgment receipt;
/// dropping it (the attempt ended, or this executor stopped) aborts it.
pub(super) struct Forwarding(tokio::task::AbortHandle);
impl Drop for Forwarding {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
pub(crate) struct Parking {
    pub transport: Transport,
    pub state: PathBuf,
    pub binding: Binding,
    pub docker: DockerLocalConfig,
}

impl Parking {
    pub(super) async fn live(
        &self,
        pipeline: Arc<InputPipeline>,
        harness: Arc<HarnessCheckpoint>,
        packet: Packet,
    ) -> Result<Suspended> {
        let parking = self.clone();
        let snapshot = pipeline.snapshot().await?;
        let id = parking.binding.attempt_id;
        let attempt = snapshot
            .attempts
            .get(&id)
            .context("parking attempt absent")?;
        let attempt = Box::new(attempt.clone());
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let source = Source::new(&attempt, &parking.binding, &parking.state)?;
            source.check_no_result()?;
            let plan = aq_node_git::workspaces::load(&source.scope.workspace.path)?;
            ensure!(
                !plan
                    .workspaces
                    .iter()
                    .any(|entry| entry.access == aq_node_git::workspaces::Access::Write)
                    && plan.services.is_empty(),
                "parking source format cannot retain related writable projects or task services"
            );
            parking.run(harness, source, Some(&packet), true, || {
                runtime.block_on(async {
                    let stop = pipeline.stop_phase_host(id);
                    let (proof, intake) = tokio::join!(stop, pipeline.close_result_intake(id));
                    let NativeStopOutcome::StoppedPendingJournal(observation) = proof? else {
                        anyhow::bail!("parking could not prove native host stop");
                    };
                    pipeline.persist_phase_host_stop(id).await?;
                    intake?;
                    Ok(*observation)
                })
            })
        })
        .await?
    }

    fn run(
        &self,
        harness: Arc<HarnessCheckpoint>,
        source: Source,
        directive: Option<&Packet>,
        live: bool,
        stop_host: impl FnMut() -> Result<HostObservation>,
    ) -> Result<Suspended> {
        // Checkpoint, retention and reporting reuse HTTP pools. Drive their
        // connections on one reactor so the next port can reuse an idle connection.
        let runtime = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        );
        let agent = HarnessLifecycle::with_runtime(
            harness.clone(),
            self.transport.artifacts.clone(),
            runtime.clone(),
        );
        let mut ports = Ports {
            runtime: runtime.clone(),
            agent,
            harness,
            stop_host,
            source,
            docker: self.docker.clone(),
            live,
        };
        let dir = &self.state;
        let layout = CredentialLayout::new(dir.join("runner"), dir.join("work"));
        let mut suspender =
            Suspender::new(dir, self.binding.clone(), layout).with_chunk_bytes(CHUNK_BYTES);
        let mut api =
            HttpLifecycleApi::with_runtime(self.transport.client.clone(), runtime.clone());
        let mut retention = HttpRetention::new(
            HttpLifecycleApi::with_runtime(self.transport.client.clone(), runtime),
            self.transport.artifacts.clone(),
            self.binding.clone(),
        );
        match directive {
            Some(packet) => suspender.suspend(packet, &mut ports, &mut api, &mut retention),
            None => suspender.resume(&mut ports, &mut api, &mut retention),
        }
    }
}

struct Source {
    scope: crate::native::result::history::ScopeRecord,
    owner: Ownership,
}
impl Source {
    fn new(
        attempt: &crate::native::journal::Attempt,
        binding: &Binding,
        dir: &Path,
    ) -> Result<Self> {
        // The slot directory is node-owned and durable across service restarts.
        std::fs::create_dir_all(dir)?;
        let parent = dir.parent().context("parking journal parent")?;
        std::fs::File::open(parent)?.sync_all()?;
        std::fs::File::open(parent.parent().context("slot state parent")?)?.sync_all()?;
        ensure!(
            &attempt.reservation.offer.offered.lifecycle_binding == binding,
            "parking attempt binding changed"
        );
        let result = attempt
            .result
            .as_ref()
            .context("parking source custody absent")?;
        ensure!(
            result.claim.is_none(),
            "parking held: a result claim already owns this attempt"
        );
        let scope = result.scope.clone();
        let aq_lifecycle_protocol::SessionIdentity::Remote {
            node_id, boot_id, ..
        } = binding.session
        else {
            anyhow::bail!("parking requires a remote attempt binding");
        };
        let owner = Ownership {
            node_id,
            boot_id,
            attempt_id: binding.attempt_id,
        };
        Ok(Self { scope, owner })
    }

    fn check_no_result(&self) -> Result<()> {
        let StorageStage::Ready { pins, .. } = &self.scope.storage else {
            anyhow::bail!("parking held: result storage custody unproven");
        };
        let pending = aq_agent_client::completion::storage::retained_submission(
            &self.scope.root,
            pins,
            &self.scope.binding,
        )?;
        ensure!(
            pending.is_none(),
            "parking held: a result submission already owns this attempt"
        );
        Ok(())
    }

    async fn sandbox(&self, backend: &mut impl PlacementBackend) -> Result<SandboxIdentity> {
        let mut candidates = backend
            .list_owned(self.owner.node_id)
            .await?
            .into_iter()
            .filter(|entry| entry.sandbox.owner == self.owner);
        let owned = candidates.next().context("parking sandbox missing")?;
        ensure!(candidates.next().is_none(), "parking sandbox ambiguous");
        Ok(owned.sandbox)
    }

    async fn staged_sandbox(
        &self,
        backend: &mut DockerLocalBackend,
    ) -> Result<(SandboxIdentity, String)> {
        let sandbox = self.sandbox(backend).await?;
        let container = backend
            .container_id(&sandbox)
            .await?
            .context("parking sandbox container absent")?;
        crate::sandbox_driver::staging::require_started(
            &self.scope.workspace.path,
            &sandbox,
            &container,
        )?;
        Ok((sandbox, container))
    }
}

struct Ports<F> {
    runtime: Arc<tokio::runtime::Runtime>,
    agent: HarnessLifecycle,
    harness: Arc<HarnessCheckpoint>,
    stop_host: F,
    source: Source,
    docker: DockerLocalConfig,
    live: bool,
}

impl<F: FnMut() -> Result<HostObservation>> SuspensionPorts for Ports<F> {
    fn request_checkpoint(
        &mut self,
        request: &CheckpointRequest,
    ) -> Result<Option<RetentionReceipt>> {
        self.agent.request_checkpoint(request)
    }
    fn close_input(&mut self) -> Result<InputFence> {
        self.agent.close_input()
    }
    fn reconcile_effects(
        &mut self,
        fence: &InputFence,
        pending: &[Uuid],
    ) -> Result<EffectsObservation> {
        self.agent.reconcile_effects(fence, pending)
    }
    fn stop_writers(&mut self) -> Result<WriterStop> {
        self.source.check_no_result()?;
        let (sandbox, container) = self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(45), async {
                let mut backend = DockerLocalBackend::connect_unix(self.docker.clone()).await?;
                let (sandbox, container) = self.source.staged_sandbox(&mut backend).await?;
                ensure!(
                    backend.stop(&sandbox).await.is_confirmed()
                        && backend.inspect(&sandbox).await?.state == SandboxState::Stopped
                        && backend.container_id(&sandbox).await?.as_deref()
                            == Some(container.as_str()),
                    "parking could not confirm sandbox writer stop"
                );
                Ok::<_, anyhow::Error>((sandbox, container))
            })
            .await
            .context("sandbox writer stop deadline elapsed")?
        })?;
        let observation = (self.stop_host)()?;
        self.source.check_no_result()?;
        ensure!(
            observation.phase == HostPhase::Stopped && observation.kernel_wait_echild,
            "parking host writer stop unproven"
        );
        let stopped_at = observation.observed_boot_ms;
        Ok(WriterStop::Stopped {
            proof: StopProof {
                guardian_instance_id: observation.guardian.intent.launch_id,
                writer_set_digest: Digest::of(&serde_json::to_vec(&(
                    &observation.guardian,
                    &sandbox,
                    &container,
                ))?),
                stopped_at_boot_ms: stopped_at,
            },
            writer_count: u32::try_from(observation.reaped_count)?,
            observed_at_ms: stopped_at,
        })
    }
    fn capture_source(
        &mut self,
        _: &CredentialLayout,
    ) -> Result<std::result::Result<SourceArchive, Unsupported>> {
        ensure!(
            self.live,
            "source snapshot was interrupted before credential validation; preserve the stopped sandbox"
        );
        let workspace = &self.source.scope.workspace.path;
        let bound = self
            .source
            .scope
            .workspace_limit_bytes
            .min(MAX_SOURCE_BYTES);
        let mut entries = self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(45), async {
                let mut backend = DockerLocalBackend::connect_unix(self.docker.clone()).await?;
                let (sandbox, container) = self.source.staged_sandbox(&mut backend).await?;
                let tree = backend.stopped_work_tree(&sandbox, bound).await?;
                ensure!(
                    backend.container_id(&sandbox).await?.as_deref() == Some(container.as_str()),
                    "sandbox changed during parking capture"
                );
                Ok::<_, anyhow::Error>(tree)
            })
            .await
            .context("stopped source capture deadline elapsed")?
        })?;
        crate::sandbox_driver::projects::refuse_credentials(&entries, &[])?;
        entries = aq_sandbox_archive::dependency_links::salvage_tree(workspace, entries, None)?;
        SourceArchive::from_sandbox(entries, |value| self.harness.contains_credential(value))
    }
    fn release_compute(&mut self, stop: &StopObservation) -> Result<()> {
        // The sandbox and native host were already stopped to take the snapshot.
        ensure!(
            matches!(stop, StopObservation::ReportedStopped { .. }),
            "parking compute stop unproven"
        );
        Ok(())
    }
    fn release_disk(&mut self, _: &ArtifactRef) -> Result<()> {
        anyhow::bail!("protected sandbox custody requires a separate release")
    }
}

/// Check a held or retained parking journal before ordinary restart salvage.
/// A stopped predecessor with a lost receipt reuses the exact frozen report.
pub async fn resume_owner_wait(
    worker: &WorkerConfig,
    config: &NativeConfig,
    id: Uuid,
) -> Result<bool> {
    let dir = directory(&config.state_dir, id);
    if !dir.try_exists()? {
        return Ok(false);
    }
    let held = aq_node_service::session::own_state_root(&config.state_dir)?;
    let root = config.state_dir.join("journal");
    let limits = config.capacity.clone();
    let docker = match &config.executor {
        Some(codex::ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) => {
            Some(settings.host.docker_local.clone())
        }
        _ => None,
    };
    let worker = worker.clone();
    tokio::task::spawn_blocking(move || {
        let _held = held;
        let journal = Journal::open(&root, worker.node_id, limits)?;
        resume(&worker, journal, id, dir, docker)
    })
    .await?
}

fn resume(
    worker: &WorkerConfig,
    mut journal: Journal,
    id: Uuid,
    dir: PathBuf,
    docker: Option<DockerLocalConfig>,
) -> Result<bool> {
    let attempt = journal
        .state()
        .attempts
        .get(&id)
        .context("parking recovery attempt absent")?;
    let binding = attempt.reservation.offer.offered.lifecycle_binding.clone();
    if retained_parking(&dir, attempt)?.is_some() {
        return Ok(true);
    }
    let journal_exists = dir.join("suspension.json").try_exists()?;
    let Some(scope) = attempt.result.as_ref().map(|result| &result.scope) else {
        ensure!(!journal_exists, "parking recovery source absent");
        return Ok(false);
    };
    let path = crate::hibernation::suspend::checkpoint_directory(&scope.workspace.path, id);
    let fenced = path.try_exists()?
        && crate::hibernation::InputGate::new(&path)?
            .fence()?
            .is_some();
    if !journal_exists {
        ensure!(!fenced, "parking journal missing after the input fence");
        return Ok(false);
    }
    if !fenced && !Suspender::input_closed(&dir)? {
        return Ok(false);
    }
    let host = attempt
        .native_host
        .as_ref()
        .context("parking host absent")?;
    let harness = Arc::new(HarnessCheckpoint::open(&path, binding.clone(), vec![])?);
    let docker = docker.context("parking recovery requires the original Docker-local executor")?;
    let parking = Parking {
        transport: Transport::new(worker)?,
        state: dir,
        binding,
        docker,
    };
    let source = Source::new(attempt, &parking.binding, &parking.state)?;
    let host = host.clone();
    let result = parking.run(harness, source, None, false, || {
        if let Some(stopped) = &host.stopped {
            return Ok(stopped.observation.clone());
        }
        let intent = host
            .host_intent
            .as_ref()
            .context("parking recovery host intent absent")?;
        let last = host.running.as_ref().map(|running| &running.observation);
        let proof = aq_session_host::recover_stopped(&host.intent.host_root, intent, last)?;
        journal.native_stopped(id, &proof)?;
        Ok(proof.observation().clone())
    })?;
    verify_parked(&result)?;
    Ok(true)
}

pub(super) fn verify_parked(parked: &Suspended) -> Result<()> {
    match &parked.report.disposition {
        SuspensionDisposition::RetainedSuspended => Ok(()),
        SuspensionDisposition::Held { reason } => {
            anyhow::bail!("parking held: {}", reason.as_str())
        }
        _ => anyhow::bail!("parking report did not establish retained suspension"),
    }
}
