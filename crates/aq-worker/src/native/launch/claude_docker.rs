//! MS1 production host profile: the private session host runs the node-side
//! docker-local driver (`crate::sandbox_driver`) as its single pane program.
//! The driver, not this process, owns the sandbox; this profile owns only the
//! host, its pinned programs and the driver's private launch inputs.
use super::*;
use crate::backend::docker_local::DockerLocalConfig;
use crate::backend::{Ownership, ResourceLimits, TemplateDigest};
use aq_session_host::{
    AdapterLaunch, HarnessAdapter, HarnessReadiness, LocalCommand,
    observed::{
        MAX_NATIVE_EXEC_BYTES, MAX_NATIVE_EXEC_POOL_BYTES, NativeExecObservationProfile,
        NativeExecPool, ObservedAdapterQualification, ObservedHarnessAdapter,
    },
};
use aq_session_protocol::{ArtifactRef, Validate};
use serde::{Deserialize, Serialize};
use std::{
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedFile {
    pub path: PathBuf,
    pub artifact: ArtifactRef,
}
impl PinnedFile {
    pub fn checkpoint_worker(&self) -> crate::backend::docker_local::CheckpointWorker {
        crate::backend::docker_local::CheckpointWorker {
            source: self.path.clone(),
            digest: self.artifact.digest.as_str().to_owned(),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeDockerHostConfig {
    pub root: PathBuf,
    pub helper: PinnedFile,
    pub tmux: PinnedFile,
    pub renderer: ArtifactRef,
    pub columns: u16,
    pub rows: u16,
    pub docker_local: DockerLocalConfig,
    pub template: TemplateDigest,
    /// Claude Code inside the template image.
    pub claude_executable: PathBuf,
    /// Legacy configuration compatibility; streamed workspace transfers ignore this value.
    pub max_workspace_bytes: u64,
    /// Spec 0006 §5.4: every attempt gets an agent channel or does not
    /// launch. Only an explicit `"disabled"` runs agents with no path back.
    #[serde(default, skip_serializing_if = "ChannelMode::is_required")]
    pub agent_channel: ChannelMode,
    /// Per-project warm build caches (`aq_sandbox_archive::build_cache`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_cache: Option<aq_sandbox_archive::build_cache::BuildCacheConfig>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelMode {
    #[default]
    Required,
    Disabled,
}
impl ChannelMode {
    pub(crate) fn is_required(&self) -> bool {
        *self == Self::Required
    }
}
impl ClaudeDockerHostConfig {
    /// Where each attempt's agent channel directory lives (`<root>/<attempt>`).
    pub fn channel_root(&self) -> PathBuf {
        self.root.join("channels")
    }
}
pub use aq_antigravity_mapper::docker_local::AntigravityDockerHost;
pub use aq_codex_mapper::docker_local::CodexDockerHost;
pub use aq_opencode_mapper::docker_local::{OPENCODE_HOME, OpenCodeDockerHost};

pub use aq_handoff_note::harness::{DriverHarness as DockerHarness, select_harness};
/// In-sandbox private home of a Codex attempt (`CODEX_HOME`).
pub const CODEX_HOME: &str = "/aq/home/codex";
pub struct ClaudeDockerHostProfile {
    pub(super) config: ClaudeDockerHostConfig,
    pub(super) root: RootGuard,
    pub(super) digest: Digest,
    driver: PinnedFile,
    pool: NativeExecPool,
    /// The node's enrollment, for agent-credential issuance. Memory only.
    issuance: Option<aq_agent_channel::NodeLink>,
    conversation_outbox: Option<PathBuf>,
    pub(crate) suspension_root: Option<PathBuf>,
    /// Codex beside Claude; None runs Claude only.
    codex: Option<CodexDockerHost>,
    opencode: Option<OpenCodeDockerHost>,
    antigravity: Option<AntigravityDockerHost>,
    /// The node's observation store; None leaves attempts unobserved.
    pub(crate) observations: Option<aq_observation_store::node::Observations>,
    pub(crate) transcript_bound: Option<aq_handoff_note::TranscriptBound>,
}
use aq_sandbox_archive::hash_file;
/// The driver is this worker's own executable, so the two are always one build.
pub fn own_driver() -> Result<(PinnedFile, u64)> {
    let path = std::fs::canonicalize(std::env::current_exe()?)?;
    let (digest, bytes) = hash_file(&path, MAX_NATIVE_EXEC_BYTES)?;
    let pin = serde_json::json!({"id": "aq.claude-docker-local-driver", "version": env!("CARGO_PKG_VERSION"), "digest": digest});
    let artifact = serde_json::from_value(pin)?;
    Ok((PinnedFile { path, artifact }, bytes))
}
impl ClaudeDockerHostConfig {
    fn validate_dimensions(&self) -> Result<()> {
        ensure!(
            self.columns >= 80
                && self.columns <= 240
                && self.rows > 0
                && self.rows <= 120
                && u32::from(self.columns) * u32::from(self.rows) <= 12000
                && self.claude_executable.is_absolute(),
            "closed Claude docker-local host profile"
        );
        Ok(())
    }
}
impl ClaudeDockerHostProfile {
    pub fn new(config: ClaudeDockerHostConfig) -> Result<Self> {
        config.validate_dimensions()?;
        if config.agent_channel.is_required() {
            tracing::info!(
                worker_version = env!("AQ_WORKER_VERSION"),
                project_environments = cfg!(feature = "project_environments"),
                channel_environment_try = aq_agent_channel::COMMIT_RECORDING_ENABLED,
                commit_route = aq_agent_channel::COMMIT_PATH,
                "worker-local commit capabilities"
            );
            ensure!(
                cfg!(feature = "project_environments"),
                "upgrade_required: {} needs a worker built with project_environments; upgrade the worker image (project_environments={}, channel_environment_try={})",
                aq_agent_channel::COMMIT_PATH,
                cfg!(feature = "project_environments"),
                aq_agent_channel::COMMIT_RECORDING_ENABLED,
            );
            aq_agent_channel::require_commit_support()?;
        }
        for pin in [&config.helper, &config.tmux] {
            pin.artifact.id.validate()?;
            pin.artifact.version.validate()?;
            crate::native::require_canonical_path(&pin.path, "pinned program", None)?;
        }
        ensure!(
            config
                .docker_local
                .templates
                .iter()
                .any(|t| t.digest == config.template),
            "Claude template is not allowlisted for docker-local"
        );
        // No mount alias may expose the channel directories (0006 §5.1).
        (config.docker_local).check_channel_root(&config.root.join("channels"))?;
        let root = RootGuard::open(&config.root, None)?;
        let digest = crate::native::journal::canonical_digest(&config)?;
        let (driver, driver_bytes) = own_driver()?;
        let pool_bytes = (driver_bytes + (1 << 20)).min(MAX_NATIVE_EXEC_POOL_BYTES);
        let pool = NativeExecPool::new(pool_bytes, 1)?;
        let profile = Self {
            config,
            root,
            digest,
            driver,
            pool,
            issuance: None,
            conversation_outbox: None,
            suspension_root: None,
            codex: None,
            opencode: None,
            antigravity: None,
            observations: None,
            transcript_bound: None,
        };
        profile.verify_installation()?;
        // No sweep: a running agent's channel directory waits for re-adoption, and recovery
        // removes the directory of an attempt it stops (`runner::forget_agent_channel`).
        Ok(profile)
    }
    pub fn verify_installation(&self) -> Result<()> {
        self.root.verify()?;
        for pin in [&self.config.helper, &self.config.tmux, &self.driver] {
            let (digest, _) =
                hash_file(&pin.path, aq_session_host::observed::MAX_NATIVE_EXEC_BYTES)?;
            ensure!(
                digest == pin.artifact.digest.as_str(),
                "pinned program changed"
            );
        }
        Ok(())
    }
    pub fn config(&self) -> &ClaudeDockerHostConfig {
        &self.config
    }
    pub fn with_issuance(mut self, issuance: aq_agent_channel::NodeLink) -> Self {
        self.issuance = Some(issuance);
        self
    }
    pub(crate) fn with_conversation_outbox(mut self, directory: Option<PathBuf>) -> Self {
        self.conversation_outbox = directory;
        self
    }
    /// Lets offers select Codex as well. The profile digest then covers the Codex
    /// settings too; a Claude-only profile keeps its digest.
    pub fn with_codex(mut self, codex: CodexDockerHost) -> Result<Self> {
        ensure!(
            codex.executable.is_absolute()
                && codex.executable.to_str().is_some()
                && codex.executable != self.config.claude_executable,
            "closed Codex docker-local host profile"
        );
        self.codex = Some(codex);
        self.refresh_digest()?;
        Ok(self)
    }
    pub fn codex(&self) -> Option<&CodexDockerHost> {
        self.codex.as_ref()
    }
    /// Lets offers select OpenCode as well; the digest covers it only when it is set.
    pub fn with_opencode(mut self, opencode: OpenCodeDockerHost) -> Result<Self> {
        let path = &opencode.executable;
        ensure!(
            crate::native::adapter::recipe::normalized(path)
                && path.to_str().is_some()
                && *path != self.config.claude_executable
                && self.codex.as_ref().is_none_or(|c| c.executable != *path),
            "closed OpenCode docker-local host profile"
        );
        self.opencode = Some(opencode);
        self.refresh_digest()?;
        Ok(self)
    }
    pub fn with_antigravity(mut self, antigravity: AntigravityDockerHost) -> Result<Self> {
        antigravity.validate()?;
        self.antigravity = Some(antigravity);
        self.refresh_digest()?;
        Ok(self)
    }
    fn refresh_digest(&mut self) -> Result<()> {
        self.digest = profile_digest(
            &self.config,
            self.codex.as_ref(),
            self.opencode.as_ref(),
            self.antigravity.as_ref(),
        )?;
        Ok(())
    }
    fn channel_root(&self) -> PathBuf {
        self.config.channel_root()
    }
    /// 0006 §5.4 Launch: credential issued and proxy listening before the
    /// driver (and so the sandbox) exists; any failure refuses the launch.
    fn open_channel(
        &self,
        session: &aq_session_protocol::SessionIdentity,
        not_after_ms: u64,
    ) -> Result<aq_agent_channel::AgentChannel> {
        use aq_agent_channel::{AttemptIdentity, UNAVAILABLE};
        let link = self
            .issuance
            .as_ref()
            .with_context(|| format!("{UNAVAILABLE}: the node has no credential issuance"))?;
        let aq_session_protocol::SessionIdentity::Remote {
            node_id,
            boot_id,
            attempt_id,
            assignment_generation,
            session_id,
        } = *session
        else {
            anyhow::bail!("{UNAVAILABLE}: not a remote node session");
        };
        let identity = AttemptIdentity {
            node_id,
            boot_id,
            attempt_id,
            session_id,
            generation: assignment_generation,
        };
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(self.channel_root())?;
        let directory = self.channel_root().join(attempt_id.to_string());
        tokio::runtime::Handle::try_current()?.block_on(link.open(
            identity,
            directory,
            not_after_ms,
        ))
    }
}
/// The host profile's digest: each optional harness is covered only when set, so a
/// Claude-only or Claude and Codex profile keeps its digest.
pub fn profile_digest(
    config: &ClaudeDockerHostConfig,
    codex: Option<&CodexDockerHost>,
    opencode: Option<&OpenCodeDockerHost>,
    antigravity: Option<&AntigravityDockerHost>,
) -> Result<Digest> {
    use crate::native::journal::canonical_digest;
    if let Some(antigravity) = antigravity {
        return canonical_digest(&(config, codex, opencode, antigravity));
    }
    match (codex, opencode) {
        (None, None) => canonical_digest(config),
        (Some(codex), None) => canonical_digest(&(config, codex)),
        (codex, Some(opencode)) => canonical_digest(&(config, codex, opencode)),
    }
}
/// The node work of a linked worktree's channel: commits, tries and branch fetches. The launch
/// installs it, and so does a worker that re-adopts the running agent.
#[cfg(feature = "project_environments")]
pub(crate) fn serve_worktree(
    channel: &aq_agent_channel::AgentChannel,
    docker: &DockerLocalConfig,
    node: Arc<aq_node_git::Node>,
    (owner, workspace): (Ownership, PathBuf),
    author: Option<aq_worker_protocol::git_author::GitAuthor>,
) {
    channel.set_fetcher(branch_fetch(node.clone(), workspace.clone()));
    let source = SnapshotSource::Worktree(node);
    channel.set_checkpoint(try_checkpoint(docker, source, owner, workspace, author));
}
/// `aq environment try` (aq-server spec 0017 §6.2): the running sandbox's
/// `/aq/work`, read as the copy-back reads it, refused on a credential shape,
/// then committed and pushed to the attempt's try ref, or recorded (aq-node-git).
#[cfg(feature = "project_environments")]
fn try_checkpoint(
    docker: &DockerLocalConfig,
    source: SnapshotSource,
    owner: Ownership,
    workspace: PathBuf,
    author: Option<aq_worker_protocol::git_author::GitAuthor>,
) -> aq_agent_channel::Checkpoint {
    use crate::backend::{PlacementBackend as _, SandboxState, docker_local as dl};
    use aq_agent_channel::{
        CheckpointError::{PushFailed, Refused},
        CommitRecord,
    };
    let docker = docker.clone();
    let source_profile = source.limit(u64::MAX);
    Arc::new(move |guard, record: Option<CommitRecord>| {
        let (docker, source, owner, workspace) = (
            docker.clone(),
            source.clone(),
            owner.clone(),
            workspace.clone(),
        );
        let author = author.clone();
        Box::pin(async move {
            let read = async {
                let mut backend = dl::DockerLocalBackend::connect_unix(docker).await?;
                let owned = backend.list_owned(owner.node_id).await?.into_iter();
                let mut running =
                    owned.filter(|e| e.sandbox.owner == owner && e.state == SandboxState::Running);
                let (Some(sandbox), None) = (running.next(), running.next()) else {
                    anyhow::bail!("no single running sandbox for the attempt");
                };
                let container_id = backend
                    .container_id(&sandbox.sandbox)
                    .await?
                    .context("sandbox container absent")?;
                crate::sandbox_driver::staging::require_started(
                    &workspace,
                    &sandbox.sandbox,
                    &container_id,
                )?;
                let entries = backend
                    .workspace_tree(&sandbox.sandbox, dl::WORK_TARGET)
                    .await?;
                ensure!(
                    backend.container_id(&sandbox.sandbox).await?.as_deref()
                        == Some(container_id.as_str()),
                    "sandbox container changed during checkpoint"
                );
                anyhow::Ok(entries)
            };
            let failed = |error: anyhow::Error| {
                tracing::warn!(attempt_id = %owner.attempt_id, error = %format!("{error:#}"), "workspace snapshot failed");
                PushFailed
            };
            let entries = read.await.map_err(|error| {
                failed(error);
                aq_agent_channel::CheckpointError::Failed("snapshot_read_failed")
            })?;
            if aq_sandbox_archive::workspace::try_credential_shaped(&entries).map_err(|error| {
                failed(error);
                aq_agent_channel::CheckpointError::Failed("snapshot_scan_failed")
            })? {
                return Err(Refused);
            }
            // A running sandbox's archive returns a read-only child's mounted
            // files with /aq/work: they never enter the parent's snapshot, and
            // the trusted placeholder comes back so its gitlink stays.
            let entries =
                crate::sandbox_driver::projects::without_children(&workspace, None, entries)
                    .map_err(|error| {
                        if aq_sandbox_archive::workspace::refusal_code(&error).is_some() {
                            Refused
                        } else {
                            failed(error);
                            aq_agent_channel::CheckpointError::Failed(
                                "snapshot_project_filter_failed",
                            )
                        }
                    })?;
            // Read-only children never consume the independent managed source
            // allowance on return. The legacy worker copy setting is ignored.
            aq_sandbox_archive::projects::after_tree(source_profile, &entries).map_err(|_| {
                aq_agent_channel::CheckpointError::Failed("snapshot_bound_exceeded")
            })?;
            match source {
                SnapshotSource::Worktree(node) => {
                    let fill = move |tree: &Path| {
                        crate::sandbox_driver::sync_tree(tree, &entries).map(drop)
                    };
                    node.checkpoint(
                        workspace,
                        record.map(|r| (r.message, r.merge)),
                        author,
                        fill,
                        guard,
                    )
                    .await
                    .map_err(|error| {
                        match error.downcast_ref::<aq_node_git::MergeRefused>() {
                            Some(reason) => {
                                aq_agent_channel::CheckpointError::MergeRefused(reason.to_string())
                            }
                            None => match error.downcast_ref::<aq_node_git::RecordFailure>() {
                                Some(failure) => aq_agent_channel::CheckpointError::RecordFailed {
                                    cause: failure.cause,
                                    commit: failure.commit.clone(),
                                    head: failure.head.clone(),
                                    landed: failure.landed,
                                },
                                None => failed(error),
                            },
                        }
                    })
                }
                SnapshotSource::Managed(managed) => managed
                    .record(
                        entries,
                        record.filter(|r| r.merge.is_none()).ok_or(Refused)?.message,
                        author,
                        guard,
                    )
                    .await
                    .map_err(|error| {
                        if error.is::<managed::Refused>() {
                            Refused
                        } else {
                            failed(error)
                        }
                    }),
            }
        })
    })
}
/// `POST /v1/agent/workspace/fetch`: the node fetches `main` or `aq/<task>`
/// of the attempt's project (aq-node-git) and adds it to the attempt's
/// `/aq/git-source`.
#[cfg(feature = "project_environments")]
fn branch_fetch(node: Arc<aq_node_git::Node>, workspace: PathBuf) -> aq_agent_channel::Fetch {
    use aq_agent_channel::CheckpointError::{FetchRefused, PushFailed};
    Arc::new(move |guard, reference| {
        let (node, workspace) = (node.clone(), workspace.clone());
        Box::pin(async move {
            let primary = workspace.clone();
            let publish = move |alias: &str, commit: &str| {
                aq_sandbox_archive::git_source::refresh(&primary, alias, commit)
            };
            let fetched = node.fetch(workspace, reference, publish, guard).await;
            fetched.map_err(
                |error| match error.downcast_ref::<aq_node_git::FetchRefused>() {
                    Some(reason) => FetchRefused(reason.to_string()),
                    None => {
                        tracing::warn!(error = %format!("{error:#}"), "branch fetch failed");
                        PushFailed
                    }
                },
            )
        })
    })
}
#[cfg(feature = "project_environments")]
mod managed;
#[cfg(feature = "project_environments")]
use managed::SnapshotSource;
pub(super) struct Adapter {
    command: LocalCommand,
    executable: ArtifactRef,
    renderer: ArtifactRef,
    manifest_digest: Digest,
}
impl HarnessAdapter for Adapter {
    fn prepare(&self, m: &aq_session_protocol::LaunchManifest, _: &Path) -> Result<AdapterLaunch> {
        ensure!(
            crate::native::journal::canonical_digest(m)? == self.manifest_digest,
            "Claude driver manifest changed"
        );
        Ok(AdapterLaunch {
            resource_qualification: None,
            manifest_digest: self.manifest_digest.clone(),
            adapter: m.harness.adapter.clone(),
            cli_version: m.harness.cli_version.as_str().into(),
            environment: m.harness.environment.clone(),
            capabilities: m.harness.required_capabilities.clone(),
            command: self.command.clone(),
        })
    }
    fn readiness(&self, _: &HostObservation) -> Result<HarnessReadiness> {
        Ok(HarnessReadiness::Unknown)
    }
}
impl ObservedHarnessAdapter for Adapter {
    fn observed_qualification(
        &self,
        _: &aq_session_protocol::LaunchManifest,
    ) -> Result<ObservedAdapterQualification> {
        Ok(ObservedAdapterQualification {
            executable: self.executable.clone(),
            renderer: self.renderer.clone(),
        })
    }
}
use aq_sandbox_archive::{TokenGuard, private_write};
/// What one harness puts into the driver: its private login material and the
/// in-sandbox command.
#[derive(Default)]
struct HarnessLaunch {
    token: zeroize::Zeroizing<Vec<u8>>,
    executable: String,
    arguments: Vec<String>,
    environment: std::collections::BTreeMap<String, String>,
    settings_json: String,
    harness: crate::sandbox_driver::DriverHarness,
    codex_runtime_bundle: Option<PathBuf>,
    /// The public half of a leased Codex login, kept for its write-back.
    login_lease: Option<aq_agent_channel::login::LoginLease>,
    ollama: Option<aq_opencode_mapper::ollama::Target>,
}
/// Exactly one material of `provider` that this manifest asks for.
fn provider_material<'a>(
    scope: &'a LaunchExecutionScope,
    m: &aq_session_protocol::LaunchManifest,
    provider: &str,
) -> Vec<&'a crate::native::materials::InstalledMaterial> {
    scope
        .inputs
        .materials()
        .iter()
        .filter(|material| {
            let lease = &material.metadata().delivery.lease;
            lease.provider.as_str() == provider
                && m.credentials.iter().any(|r| {
                    r.credential_profile == lease.credential_profile
                        && r.purpose.as_str() == lease.purpose.as_str()
                })
        })
        .collect()
}
fn claude_launch(
    scope: &LaunchExecutionScope,
    m: &aq_session_protocol::LaunchManifest,
    profile: &ClaudeDockerHostProfile,
) -> Result<HarnessLaunch> {
    use crate::native::runner::sandbox::confinement::ConfinementMode;
    // Exactly one Anthropic subscription material for this manifest.
    let logins = provider_material(scope, m, "anthropic");
    ensure!(
        logins.len() == 1,
        "Claude docker-local requires one exact Anthropic login material"
    );
    let token = logins[0].read_private()?;
    let token = crate::sandbox_driver::parse_token(&token)?;
    let mode = ConfinementMode::declared(m)?;
    ensure!(
        mode == ConfinementMode::Container,
        "Claude docker-local runs in container confinement only (C2: no user-namespace mapping)"
    );
    let home = PathBuf::from("/aq/home");
    let recipe = crate::native::adapter::claude::map(
        &m.harness,
        &m.model,
        crate::native::adapter::claude::ClaudePaths {
            executable: &profile.config.claude_executable,
            workspace: Path::new(crate::backend::docker_local::config::WORK_TARGET),
            private_home: &home,
        },
        mode,
    )?;
    // Owner decision 2026-11-18: the interactive TUI on the sandbox's terminal.
    let mut arguments = recipe.arguments;
    let settings_json =
        aq_handoff_note::harness::claude_interactive(&mut arguments, &recipe.settings_json)?;
    Ok(HarnessLaunch {
        token,
        executable: recipe
            .executable
            .to_str()
            .context("Claude executable UTF-8")?
            .into(),
        arguments,
        environment: recipe.environment,
        settings_json,
        harness: crate::sandbox_driver::DriverHarness::Claude,
        ..Default::default()
    })
}
/// Codex in the same template: the ChatGPT login (`auth.json`) is this attempt's
/// private material, delivered like the Claude token; the runner installs it
/// read-only in the attempt's own `CODEX_HOME` and nothing is written back.
fn codex_launch(
    scope: &LaunchExecutionScope,
    m: &aq_session_protocol::LaunchManifest,
    profile: &ClaudeDockerHostProfile,
) -> Result<HarnessLaunch> {
    use crate::native::runner::sandbox::confinement::ConfinementMode;
    let codex = profile
        .codex
        .as_ref()
        .context("Codex docker-local settings absent")?;
    let logins = provider_material(scope, m, "openai");
    ensure!(
        logins.len() == 1,
        "Codex docker-local requires one exact OpenAI ChatGPT login material"
    );
    let auth = logins[0].read_private()?;
    aq_session_host::PrivateLaunchInput::validate_chatgpt_auth_json(&auth)?;
    let login_lease = login_lease(logins[0], &auth)?;
    let mode = ConfinementMode::declared(m)?;
    ensure!(
        mode == ConfinementMode::Container,
        "Codex docker-local runs in container confinement only"
    );
    let channel = profile.config.agent_channel.is_required().then_some(
        aq_codex_mapper::docker_local::AgentChannel {
            socket: aq_agent_channel::AQ_CHANNEL,
            bin_dir: aq_agent_channel::AQ_BIN,
        },
    );
    let recipe = aq_codex_mapper::docker_local::map_docker_local(
        aq_codex_mapper::Settings {
            harness: &m.harness,
            model: &m.model,
            terminal_input_enabled: m.terminal.input_enabled,
        },
        aq_codex_mapper::Paths {
            executable: &codex.executable,
            workspace: Path::new(crate::backend::docker_local::config::WORK_TARGET),
            private_home: Path::new(CODEX_HOME),
        },
        channel,
    )?;
    Ok(HarnessLaunch {
        token: auth,
        executable: recipe
            .executable
            .to_str()
            .context("Codex executable UTF-8")?
            .into(),
        arguments: recipe.arguments,
        environment: recipe.environment,
        settings_json: String::new(),
        harness: crate::sandbox_driver::DriverHarness::Codex,
        codex_runtime_bundle: codex.runtime_bundle.clone(),
        login_lease,
        ollama: None,
    })
}
/// C5b: the public half of a leased login that the harness refreshes in place;
/// without the stored version there is no base for a write-back.
fn login_lease(
    material: &crate::native::materials::InstalledMaterial,
    auth: &[u8],
) -> Result<Option<aq_agent_channel::login::LoginLease>> {
    let record = material.metadata();
    let lease = &record.delivery.lease;
    let of = |version| {
        let (worker, binding) = (&record.worker, &lease.binding);
        let (worker, binding) = (
            serde_json::to_value(worker)?,
            serde_json::to_value(binding)?,
        );
        aq_agent_channel::login::LoginLease::of(auth, worker, binding, lease.lease_id, version)
    };
    record.login_version.map(of).transpose()
}
/// Headless OpenCode in the same template, on the route the offer's provider
/// names and the node enabled. Subscription: the ChatGPT login (`auth.json`) is this
/// attempt's private material, which `OPENCODE_RUNNER` installs 0600 at
/// `data/opencode/auth.json` of the private home; OpenCode refreshes it in place
/// (I3), so it is leased for the C5b write-back like Codex's. Ollama: no login.
fn opencode_launch(
    scope: &LaunchExecutionScope,
    m: &aq_session_protocol::LaunchManifest,
    profile: &ClaudeDockerHostProfile,
) -> Result<HarnessLaunch> {
    use crate::native::runner::sandbox::confinement::ConfinementMode;
    let opencode = (profile.opencode.as_ref()).context("OpenCode docker-local settings absent")?;
    let materials = provider_material(scope, m, "openai");
    let logins =
        (materials.iter().map(|login| login.read_private())).collect::<Result<Vec<_>>>()?;
    let container = ConfinementMode::declared(m)? == ConfinementMode::Container;
    let (recipe, token, ollama) = opencode.launch(logins, &m.harness, &m.model, container)?;
    let login_lease = match ollama {
        Some(_) => None,
        None => Some(
            login_lease(materials[0], &token)?
                .context("OpenCode docker-local requires a versioned OpenAI ChatGPT login lease")?,
        ),
    };
    Ok(HarnessLaunch {
        token,
        executable: recipe.executable.to_str().context("OpenCode UTF-8")?.into(),
        arguments: recipe.arguments,
        environment: recipe.environment,
        settings_json: String::from_utf8(recipe.config_json)?,
        harness: crate::sandbox_driver::DriverHarness::OpenCode,
        codex_runtime_bundle: None,
        login_lease,
        ollama,
    })
}
/// Registers the launched attempt's transcript with the node's observation store;
/// `account` is the account reference of the launch's login lease of a provider.
/// Nothing here can fail the launch: an attempt without a source runs unobserved.
pub fn observe(
    observations: Option<&aq_observation_store::node::Observations>,
    offer: &aq_session_protocol::ProfiledOffer,
    account: impl Fn(&str) -> Option<String>,
    transcript: PathBuf,
) -> Option<aq_observation_store::node::SourceHandle> {
    use aq_observation_store::node::SourceSpec;
    let (m, attempt_id) = (&offer.manifest, offer.binding.attempt_id);
    let harness = m.harness.harness.as_str();
    let provider = match harness {
        "claude" => "anthropic",
        "codex" | "opencode" => "openai",
        "antigravity" => "google",
        other => {
            tracing::warn!(%attempt_id, "transcript not observed: no provider for harness {other:?}");
            return None;
        }
    };
    let registered = (|| {
        let account = account(provider).context("login lease absent")?;
        let binding = aq_admission::transport::lifecycle_binding(offer)?;
        let store = observations.context("node observation store absent")?;
        let spec =
            SourceSpec::of_launch(binding, &m.modules, harness, transcript, provider, &account)?;
        spec.map(|s| store.register(s)).transpose()
    })();
    match &registered {
        Ok(None) => tracing::info!(%attempt_id, harness, "no observation source in launch modules"),
        Err(error) => tracing::warn!(%attempt_id, "transcript not observed: {error:#}"),
        Ok(Some(h)) => tracing::info!(%attempt_id, source = %h.source_id(), "registered source"),
    }
    registered.ok().flatten()
}
mod prepare;
pub(super) use prepare::bootstrap;
