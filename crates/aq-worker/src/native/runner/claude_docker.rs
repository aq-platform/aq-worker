//! MS1 executor: Claude Code in a docker-local sandbox, driven from the
//! node through the existing native pipeline (grant, Started/Stopped, result
//! channel, source capture and report are unchanged).
use super::*;
mod sandbox;
use crate::native::{
    adapter::result_profile::{ExpectedResultAdapter, ResultAdapterDefinition},
    launch::claude_docker::{
        AntigravityDockerHost, ClaudeDockerHostConfig, ClaudeDockerHostProfile, CodexDockerHost,
        DockerHarness, select_harness,
    },
    result::ResultInstallationPins,
};
use aq_session_protocol::{ArtifactRef, Digest, HarnessSettings};
use aq_terminal_bridge::http::{NodeCredential, RelayHttp};
pub(crate) use sandbox::stop_attempt_sandbox;
pub use sandbox::{
    destroy_claimed_sandboxes, release_claimed_sandboxes, release_preserved_sandbox,
    write_back_login,
};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeDockerSettings {
    pub host: ClaudeDockerHostConfig,
    pub environment: ArtifactRef,
    /// Accepted and ignored since spec 0014 (any offered plan is launched). It can
    /// be deleted from templates; it is still read so installed ones load.
    #[serde(default)]
    pub permissions_digest: Option<Digest>,
    /// Codex in the same sandbox template, for offers that select the `codex`
    /// harness.
    #[serde(default)]
    pub codex: Option<CodexDockerSettings>,
    #[serde(default)]
    pub opencode: Option<OpenCodeDockerSettings>,
    #[serde(default)]
    pub antigravity: Option<AntigravityDockerSettings>,
}

pub use aq_antigravity_mapper::docker_local::AntigravityDockerSettings;
pub use aq_codex_mapper::docker_local::CodexDockerSettings;
pub use aq_opencode_mapper::docker_local::OpenCodeDockerSettings;

/// The result pins of one selected docker-local result adapter definition.
fn result_pins(
    adapter: &ArtifactRef,
    definition: &ResultAdapterDefinition,
) -> Result<ResultInstallationPins> {
    let pins =
        ResultInstallationPins::of(adapter, definition, definition.permission_digest.clone());
    pins.validate()?;
    Ok(pins)
}
/// Codex pins from the node's Codex settings: a Codex docker-local definition,
/// selected independently of the Claude one.
fn codex_result_pins(
    config: &NativeConfig,
    codex: &CodexDockerSettings,
) -> Result<ResultInstallationPins> {
    ensure!(
        codex.adapter != config.adapter && codex.executable.is_absolute(),
        "Codex docker-local settings must select their own result adapter"
    );
    installed_pins(
        config,
        &codex.composite_definition,
        &codex.adapter,
        &codex.environment,
        ResultAdapterDefinition::is_codex_docker,
        "Codex",
    )
}

fn installed_pins(
    config: &NativeConfig,
    file: &std::path::Path,
    adapter: &ArtifactRef,
    environment: &ArtifactRef,
    matches_profile: fn(&ResultAdapterDefinition) -> bool,
    name: &str,
) -> Result<ResultInstallationPins> {
    let definition = ResultAdapterDefinition::decode(&config::private_file(file, 16384)?)?;
    ensure!(
        matches_profile(&definition),
        "selected result adapter is not the {name} docker-local profile"
    );
    definition.validate_selected(ExpectedResultAdapter {
        adapter,
        runtime: &config.runtime,
        environment,
    })?;
    result_pins(adapter, &definition)
}
/// Spec 0017: an offer in an admitted environment names that environment's result
/// adapter Definition (`harness.adapter`) and definition (`harness.environment`). The
/// node's installed pins hold for them; the result channel then requires the offer's
/// retained Definition to select exactly these pins, else it refuses before launch.
#[cfg(feature = "project_environments")]
pub fn offered_pins(
    installed: &ResultInstallationPins,
    offered: &aq_session_protocol::HarnessSettings,
) -> ResultInstallationPins {
    let (adapter, environment) = (offered.adapter.clone(), offered.environment.clone());
    ResultInstallationPins {
        adapter,
        environment,
        ..installed.clone()
    }
}
/// The result pins for the harness an offer selects (`harness.harness`).
pub fn launch_pins(
    harness: &str,
    claude: Option<&ResultInstallationPins>,
    codex: Option<&ResultInstallationPins>,
    opencode: Option<&ResultInstallationPins>,
    antigravity: Option<&ResultInstallationPins>,
) -> Result<(DockerHarness, ResultInstallationPins)> {
    let selected = select_harness(
        harness,
        codex.is_some(),
        opencode.is_some(),
        antigravity.is_some(),
    )?;
    let pins = match selected {
        DockerHarness::Claude => claude.context("Claude result pins absent")?,
        DockerHarness::Codex => codex.context("Codex result pins absent")?,
        DockerHarness::OpenCode => opencode.context("OpenCode result pins absent")?,
        DockerHarness::Antigravity => antigravity.context("Antigravity result pins absent")?,
    };
    Ok((selected, pins.clone()))
}

pub struct ClaudeDockerExecutor {
    node_id: uuid::Uuid,
    relay: RelayHttp,
    transfer: crate::transfer_client::TransferClient,
    profile: Option<Arc<ClaudeDockerHostProfile>>,
    pins: Option<ResultInstallationPins>,
    /// Set when the node also runs Codex (`ClaudeDockerSettings::codex`).
    codex_pins: Option<ResultInstallationPins>,
    opencode_pins: Option<ResultInstallationPins>,
    antigravity_pins: Option<ResultInstallationPins>,
    result_root: Option<PathBuf>,
    /// The node's Git configuration (install-link checks of a sandbox copy-back).
    node_git: Option<aq_node_git::Config>,
    conversation_outbox: Option<PathBuf>,
    /// The node's enrollment (origin, credential, Access), for the agent channel.
    issuance: aq_agent_channel::NodeLink,
    lifecycle: Option<super::parking::Transport>,
    /// The node's observation store, set by the service before the preflight.
    pub observations: Option<aq_observation_store::node::Observations>,
    pub transcript_bound: Option<aq_handoff_note::TranscriptBound>,
}
impl ClaudeDockerExecutor {
    pub fn configured(worker: &WorkerConfig) -> Result<Self> {
        let relay = node_relay(worker)?;
        Ok(Self {
            node_id: worker.node_id,
            relay,
            transfer: crate::transfer_client::TransferClient::from_config(worker, 1)?,
            profile: None,
            pins: None,
            codex_pins: None,
            opencode_pins: None,
            antigravity_pins: None,
            result_root: None,
            node_git: None,
            conversation_outbox: None,
            observations: None,
            transcript_bound: None,
            issuance: aq_agent_channel::NodeLink::new(
                &worker.server_url,
                &worker.credential,
                worker.cf_client_id.as_deref(),
                worker.cf_client_secret.as_deref(),
            )?,
            lifecycle: None,
        })
    }
}
/// The node's terminal relay connection.
pub(crate) fn node_relay(worker: &WorkerConfig) -> Result<RelayHttp> {
    let access = match (&worker.cf_client_id, &worker.cf_client_secret) {
        (Some(id), Some(secret)) => Some((id, secret)),
        (None, None) => None,
        _ => anyhow::bail!("Access client id and secret must both be set"),
    };
    let credential = NodeCredential::new(worker.credential.clone())?;
    let local = reqwest::Url::parse(&worker.server_url).is_ok_and(|u| u.scheme() == "http");
    let mut relay = if local {
        RelayHttp::trusted_local_node(&worker.server_url, &credential)?
    } else {
        RelayHttp::new(&worker.server_url, &credential)?
    };
    if let Some((id, secret)) = access {
        relay = relay.with_access(id, secret)?;
    }
    Ok(relay)
}
impl ClaudeDockerExecutor {
    pub fn with_lifecycle(mut self, worker: &WorkerConfig) -> Result<Self> {
        self.lifecycle = Some(super::parking::Transport::new(worker)?);
        Ok(self)
    }
    /// Select installed result pins for an offered harness.
    pub fn select_launch_pins(
        &self,
        harness: &HarnessSettings,
    ) -> Result<(DockerHarness, ResultInstallationPins)> {
        let (selected, pins) = launch_pins(
            harness.harness.as_str(),
            self.pins.as_ref(),
            self.codex_pins.as_ref(),
            self.opencode_pins.as_ref(),
            self.antigravity_pins.as_ref(),
        )?;
        if selected == DockerHarness::OpenCode {
            ensure!(
                harness.adapter == pins.adapter && harness.environment == pins.environment,
                "OpenCode offer differs from the installed result adapter or environment"
            );
        }
        Ok((selected, pins))
    }

    pub fn with_conversation_outbox(mut self, directory: Option<PathBuf>) -> Self {
        self.conversation_outbox = directory;
        self
    }
}
impl NativeExecutor for ClaudeDockerExecutor {
    fn preflight(&mut self, config: &NativeConfig) -> Result<()> {
        ensure!(
            self.profile.is_none(),
            "Claude executor already preflighted"
        );
        let Some(super::codex::ExecutorConfig::ClaudeDockerLocalResultLocal {
            settings,
            composite_definition,
        }) = &config.executor
        else {
            anyhow::bail!("Claude docker-local executor settings absent");
        };
        let pins = installed_pins(
            config,
            composite_definition,
            &config.adapter,
            &settings.environment,
            ResultAdapterDefinition::is_claude_docker,
            "Claude",
        )?;
        let codex_pins = settings
            .codex
            .as_ref()
            .map(|codex| codex_result_pins(config, codex))
            .transpose()?;
        // The service keeps it outside the state, in a short runtime dir (socket paths).
        ensure!(
            settings.host.renderer == config.renderer
                && !config.state_dir.starts_with(&settings.host.root)
                && !settings.host.root.starts_with(&config.git_root),
            "Claude host root must be separate from the state and Git roots"
        );
        let mut profile = ClaudeDockerHostProfile::new(settings.host.clone())?
            .with_issuance(self.issuance.clone())
            .with_conversation_outbox(self.conversation_outbox.clone());
        if let Some(codex) = &settings.codex {
            profile = profile.with_codex(CodexDockerHost {
                executable: codex.executable.clone(),
                runtime_bundle: codex.runtime_bundle.clone(),
            })?;
        }
        let opencode_pins = if let Some(opencode) = &settings.opencode {
            let pins = installed_pins(
                config,
                &opencode.composite_definition,
                &opencode.adapter,
                &opencode.environment,
                ResultAdapterDefinition::is_opencode_docker,
                "OpenCode",
            )?;
            profile = profile.with_opencode(opencode.host()?)?;
            Some(pins)
        } else {
            None
        };
        let antigravity_pins = if let Some(antigravity) = &settings.antigravity {
            let pins = installed_pins(
                config,
                &antigravity.composite_definition,
                &antigravity.adapter,
                &antigravity.environment,
                ResultAdapterDefinition::is_antigravity_docker,
                "Antigravity",
            )?;
            profile = profile.with_antigravity(AntigravityDockerHost {
                executable: antigravity.executable.clone(),
            })?;
            Some(pins)
        } else {
            None
        };
        profile.observations = self.observations.clone();
        profile.transcript_bound = self.transcript_bound;
        self.profile = Some(Arc::new(profile));
        self.pins = Some(pins);
        self.codex_pins = codex_pins;
        self.opencode_pins = opencode_pins;
        self.antigravity_pins = antigravity_pins;
        self.result_root = Some(config.state_dir.join("result"));
        self.node_git = config.node_git.clone();
        Ok(())
    }
    fn execute<'a>(
        &'a mut self,
        pipeline: Arc<InputPipeline>,
        grant: DurablePhaseExecution,
        shutdown: watch::Receiver<bool>,
    ) -> ExecutionFuture<'a> {
        Box::pin(async move {
            ensure!(!*shutdown.borrow(), "shutdown requested before launch");
            let profile = self
                .profile
                .clone()
                .context("Claude executor not preflighted")?;
            let id = grant.history().attempt_id();
            // The offer selects the harness; the launch profile maps the same manifest.
            let (harness, binding, offer_digest) = {
                let state = pipeline.snapshot().await?;
                let attempt = state.attempts.get(&id).context("native attempt absent")?;
                let (binding, offer_digest) = super::parking::offered_successor(attempt)?;
                let offered = &attempt.reservation.offer.offered;
                (
                    offered.offer.manifest.harness.clone(),
                    binding,
                    offer_digest,
                )
            };
            let (_, mut pins) = self.select_launch_pins(&harness)?;
            // Spec 0017: held for the whole attempt; an unheld environment is refused here.
            #[cfg(feature = "project_environments")]
            let _lease = {
                let held = &profile.config().docker_local.environments;
                let lease = held.select(&pins.environment, &harness.environment)?;
                // Boot offers keep the installed pins, so their adapter is compared exactly.
                if lease.is_some() {
                    pins = offered_pins(&pins, &harness);
                }
                lease
            };
            let root = self.result_root.clone().context("result root absent")?;
            // worker-lifecycle/v1 successor discovery (aq-server
            // `protocol/worker-lifecycle/v1`, "Discover an admitted successor
            // before attachment"): a successor AQ handed a parked predecessor's
            // claim attaches and hydrates its continuation here, before the
            // launch boundary, and its hydrated retained source replaces the
            // fresh checkout in the prepared worktree the sandbox is built
            // from; its bootstrap instructions stay outside that worktree and
            // reach the session under `/aq/in`. A null lookup launches unchanged; any
            // refusal refuses the launch (`hibernation::successor`). Once the
            // session runs, its agent acknowledges AQ directly and the worker
            // forwards AQ's receipt as the BootstrapAck ("Read the agent
            // acknowledgment receipt", below).
            let mut successor_dir = None;
            if let Some(transport) = &self.lifecycle {
                let state = root.parent().context("slot state root")?;
                let dir = super::parking::continuation_directory(state, id);
                if let Some(woken) = transport
                    .continue_successor(&binding, &offer_digest, dir.clone())
                    .await?
                {
                    let worktree = grant.history().workspace_path().to_owned();
                    let git = (self.node_git.as_ref())
                        .map_or_else(|| PathBuf::from("git"), |c| c.git.clone());
                    let installed = dir.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::hibernation::successor::install(&installed, &worktree, id, &git)
                    })
                    .await??;
                    successor_dir = Some(dir);
                    tracing::info!(
                        attempt_id = %id,
                        attachment_digest = %woken.attachment_digest.as_str(),
                        gate = ?woken.gate,
                        "native successor continuation hydrated and installed as the sandbox workspace before launch"
                    );
                }
            }
            pins.permission_digest = pipeline.phase_permission_digest(&grant).await?;
            let channel = pipeline
                .create_result_channel_in_namespace(&grant, root.clone(), pins)
                .await?;
            let launched = pipeline
                .launch_phase_claude_docker_result(&grant, profile.clone(), channel)
                .await?;
            let what = "Claude driver host did not establish Running; retained closure requires reconciliation";
            let host = super::codex::running_or_stopped(&pipeline, id, launched, what).await?;
            // A woken successor's gate opens on AQ's receipt for its agent's
            // acknowledgment; forwarding runs beside the session until it ends.
            let _forwarding = successor_dir
                .zip(self.lifecycle.as_ref())
                .map(|(dir, transport)| transport.forward_acknowledgment(binding.clone(), dir));
            // MS1 review S2: the host's stop proof does not cover the sandbox,
            // and its short stop grace kills the driver first. So the sandbox
            // stop is confirmed BEFORE the host stop; else Stopped is withheld.
            let driver_dir = host.claude_driver_dir();
            let docker_local = profile.config().docker_local.clone();
            let (docker, node) = (docker_local.clone(), self.node_id);
            let pre_stop = sandbox::before_host_stop(
                docker_local,
                (node, id),
                driver_dir.clone(),
                self.issuance.clone(),
            );
            // A stop without a result claim: the driver may not have copied the sandbox's
            // work back. Copy it from the stopped sandbox before the worktree is retained.
            let workspace = {
                let state = pipeline.snapshot().await?;
                let attempt = state.attempts.get(&id).context("native attempt absent")?;
                let history = attempt.result.as_ref().context("result history absent")?;
                history.scope.workspace.path.clone()
            };
            let (copy_docker, node_git) = (docker.clone(), self.node_git.clone());
            let before_unclaimed_retention: super::codex::PreStop = Box::new(move || {
                Box::pin(async move {
                    let copied = super::recovery::copy_back_stopped_sandbox(
                        copy_docker,
                        node,
                        id,
                        &workspace,
                        node_git.as_ref(),
                    )
                    .await?;
                    tracing::warn!(attempt_id = %id, changed = copied.len(), "stopped sandbox work copied back before unclaimed retention");
                    Ok(())
                })
            });
            let driven = super::codex::RunningHost::new(pipeline, host, grant.deadline_ns())
                .drive(
                    self.relay.clone(),
                    shutdown,
                    super::codex::DriveOptions {
                        transfer: Some(self.transfer.clone()),
                        local_renewal: true,
                        pre_stop: Some(pre_stop),
                        parking: self
                            .lifecycle
                            .clone()
                            .map(|transport| super::parking::Parking {
                                transport,
                                state: super::parking::directory(
                                    root.parent().expect("slot state root"),
                                    id,
                                ),
                                binding,
                                docker: docker.clone(),
                            }),
                        before_unclaimed_retention: Some(before_unclaimed_retention),
                        ..Default::default()
                    },
                )
                .await;
            if driven
                .as_ref()
                .is_err_and(|e| e.is::<super::codex::Detached>())
            {
                return driven.map(drop); // still running: its driver keeps its files
            }
            // Without a claim the stopped sandbox is kept for the operator, even once its
            // work is retained centrally: only a reported claim releases it here.
            let claimed = matches!(driven, Ok(super::codex::DriveOutcome::Reported));
            if let Ok(super::codex::DriveOutcome::Unclaimed(report)) = &driven {
                report.record();
            }
            let driven = driven.map(drop);
            if let Some(dir) = &driver_dir {
                crate::native::launch::wipe_claude_driver_secrets(dir);
            }
            // Retained and reported, so claimed: the stopped sandbox goes unless the driver
            // preserved it (work never copied back). One retry; a service slot's settle
            // (release_claimed_sandboxes) or the operator releases what is left.
            let host_root = driver_dir.as_deref().and_then(std::path::Path::parent);
            if let (Ok(()), Some(root), true) = (&driven, host_root, claimed) {
                sandbox::release_reported_sandbox(&docker, root, node, id).await;
            }
            driven
        })
    }
}

/// Installed executor selected by the operator configuration.
pub enum InstalledExecutor {
    Codex(Box<CodexExecutor>),
    Claude(Box<ClaudeDockerExecutor>),
}
impl InstalledExecutor {
    pub fn configured(worker: &WorkerConfig, config: &NativeConfig) -> Result<Option<Self>> {
        Ok(match &config.executor {
            None => None,
            Some(super::codex::ExecutorConfig::ClaudeDockerLocalResultLocal { .. }) => Some(
                Self::Claude(Box::new(ClaudeDockerExecutor::configured(worker)?)),
            ),
            Some(_) => Some(Self::Codex(Box::new(CodexExecutor::configured(
                worker, config,
            )?))),
        })
    }
}
impl NativeExecutor for InstalledExecutor {
    fn preflight(&mut self, config: &NativeConfig) -> Result<()> {
        match self {
            Self::Codex(e) => e.preflight(config),
            Self::Claude(e) => e.preflight(config),
        }
    }
    fn execute<'a>(
        &'a mut self,
        pipeline: Arc<InputPipeline>,
        grant: DurablePhaseExecution,
        shutdown: watch::Receiver<bool>,
    ) -> ExecutionFuture<'a> {
        match self {
            Self::Codex(e) => e.execute(pipeline, grant, shutdown),
            Self::Claude(e) => e.execute(pipeline, grant, shutdown),
        }
    }
}

#[cfg(test)]
mod sandbox_stop_tests {
    use super::sandbox::stop_owned_sandboxes;
    use crate::backend::{
        CreateRequest, FakeBackend, Fault, Ownership, PlacementBackend, PrivateMaterial,
        SandboxState, TemplateDigest,
    };
    use uuid::Uuid;
    const TEMPLATE: &str =
        "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    async fn running(
        backend: &mut FakeBackend,
        node: Uuid,
        attempt: Uuid,
    ) -> crate::backend::SandboxIdentity {
        let owner = Ownership {
            node_id: node,
            boot_id: Uuid::new_v4(),
            attempt_id: attempt,
        };
        let request = CreateRequest::new(
            owner,
            TemplateDigest::parse(TEMPLATE).unwrap(),
            u64::MAX / 2,
            vec![],
        );
        let sandbox = backend.create(&request).await.unwrap();
        backend
            .deliver_private_material(&sandbox, PrivateMaterial::new(b"fixture".to_vec()))
            .await
            .unwrap();
        backend.start_runner(&sandbox).await.unwrap();
        assert_eq!(
            backend.inspect(&sandbox).await.unwrap().state,
            SandboxState::Running
        );
        sandbox
    }

    /// MS1 review S2: the attempt's sandbox is stopped and confirmed before the
    /// host stop is reported; an unconfirmed stop is an error (stop uncertain),
    /// and other attempts' sandboxes are never touched.
    #[tokio::test]
    async fn attempt_sandbox_stop_must_be_confirmed() {
        let (node, attempt, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut backend = FakeBackend::default();
        let mine = running(&mut backend, node, attempt).await;
        let theirs = running(&mut backend, node, other).await;
        stop_owned_sandboxes(&mut backend, node, attempt)
            .await
            .unwrap();
        assert_eq!(
            backend.inspect(&mine).await.unwrap().state,
            SandboxState::Stopped
        );
        assert_eq!(
            backend.inspect(&theirs).await.unwrap().state,
            SandboxState::Running
        );
        // Already stopped: nothing to do.
        stop_owned_sandboxes(&mut backend, node, attempt)
            .await
            .unwrap();

        backend.inject(Fault::StopFailure);
        let error = stop_owned_sandboxes(&mut backend, node, other)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("stop uncertain"), "{error:#}");
        assert_eq!(
            backend.inspect(&theirs).await.unwrap().state,
            SandboxState::Running
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn worker(id: Option<&str>, secret: Option<&str>) -> WorkerConfig {
        WorkerConfig {
            server_url: "https://aq.example.com".into(),
            node_id: uuid::Uuid::from_u128(1),
            credential: "node-credential".into(),
            cf_client_id: id.map(Into::into),
            cf_client_secret: secret.map(Into::into),
        }
    }
    #[test]
    fn claude_executor_accepts_access_enrollment_and_refuses_half() {
        assert!(ClaudeDockerExecutor::configured(&worker(Some("id"), Some("s3cret"))).is_ok());
        assert!(ClaudeDockerExecutor::configured(&worker(None, None)).is_ok());
        for half in [worker(Some("id"), None), worker(None, Some("s"))] {
            let e = ClaudeDockerExecutor::configured(&half).err().unwrap();
            assert!(e.to_string().contains("must both be set"), "{e:#}");
        }
    }
}
