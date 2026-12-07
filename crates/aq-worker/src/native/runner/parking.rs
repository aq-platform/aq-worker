//! The docker-local predecessor owns a native host and exactly one staged container.
use super::*;
use crate::{
    artifact_client::ArtifactClient,
    backend::{
        Ownership, PlacementBackend, SandboxIdentity, SandboxState,
        docker_local::{DockerLocalBackend, DockerLocalConfig, tar::TreeEntry},
    },
    hibernation::{
        AgentLifecycle, CheckpointRequest, CredentialLayout, HarnessCheckpoint, HarnessLifecycle,
        InputFence, Suspended, Suspender, SuspensionPorts, WriterStop,
        archive::{Entry, FORMAT, MAX_SOURCE_BYTES, SourceArchive, Unsupported},
        http::{LifecycleClient, SuspensionDispatch, suspension_runtime},
    },
    native::journal::launch::NativeHostHistory,
};
use aq_lifecycle_protocol::{
    ArtifactRef, Binding, EffectsObservation, Packet, RetentionReceipt, SessionIdentity,
    StopObservation, StopProof, SuspensionDisposition,
};
use base64::Engine;

pub(super) fn directory(state: &std::path::Path, id: Uuid) -> std::path::PathBuf {
    state.join("parking").join(id.to_string())
}

#[derive(Clone)]
pub(super) struct ParkingClient {
    pub(super) lifecycle: LifecycleClient,
    artifacts: ArtifactClient,
}
impl ParkingClient {
    pub(super) fn from_config(worker: &WorkerConfig) -> Result<Self> {
        Ok(Self {
            lifecycle: LifecycleClient::new(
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
}

pub(crate) struct LiveParking {
    pub(super) client: ParkingClient,
    pub(super) binding: Binding,
    pub(super) directory: std::path::PathBuf,
    pub(super) docker: DockerLocalConfig,
}

#[derive(Debug)]
pub struct ParkingHeld {
    attempt: Uuid,
    reason: String,
}

impl std::fmt::Display for ParkingHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "suspension_held: attempt {}: {}",
            self.attempt, self.reason
        )
    }
}
impl std::error::Error for ParkingHeld {}

impl ParkingHeld {
    pub(super) fn new(attempt: Uuid, error: anyhow::Error) -> Self {
        Self {
            attempt,
            reason: format!("{error:#}"),
        }
    }
}

impl LiveParking {
    pub(super) fn dispatch(&self) -> SuspensionDispatch {
        SuspensionDispatch::new(
            self.directory.clone(),
            self.binding.clone(),
            self.client.lifecycle.clone(),
        )
    }

    pub(super) async fn park(
        self,
        packet: Packet,
        attempt: &crate::native::journal::Attempt,
        endpoint: Option<Arc<HarnessCheckpoint>>,
    ) -> Result<()> {
        let id = self.binding.attempt_id;
        self.run(packet, attempt, endpoint)
            .await
            .map_err(|err| ParkingHeld::new(id, err).into())
    }

    async fn run(
        self,
        packet: Packet,
        attempt: &crate::native::journal::Attempt,
        endpoint: Option<Arc<HarnessCheckpoint>>,
    ) -> Result<()> {
        let host = attempt
            .native_host
            .clone()
            .context("native host history absent")?;
        let workspace = attempt
            .result
            .as_ref()
            .context("docker workspace history absent")?
            .scope
            .workspace
            .path
            .clone();
        let codex = attempt
            .reservation
            .offer
            .offered
            .offer
            .manifest
            .harness
            .harness
            .as_str()
            == "codex";
        let driver =
            crate::native::launch::claude_driver_dir(&host.intent.host_root, host.intent.launch_id);
        let parked = tokio::task::spawn_blocking(move || {
            let dispatch = self.dispatch();
            let owner = match self.binding.session {
                SessionIdentity::Remote {
                    node_id, boot_id, ..
                } => Ownership {
                    node_id,
                    boot_id,
                    attempt_id: self.binding.attempt_id,
                },
                _ => anyhow::bail!("suspension has no remote writer ownership"),
            };
            ensure!(
                host.started_receipt.is_some(),
                "native Started receipt absent"
            );
            ensure!(
                host.intent.binding.session == self.binding.session,
                "native launch binding changed"
            );
            let runtime = suspension_runtime()?;
            let mut ports = DockerPorts {
                agent: endpoint.map(|endpoint| {
                    HarnessLifecycle::on_runtime(
                        endpoint,
                        self.client.artifacts.clone(),
                        runtime.clone(),
                    )
                }),
                runtime: runtime.clone(),
                docker: self.docker,
                owner,
                host,
                workspace,
                codex,
            };
            let layout = CredentialLayout::new(&driver, &driver);
            let result =
                dispatch.suspend_on(&packet, layout, self.client.artifacts, &mut ports, runtime);
            if let Ok(ref parked) = result
                && matches!(parked.report.stop, StopObservation::ReportedStopped { .. })
            {
                crate::native::launch::wipe_claude_driver_secrets(&driver);
            }
            result
        })
        .await
        .context("suspension worker failed")??;
        verify_parked(&parked)?;
        tracing::info!(
            attempt = %parked.report.binding.attempt_id,
            continuation = %parked.report.continuation.continuation_id,
            parking_message = %parked.receipt.message_id,
            "retained suspension acknowledged"
        );
        Ok(())
    }
}

fn verify_parked(parked: &Suspended) -> Result<()> {
    match &parked.report.disposition {
        SuspensionDisposition::RetainedSuspended => {
            ensure!(
                parked.report.compute_released
                    && aq_lifecycle_protocol::stop_proof_receipt(
                        &parked.report.stop,
                        &parked.report.central_receipts,
                    )
                    .is_some(),
                "parking receipt lacks retained writer-stop and compute-release evidence"
            );
            Ok(())
        }
        SuspensionDisposition::Held { reason } => anyhow::bail!("{}", reason.as_str()),
        _ => anyhow::bail!("parking receipt did not release the predecessor"),
    }
}

pub(super) fn parking_recorded(state: &std::path::Path, binding: &Binding) -> Result<bool> {
    let dir = directory(state, binding.attempt_id);
    let Some(packet) = SuspensionDispatch::read(&dir)? else {
        return Ok(false);
    };
    let layout = CredentialLayout::new(&dir, &dir);
    let result = Suspender::new(dir, binding.clone(), layout)
        .recorded(&packet)?
        .context("authoritative parking receipt absent")?;
    verify_parked(&result)?;
    Ok(true)
}

/// Recover a journaled dispatch before the service's ordinary result salvage.
pub async fn recover_parking(
    worker: &WorkerConfig,
    config: &NativeConfig,
    id: Uuid,
) -> Result<bool> {
    let directory = directory(&config.state_dir, id);
    if !directory.join("directive.json").try_exists()? {
        return Ok(false);
    }
    let _held = lock_recovery_scope(config)?;
    let journal = Journal::open(
        &config.state_dir.join("journal"),
        worker.node_id,
        config.capacity.clone(),
    )?;
    let attempt = journal
        .state()
        .attempts
        .get(&id)
        .context("suspension attempt absent")?;
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &config.executor
    else {
        anyhow::bail!("suspension journal requires the original docker-local installation");
    };
    let binding = &attempt.reservation.offer.offered.lifecycle_binding;
    let parking = LiveParking {
        client: ParkingClient::from_config(worker)?,
        binding: binding.clone(),
        docker: settings.host.docker_local.clone(),
        directory,
    };
    let packet = parking
        .dispatch()
        .recorded()?
        .context("suspension directive disappeared")?;
    let endpoint = parking
        .directory
        .join("input-fence.json")
        .try_exists()?
        .then(|| HarnessCheckpoint::open(&parking.directory, parking.binding.clone(), vec![]))
        .transpose()?
        .map(Arc::new);
    parking.park(packet, attempt, endpoint).await?;
    ensure!(
        parking_recorded(&config.state_dir, binding)?,
        "authoritative parking receipt absent after recovery"
    );
    Ok(true)
}

struct DockerPorts {
    agent: Option<HarnessLifecycle>,
    runtime: Arc<tokio::runtime::Runtime>,
    docker: DockerLocalConfig,
    owner: Ownership,
    host: NativeHostHistory,
    workspace: std::path::PathBuf,
    codex: bool,
}

impl DockerPorts {
    fn agent(&mut self) -> Result<&mut HarnessLifecycle> {
        self.agent
            .as_mut()
            .context("installed harness checkpoint producer absent")
    }

    async fn exact_sandbox(&self) -> Result<(DockerLocalBackend, SandboxIdentity, String)> {
        let mut backend = DockerLocalBackend::connect_unix(self.docker.clone()).await?;
        let mut candidates = backend
            .list_owned(self.owner.node_id)
            .await?
            .into_iter()
            .filter(|entry| entry.sandbox.owner.attempt_id == self.owner.attempt_id);
        let sandbox = candidates
            .next()
            .context("suspension sandbox absent")?
            .sandbox;
        ensure!(
            candidates.next().is_none(),
            "suspension sandbox ownership is ambiguous"
        );
        ensure!(
            sandbox.owner == self.owner,
            "suspension sandbox has a stale owner"
        );
        let container = backend
            .container_id(&sandbox)
            .await?
            .context("suspension container absent")?;
        crate::sandbox_driver::staging::require_started(&self.workspace, &sandbox, &container)
            .context("suspension sandbox staging proof is absent or stale")?;
        Ok((backend, sandbox, container))
    }

    fn writer_digest(
        &self,
        sandbox: &SandboxIdentity,
        container: &str,
    ) -> Result<aq_lifecycle_protocol::Digest> {
        let guardian = self
            .host
            .guardian
            .as_ref()
            .context("suspension guardian identity absent")?;
        Ok(aq_lifecycle_protocol::Digest::of(&serde_json::to_vec(&(
            guardian, sandbox, container,
        ))?))
    }
}

impl SuspensionPorts for DockerPorts {
    fn request_checkpoint(
        &mut self,
        request: &CheckpointRequest,
    ) -> Result<Option<RetentionReceipt>> {
        self.agent()?.request_checkpoint(request)
    }

    fn close_input(&mut self) -> Result<InputFence> {
        self.agent()?.close_input()
    }

    fn stop_writers(&mut self) -> Result<WriterStop> {
        let (mut backend, sandbox, container) = self.runtime.block_on(self.exact_sandbox())?;
        let observation = crate::native::launch::stop_parking_host(&self.host)
            .context("native guardian stop unproven")?;
        self.runtime
            .block_on(backend.stop_staged(&sandbox, &container))?;
        let observed = aq_session_host::ownership::raw_boot_ms();
        Ok(WriterStop::Stopped {
            proof: StopProof {
                guardian_instance_id: observation.guardian.nonce,
                writer_set_digest: self.writer_digest(&sandbox, &container)?,
                stopped_at_boot_ms: observed,
            },
            // The native guardian reaps its process tree. Docker proves the
            // staged container as one writer group.
            writer_count: u32::try_from(observation.reaped_count.saturating_add(1))?,
            observed_at_ms: aq_handoff_note::now_ms(),
        })
    }

    fn capture_source(
        &mut self,
        _: &CredentialLayout,
    ) -> Result<std::result::Result<SourceArchive, Unsupported>> {
        let plan = aq_node_git::workspaces::load(&self.workspace)?;
        if plan
            .workspaces
            .iter()
            .any(|project| project.access == aq_node_git::workspaces::Access::Write)
        {
            return Ok(Err(Unsupported(
                "suspension cannot capture separate writable project checkouts",
            )));
        }
        let (mut backend, sandbox, container) = self.runtime.block_on(self.exact_sandbox())?;
        let logins = if self.codex {
            let auth = self
                .runtime
                .block_on(backend.read_file(&sandbox, "/aq/home/codex/auth.json"))
                .context("read stopped Codex login for source redaction")?;
            let auth = zeroize::Zeroizing::new(auth);
            aq_handoff_note::harness::codex_login_tokens(&auth)?
        } else {
            Vec::new()
        };
        let tree = self
            .runtime
            .block_on(backend.stopped_work_tree(&sandbox, MAX_SOURCE_BYTES))?;
        ensure!(
            self.runtime
                .block_on(backend.container_id(&sandbox))?
                .as_deref()
                == Some(&container),
            "suspension container changed during snapshot"
        );
        crate::sandbox_driver::projects::refuse_credentials(&tree, &[])?;
        let secrets =
            aq_handoff_note::Secrets::of_tokens(logins.iter().map(|t| t.as_slice()).collect(), []);
        if tree
            .iter()
            .flat_map(aq_sandbox_archive::workspace::tree_bytes)
            .any(|bytes| {
                secrets.holds(bytes)
                    || self
                        .agent
                        .as_ref()
                        .is_some_and(|agent| agent.holds_login(bytes))
            })
        {
            return Ok(Err(Unsupported("retained state contains credential bytes")));
        }
        let mut entries = Vec::new();
        for item in tree {
            match item {
                TreeEntry::File { path, mode, data } => entries.push(Entry {
                    path,
                    mode,
                    data: base64::engine::general_purpose::STANDARD.encode(data),
                }),
                TreeEntry::Dir { .. } => {}
                TreeEntry::Symlink { .. } => {
                    return Ok(Err(Unsupported("unsupported snapshot content: symlink")));
                }
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Ok(SourceArchive {
            format: FORMAT.into(),
            entries,
        }))
    }

    fn reconcile_effects(
        &mut self,
        fence: &InputFence,
        pending: &[Uuid],
    ) -> Result<EffectsObservation> {
        self.agent()?.reconcile_effects(fence, pending)
    }

    fn release_compute(&mut self, stop: &StopObservation) -> Result<()> {
        let StopObservation::ReportedStopped {
            writer_set_digest, ..
        } = stop
        else {
            anyhow::bail!("compute release requires stopped-writer evidence");
        };
        let (mut backend, sandbox, container) = self.runtime.block_on(self.exact_sandbox())?;
        ensure!(
            &self.writer_digest(&sandbox, &container)? == writer_set_digest
                && self.runtime.block_on(backend.inspect(&sandbox))?.state == SandboxState::Stopped,
            "suspension writer set is no longer proven stopped"
        );
        Ok(())
    }

    fn release_disk(&mut self, _: &ArtifactRef) -> Result<()> {
        anyhow::bail!("protected disk release requires its own dispatch")
    }
}
