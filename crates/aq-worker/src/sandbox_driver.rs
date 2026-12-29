//! MS1: node-side driver for one Claude Code, Codex or OpenCode attempt in a
//! docker-local sandbox (headless OpenCode: `OPENCODE_RUNNER`).
//!
//! The native pipeline owns the attempt: grant, renewal, Started/Stopped, the
//! result channel, source capture and the report. Its session host starts this
//! driver as the pane program. The driver owns exactly one sandbox:
//!
//! 1. create it through the C2 fixed launch policy (`DockerLocalBackend`);
//! 2. upload the hydrated aq-git worktree (without `.git`) to `/aq/work` and the
//!    non-secret launch inputs (prompt, C6a settings and argv) to `/aq/in`;
//! 3. deliver the leased Claude token as private material; the fixed runner
//!    reads it into `CLAUDE_CODE_OAUTH_TOKEN` for the `claude` process only and
//!    deletes the file before Claude starts;
//! 4. attach the sandbox's terminal to this pane (the harness's interactive TUI:
//!    the owner watches it and types into it) and wait for the turn to end: the
//!    harness's stop hook leaves its final message in `/aq/out/stop.json`;
//! 5. stop the sandbox, then copy `/aq/work` back into the worktree;
//! 6. submit the AQ result claim through the attempt's local result channel; the node then
//!    destroys the stopped sandbox. A copy-back that fails part way claims nothing.
//!
//! The token never appears in argv, the container create body, labels or logs,
//! and the pane output is redacted before it is written (`pane::Relay`). The driver itself never talks to aq-server: with
//! `agent_channel` the node's per-attempt channel (spec 0006 §5, crate
//! `aq-agent-channel`) holds the AQ credential, and the driver only mounts its
//! socket directory at `/aq/channel` and sets `AQ_CHANNEL`. No channel socket,
//! no launch (`agent_channel_unavailable`).
use crate::backend::docker_local::tar::{TreeEntry, tree_archive};
use crate::backend::docker_local::{
    DockerLocalBackend, DockerLocalConfig, DockerTransport, MISSING_TEMPLATE,
};
use crate::backend::{
    BackendError, CreateRequest, Ownership, PlacementBackend, PrivateMaterial, ResourceLimits,
    RunnerExit, SandboxIdentity, SandboxState, TemplateDigest,
};
use anyhow::{Context, Result, bail, ensure};
use aq_antigravity_mapper::{docker_local as antigravity, login as agy_login};
pub use aq_handoff_note::harness::{CHANNEL_NOTE, CLAUDE_RUNNER as RUNNER, RUNNER_NOTE};
use aq_handoff_note::harness::{STOP_MARKER, checked_stop_stream};
pub use aq_handoff_note::{
    CopyBackIncomplete, HANDOFF_MARKER, HandoffMarker, PRESERVED_MARKER, conclusion, conclusion_of,
    fold_claim, handoff_note, holds_secret, holds_token, parse_token, proven_success,
    read_handoff_marker,
};
use aq_handoff_note::{final_message, now_ms, preserved_claim, read_private, say, write_exit};
pub use aq_sandbox_archive::pane::{self, Pane};
use aq_sandbox_archive::task_postgres as postgres;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use zeroize::Zeroizing;

pub use aq_codex_mapper::docker_local::CODEX_RUNNER;

pub use aq_handoff_note::harness::{DriverHarness, OPENCODE_RUNNER};
/// The fixed in-sandbox runner of a harness.
fn runner(harness: DriverHarness) -> &'static str {
    match harness {
        DriverHarness::Claude => RUNNER,
        DriverHarness::Codex => CODEX_RUNNER,
        DriverHarness::OpenCode => OPENCODE_RUNNER,
        DriverHarness::Antigravity => antigravity::RUNNER,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play: Option<serde_json::Value>,
    pub docker_local: DockerLocalConfig,
    pub template: TemplateDigest,
    pub owner: Ownership,
    /// Unix milliseconds; the sandbox carries this deadline.
    pub hard_deadline_ms: u64,
    pub resources: ResourceLimits,
    /// The hydrated aq-git worktree on the node.
    pub workspace: PathBuf,
    /// Runner-private 0600 file holding the leased token; deleted after read.
    pub token_file: PathBuf,
    /// In-container Claude executable and the C6a recipe for it.
    pub executable: String,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub settings_json: String,
    /// Local result channel (`AQ_AGENT_RESULT_DIR`); absent means no claim.
    pub result_dir: Option<PathBuf>,
    /// Legacy configuration compatibility; streamed workspace transfers ignore this value.
    pub max_workspace_bytes: u64,
    /// Mount the node's channel for this attempt; launch fails without it.
    #[serde(default)]
    pub agent_channel: bool,
    /// This task's admitted PostgreSQL service, frozen by the launch owner.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub postgres: bool,
    /// Per-attempt offline Git source, built only from the frozen head and base.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only_git: bool,
    /// Worker-private outbox. The sandbox can write only its own provider file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_outbox: Option<PathBuf>,
    /// The node's limits on the transcript mount; past them the attempt is stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_bound: Option<aq_handoff_note::TranscriptBound>,
    /// The harness in the sandbox; absent (Claude) in a Claude configuration.
    #[serde(default, skip_serializing_if = "DriverHarness::is_claude")]
    pub harness: DriverHarness,
    /// The node's pinned Codex helper bundle, uploaded beside the launch inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_runtime_bundle: Option<PathBuf>,
    /// This task's warm build cache, when the node keeps one for the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_cache: Option<aq_sandbox_archive::build_cache::SlotCache>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_worker: Option<crate::backend::docker_local::CheckpointWorker>,
    /// Spec 0022 §3: the attempt's harness bundle, bound read-only and checked in the sandbox.
    #[cfg(feature = "provider_records")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_bundle: Option<aq_node_service::harness_bundles::BundleMount>,
    /// OpenCode local route: the endpoint its relay (OpenCode mount only) reaches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollama: Option<aq_opencode_mapper::ollama::Target>,
}

impl DriverConfig {
    fn parking_gate(&self) -> Result<Option<crate::hibernation::InputGate>> {
        let directory = crate::hibernation::suspend::checkpoint_directory(
            &self.workspace,
            self.owner.attempt_id,
        );
        self.agent_channel
            .then_some(directory)
            .filter(|dir| dir.is_dir())
            .map(crate::hibernation::InputGate::new)
            .transpose()
    }

    async fn wait_for_parking(&self) -> Result<()> {
        if let Some(gate) = self.parking_gate()?
            && gate.fence()?.is_some()
        {
            // The native parking owner stops the driver before capturing
            // source. Keep the result outbox and node worktree intact.
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    pub fn apply_git_author(
        &mut self,
        author: &aq_worker_protocol::git_author::GitAuthor,
    ) -> Result<()> {
        author.validate()?;
        if matches!(self.harness, DriverHarness::Codex) {
            aq_codex_mapper::apply_tool_environment(
                &mut self.arguments,
                &mut self.environment,
                author.tool_environment(),
            )?;
        } else {
            self.environment
                .extend(author.tool_environment().map(|(k, v)| (k.into(), v.into())));
        }
        Ok(())
    }
}

pub(crate) mod completion;
pub use completion::{
    CompletionEvidence, WaitExceeded as CompletionWaitExceeded, completion_evidence,
};
mod drive;
mod outcome;
#[cfg(feature = "project_environments")]
pub mod qualify;
pub use aq_sandbox_archive::workspace::{collect_tree, sync_tree, token_leak};
pub(crate) use aq_sandbox_archive::{projects, staging};

pub fn input_entries(config: &DriverConfig, prompt: &[u8]) -> Result<Vec<TreeEntry>> {
    use aq_sandbox_archive::inputs::{LaunchInputs, entries};
    if config.harness == DriverHarness::Antigravity {
        antigravity::validate_environment(config.environment.keys().map(String::as_str))?;
    }
    let mut inputs = entries(
        &LaunchInputs {
            arguments: &config.arguments,
            environment: &config.environment,
            forbidden_environment: match config.harness {
                DriverHarness::OpenCode => crate::native::adapter::opencode::FORBIDDEN_ENVIRONMENT,
                _ => crate::native::adapter::claude::FORBIDDEN_ENVIRONMENT,
            },
            codex_runtime_bundle: config.codex_runtime_bundle.as_deref(),
            build_cache: config.build_cache.as_ref(),
            harness: config.harness,
            workspace: &config.workspace,
            settings_json: &config.settings_json,
            executable: &config.executable,
            agent_channel: config.agent_channel,
            postgres: config.postgres,
            read_only_git: config.read_only_git,
        },
        prompt,
    )?;
    // An installed successor's bootstrap instructions, outside `/aq/work`.
    inputs.extend(crate::hibernation::successor::bootstrap_input_entries(
        &config.workspace,
        config.owner.attempt_id,
    )?);
    Ok(inputs)
}

/// Entrypoint for `aq-worker sandbox-harness`. Exit code 0 only when the harness
/// finished its turn, the workspace was copied back and the claim was submitted.
pub async fn run(config_path: &Path) -> Result<i32> {
    let terminal = |socket: PathBuf, path: String| async move {
        Ok((pane::attach_unix(&socket, &path).await?, Pane::stdio()))
    };
    run_with(
        config_path,
        None,
        DockerLocalBackend::connect_unix,
        terminal,
    )
    .await
}

/// `run` with the backend connection and the terminal (the sandbox's attached
/// terminal stream and the pane to relay it to) given, for the scripted Docker
/// double in tests; when `session` is set, that session directory instead of
/// `AQ_SESSION_DIRECTORY`.
pub async fn run_with<T, C, F, A, AF, S>(
    config_path: &Path,
    session: Option<&Path>,
    connect: C,
    terminal: A,
) -> Result<i32>
where
    T: DockerTransport,
    C: FnOnce(DockerLocalConfig) -> F,
    F: std::future::Future<Output = std::result::Result<DockerLocalBackend<T>, BackendError>>,
    A: FnOnce(PathBuf, String) -> AF,
    AF: std::future::Future<Output = Result<(S, Pane)>>,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    let (mut config, mut login) = read_launch(config_path)?;
    let mut prompt = read_prompt(session)?;
    let mut play = crate::play::Broker::launch(config_path, &config).await?;
    if play.is_some() {
        prompt.extend_from_slice(crate::play::NOTE);
        if config
            .play
            .as_ref()
            .is_some_and(|policy| policy.get("image_requirement").is_some())
        {
            prompt.extend_from_slice(b"The worker performs the authoritative rerun and presents the final image after your turn. Leave result.present to the worker. Finish with your result in the final message.\n");
        }
    }
    let (attempt, template) = (config.owner.attempt_id, config.template.as_str());
    println!("aq-sandbox-harness: attempt {attempt} template {template}");
    let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut signals = drive::Signals { term, hup };
    let (mut docker, request, cache, workspace_budget) =
        config.sandbox_request().inspect_err(|error| {
            write_exit(config_path, false);
            // The run fails with this error either way (exit 2); a refused claim is logged.
            let _ = submit_claim(&config, format!("Changes: none; Runner failure: {error:#}"));
        })?;
    if config.read_only_git && !docker.readonly_sources.has_history() {
        config.read_only_git = false;
        prompt.extend_from_slice(b"\nOffline Git history could not be mounted. Continue in /aq/work. Report the missing history if it prevents verification or integration.\n");
    }
    let _forwarding = (config.harness == DriverHarness::Antigravity)
        .then(|| {
            docker.antigravity_login_egress = agy_login::is_login(&login.token);
            antigravity::Forwarding::start(
                docker.transcript.as_ref(),
                &docker.material_path,
                docker.material_uid,
                &mut login.token,
                &mut login.redact,
            )
        })
        .transpose()?;
    let relay = |e| aq_opencode_mapper::ollama::NodeRelay::start(docker.transcript.as_ref(), e);
    let _ollama = config.ollama.clone().map(relay).transpose()?;
    let mut backend = connect(docker).await.context("connect sandbox daemon")?;
    let sandbox = match backend.create(&request).await {
        Ok(s) => s,
        Err(MISSING_TEMPLATE) => {
            backend
                .pull_template(&config.template)
                .await
                .context("pull sandbox template")?;
            backend.create(&request).await.context("create sandbox")?
        }
        Err(e) => return Err(e).context("create sandbox"),
    };
    println!("aq-sandbox-harness: sandbox {} created", sandbox.backend_id);
    ensure!(
        backend.inspect(&sandbox).await?.state == SandboxState::Created,
        "sandbox was already started"
    );
    let container_id = backend
        .container_id(&sandbox)
        .await?
        .context("sandbox container absent")?;
    let handoff = config_path.with_file_name(HANDOFF_MARKER);
    let mut drive = drive::Drive {
        backend: &mut backend,
        config: &config,
        sandbox: &sandbox,
        container_id: &container_id,
        login: &login,
        handoff: &handoff,
        runner_may_have_started: false,
        cache: cache.as_ref(),
        workspace_budget,
        ended_stream: None,
    };
    let driven = drive
        .run(&prompt, terminal, &mut signals, play.as_mut())
        .await;
    config.wait_for_parking().await?;
    let drove = match driven {
        Ok(v) => v,
        Err(error) => return drive.preserve(error, config_path).await,
    };
    let note = drove.handoff_note(&login.redact);
    if drove.leak.is_none() {
        save_conversation(&mut backend, &config, &sandbox, &login.token).await;
    }
    drop(login);
    drove.write_transcript(config_path, &config);
    let stopped = backend.stop_or_kill(&sandbox).await;
    // A claim lets the node destroy the stopped sandbox; without one it is kept for salvage.
    let journal = completion::WaitJournal::new(&config);
    journal.record(completion::Wait::OutcomeClaim, "started")?;
    config.wait_for_parking().await?;
    if let Some(broker) = play {
        let validation = if stopped.is_confirmed()
            && drove.leak.is_none()
            && drove.rc == Some(0)
            && note.is_none()
        {
            broker
                .validate(config_path.parent().context("driver root")?)
                .await
        } else {
            Err(anyhow::anyhow!("game validation preconditions failed"))
        };
        if let Err(error) = validation {
            tracing::warn!(%attempt, %error, "game validation withheld success");
            write_exit(config_path, false);
            let code = submit_claim(
                &config,
                "Game validation failed or interrupted; no success proof".into(),
            )
            .exit_code(1);
            journal.record(completion::Wait::OutcomeClaim, "failed")?;
            return Ok(code);
        }
    }
    let code = drove.claim(config_path, &config, note);
    journal.record(
        completion::Wait::OutcomeClaim,
        if code == CLAIM_REFUSED_EXIT {
            "failed"
        } else {
            "completed"
        },
    )?;
    println!(
        "aq-sandbox-harness: sandbox {} stopped={}; changed: {}",
        sandbox.backend_id,
        stopped.is_confirmed(),
        if drove.changed.is_empty() {
            "none".into()
        } else {
            drove.changed.join(", ")
        }
    );
    Ok(code)
}

/// 0006 §5.4: the node's channel socket must exist before the sandbox does.
pub fn channel_ready(config: &DriverConfig) -> Result<()> {
    let root = config.docker_local.channel_root.as_deref();
    aq_agent_channel::socket_ready(root, config.owner.attempt_id)?;
    println!(
        "aq-sandbox-harness: agent channel at {}",
        aq_agent_channel::AQ_CHANNEL
    );
    Ok(())
}

/// What became of the driver's result claim.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaimOutcome {
    /// The launch has no result channel: no claim is owed.
    NoResultChannel,
    /// The node recorded the claim; the result client's exit code.
    Submitted { exit_code: u8 },
    /// The claim was not recorded (the result client refused or failed); the reason.
    Refused(String),
}
/// The driver's exit code when its result claim was refused: no claim is recorded, so the node
/// keeps the stopped sandbox for salvage, as with exit code 5.
pub(crate) const CLAIM_REFUSED_EXIT: i32 = 6;
impl ClaimOutcome {
    /// The driver's exit code: `code`, or [`CLAIM_REFUSED_EXIT`] when the claim was refused.
    pub(crate) fn exit_code(&self, code: i32) -> i32 {
        match self {
            Self::Refused(_) => CLAIM_REFUSED_EXIT,
            _ => code,
        }
    }
}

fn submit_claim(config: &DriverConfig, text: String) -> ClaimOutcome {
    let outcome = submit_claim_to(config.result_dir.as_deref(), text);
    match &outcome {
        ClaimOutcome::NoResultChannel => {
            tracing::error!(attempt_id = %config.owner.attempt_id, "result claim not submitted: no local result channel");
        }
        ClaimOutcome::Refused(why) => {
            tracing::error!(attempt_id = %config.owner.attempt_id, "result claim not accepted: {why}");
        }
        ClaimOutcome::Submitted { .. } => {}
    }
    outcome
}
fn submit_claim_to(dir: Option<&Path>, text: String) -> ClaimOutcome {
    let mut said = false;
    submit_claim_with(dir, text, || {
        if !std::mem::replace(&mut said, true) {
            say!("aq-sandbox-harness: no worker owns the result intake; waiting for it to return");
        }
        std::thread::sleep(Duration::from_millis(250));
    })
}
/// `pause` runs between two tries while no worker process owns the result intake (the seconds
/// of a worker restart, or a server outage at its start): the claim waits for the owner
/// instead of being refused, until the attempt's original execution deadline.
pub(crate) fn submit_claim_with(
    dir: Option<&Path>,
    text: String,
    pause: impl FnMut(),
) -> ClaimOutcome {
    submit_claim_using(dir, text, |client, input| {
        client.submit_when_owned(input, pause)
    })
}
/// A completion bound has already expired. Do not wait for a dead worker's
/// intake until the original execution deadline; the private platform-failure
/// and preservation records let recovery act even when this claim is refused.
pub(crate) fn submit_claim_now(dir: Option<&Path>, text: String) -> ClaimOutcome {
    submit_claim_using(dir, text, |client, input| client.submit(input))
}
fn submit_claim_using(
    dir: Option<&Path>,
    text: String,
    submit: impl FnOnce(
        &aq_agent_client::completion::ResultClient,
        aq_agent_result_local::SubmissionInput,
    ) -> Result<aq_agent_client::client::Outcome>,
) -> ClaimOutcome {
    let Some(dir) = dir else {
        say!("aq-sandbox-harness: result claim NOT submitted: no local result channel");
        return ClaimOutcome::NoResultChannel;
    };
    let text = fold_claim(text);
    let result = (|| -> Result<(u8, serde_json::Value)> {
        let input = aq_agent_result_local::SubmissionInput {
            schema_version: 1,
            conclusion: aq_agent_result_local::Conclusion::new(text)?,
        };
        let client = aq_agent_client::completion::ResultClient::open(dir)?;
        let outcome = submit(&client, input)?;
        Ok((outcome.exit_code, outcome.value))
    })();
    match claim_disposition(result) {
        Ok(exit_code) => {
            say!("aq-sandbox-harness: result claim submitted (exit {exit_code})");
            ClaimOutcome::Submitted { exit_code }
        }
        Err(why) => {
            say!("aq-sandbox-harness: result claim NOT accepted: {why}");
            ClaimOutcome::Refused(why)
        }
    }
}
/// Exit 0 (recorded) and 10 (published, pending the worker's acknowledgment) leave a
/// claim the worker takes; any other exit or error left none it can take.
fn claim_disposition(result: Result<(u8, serde_json::Value)>) -> Result<u8, String> {
    match result {
        Ok((code @ (0 | 10), _)) => Ok(code),
        Ok((code, value)) => Err(format!("client exit {code}: {value}")),
        Err(error) => Err(format!("{error:#}")),
    }
}

/// Return code, copied-back changes, final result, where a secret leaked, and
/// the reason when the service asked for a handoff.
struct Drove {
    rc: Option<i32>,
    changed: Vec<String>,
    /// The final `result` event, or a redacted, bounded CLI failure diagnostic.
    stream: Vec<u8>,
    leak: Option<&'static str>,
    handoff: Option<aq_handoff_note::Stop>,
}

async fn save_conversation<T: DockerTransport>(
    backend: &mut DockerLocalBackend<T>,
    config: &DriverConfig,
    sandbox: &SandboxIdentity,
    token: &[u8],
) {
    let Some(directory) = &config.conversation_outbox else {
        return;
    };
    // Codex runs `--ephemeral`: it keeps no session to save.
    if !config.harness.is_claude() {
        return;
    }
    let attempt = config.owner.attempt_id;
    let captured = tokio::time::timeout(
        Duration::from_secs(2),
        crate::conversation::read_snapshot(
            backend,
            sandbox,
            crate::conversation::Provider::Claude,
            config.harness.transcript_dir(),
            Some(attempt),
            Some(token),
        ),
    )
    .await;
    match captured {
        Ok(Ok(Some(snapshot))) => {
            let saved = serde_json::to_vec(&snapshot)
                .map_err(anyhow::Error::from)
                .and_then(|body| {
                    aq_node_service::enrollment_file::write_private(
                        &directory.join(format!("{attempt}.json")),
                        &body,
                    )
                });
            if saved.is_err() {
                tracing::warn!(attempt_id = %attempt, "could not queue provider conversation");
            }
        }
        Ok(Ok(None)) => {}
        _ => tracing::warn!(attempt_id = %attempt, "could not read provider conversation"),
    }
}

fn read_prompt(session: Option<&Path>) -> Result<Vec<u8>> {
    let session = match session {
        Some(session) => session.as_os_str().to_owned(),
        None => std::env::var_os("AQ_SESSION_DIRECTORY").context("session directory")?,
    };
    Ok(std::fs::read(Path::new(&session).join("context-0.bin"))?)
}
struct Login {
    token: Zeroizing<Vec<u8>>,
    redact: Vec<Zeroizing<Vec<u8>>>,
}
fn read_launch(config_path: &Path) -> Result<(DriverConfig, Login)> {
    // MS1 review S3a: the leased token leaves the disk before anything else
    // can fail: read and unlink it first, then parse the rest.
    let parsed = read_private(config_path, 1024 * 1024)
        .and_then(|bytes| Ok(serde_json::from_slice::<DriverConfig>(&bytes)?));
    let token_file = match &parsed {
        Ok(config) => config.token_file.clone(),
        Err(_) => config_path.with_file_name("token"),
    };
    let raw = read_private(&token_file, 64 * 1024);
    let _ = std::fs::remove_file(&token_file);
    let mut config = parsed?;
    let named = config.conversation_outbox.is_some() || config.docker_local.transcript.is_some();
    if named && config.harness.is_claude() {
        config.arguments.extend([
            "--session-id".to_owned(),
            config.owner.attempt_id.to_string(),
        ]);
    }
    // The private material and the secrets that must never leave the sandbox.
    let raw = raw?;
    let token = match config.harness {
        DriverHarness::Claude => parse_token(&raw)?,
        DriverHarness::Antigravity => antigravity::read_credential(raw)?,
        harness => {
            if harness == DriverHarness::OpenCode {
                aq_opencode_mapper::docker_local::validate_material(&raw, config.ollama.is_some())?;
            } else {
                aq_session_host::PrivateLaunchInput::validate_chatgpt_auth_json(&raw)?;
            }
            raw
        }
    };
    let redact = config.harness.login_secrets(&token)?;
    Ok((config, Login { token, redact }))
}

impl DriverConfig {
    fn sandbox_request(
        &self,
    ) -> Result<(
        DockerLocalConfig,
        CreateRequest,
        Option<aq_sandbox_archive::build_cache::Opened>,
        u64,
    )> {
        let (mut docker, workspace_budget) = self.sandbox_base()?;
        docker.runner_tty = true;
        // Innermost, so the harness is a direct child of the guarded shell.
        let guarded = aq_sandbox_archive::oom::protect(runner(self.harness));
        let harness = aq_sandbox_archive::cli_error::capture(&guarded, self.harness);
        let mut harness = aq_opencode_mapper::ollama::with_bridge(&harness, self.ollama.is_some());
        if let Some(worker) = &self.checkpoint_worker {
            harness = worker.guard(&harness)?;
            docker.checkpoint_worker = Some(worker.clone());
        }
        // Checked first: no runner step, so no credential read, precedes it.
        #[cfg(feature = "provider_records")]
        if let Some(bundle) = &self.harness_bundle {
            harness = bundle.guard(&harness)?;
            docker.harness_bundle = Some(bundle.clone());
        }
        let (mut request, cache) = self.create_request(&mut docker, harness);
        if self.agent_channel {
            channel_ready(self)?;
            request = request.with_agent_channel();
        }
        Ok((docker, request, cache, workspace_budget))
    }
    /// The staged workspace and the network rule every sandbox of this
    /// configuration has, an attempt's or a qualification's (`qualify`).
    fn sandbox_base(&self) -> Result<(DockerLocalConfig, u64)> {
        let mut docker = self.docker_local.clone();
        let workspace_budget = docker.readonly_sources.stage(
            &self.workspace,
            self.max_workspace_bytes,
            docker.workspace_bind_paths.as_ref(),
            self.read_only_git.then_some(self.owner.attempt_id),
        )?;
        if self.harness == DriverHarness::Antigravity {
            docker.loopback_only = true;
        }
        Ok((docker, workspace_budget))
    }
    /// The create request for `runner` behind the PostgreSQL gate: template,
    /// resources, PostgreSQL and build cache, as every sandbox of this
    /// configuration has them.
    fn create_request(
        &self,
        docker: &mut DockerLocalConfig,
        runner: String,
    ) -> (
        CreateRequest,
        Option<aq_sandbox_archive::build_cache::Opened>,
    ) {
        docker.runner_command = Some(postgres::command(runner, self.postgres));
        let mut request = CreateRequest::new(
            self.owner.clone(),
            self.template.clone(),
            self.hard_deadline_ms,
            vec![],
        )
        .with_resources(self.resources)
        .with_mount_aliases(crate::backend::docker_local::policy::attempt_mount_aliases());
        request.postgres = self.postgres;
        let cache = (self.build_cache.as_ref()).and_then(|c| c.open(&self.workspace));
        docker.cache_binds = cache.iter().flat_map(|c| c.binds()).collect();
        (request, cache)
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;
    /// A claim the result client refuses is a typed outcome and changes the driver's exit
    /// code; it is not only logged.
    #[test]
    fn a_refused_claim_is_a_typed_outcome() {
        let none = submit_claim_to(None, "Changes: none".into());
        assert_eq!(none, ClaimOutcome::NoResultChannel);
        assert_eq!(none.exit_code(0), 0);
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-result-channel");
        let refused = submit_claim_to(Some(&missing), "Changes: none".into());
        assert!(
            matches!(&refused, ClaimOutcome::Refused(why) if !why.is_empty()),
            "{refused:?}"
        );
        assert_eq!(refused.exit_code(0), CLAIM_REFUSED_EXIT);
        assert_eq!(refused.exit_code(3), CLAIM_REFUSED_EXIT);
        assert_eq!(ClaimOutcome::Submitted { exit_code: 0 }.exit_code(4), 4);
    }
}

#[cfg(test)]
mod claim_disposition_tests {
    #[test]
    fn only_a_recorded_or_pending_claim_counts_as_submitted() {
        use super::claim_disposition;
        assert_eq!(claim_disposition(Ok((0, serde_json::Value::Null))), Ok(0));
        assert_eq!(claim_disposition(Ok((10, serde_json::Value::Null))), Ok(10));
        let unavailable =
            serde_json::json!({"phase":{"kind":"needs_reconciliation","code":"owner_unavailable"}});
        for code in [11, 13] {
            let why = claim_disposition(Ok((code, unavailable.clone()))).unwrap_err();
            assert!(why.contains(&format!("client exit {code}")), "{why}");
        }
        assert!(claim_disposition(Err(anyhow::anyhow!("intake closed"))).is_err());
    }
}
