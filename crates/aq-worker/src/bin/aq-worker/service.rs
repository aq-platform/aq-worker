//! `aq-worker run --service-config` and `aq-worker service ...` (spec 0007 phase 1):
//! the glue between `aq-node-service` and the native pipeline.
mod disk;
mod enrollment;
mod journal_snapshot;
mod lost_attempt;
mod machine_reporting;
mod owed_push;
mod recover_checkout;
mod recovery;
mod release_sandbox;
mod slot_attempt;
use lost_attempt::{LostAttempt, destroyable, preserved_sandbox_record, release_lost};
mod supervision;
use anyhow::{Context, Result, bail, ensure};
use aq_node_service::session::NodeSession;
use aq_node_service::{
    AqGitConfig, AqGitFactory, AttemptOutcome, EnrollmentFile, Layout, LinkError, MachineLink,
    RecoverOutcome, ServerLink, ServiceConfig, ServiceState, SlotBackend, SlotContext, Supervisor,
    UnitSpec, default_machine_key, recorded_handoff, write_machine_json, write_private,
};
use aq_observation_store::{
    HttpOwnerPeer,
    node::{Node as ObservationNode, NodeLimits, Observations},
};
use aq_protocol::{
    EnrollRequest, HandoffNotice, HandoffReason, PROTOCOL_VERSION, SlotsRequest, valid_machine_key,
};
use aq_worker::{
    client::Client,
    config::WorkerConfig,
    native::journal::{Journal, RecoveryHold},
    native::runner::{
        ClaudeDockerExecutor, ExecutorConfig, NativeConfig, NativeExecutor, RunDisposition,
        SalvageDisposition, claimed_attempts, destroy_claimed_sandboxes, forget_agent_channel,
        lock_recovery_scope, readopt_running, retained_attempts, run_node_slot, run_until_attempt,
        salvage_interrupted, settled_claimed_attempts, unconfirmed_retention_attempt,
    },
};
use clap::{Args, Subcommand};
use enrollment::enroll;
#[cfg(test)]
use enrollment::{Enrollment, Host, enroll_in, pending_enrollment, staged};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
pub(crate) use supervision::run_service;
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum ServiceCmd {
    /// Enroll node 1 with a single-use code (prompted, or the first stdin line), claim the machine
    /// key, mint nodes 2..N, write machine.json and service.toml. With --cf-service-token the next
    /// two prompts or lines are the node Access client id and secret.
    Enroll(ServiceEnrollArgs),
    /// Install and start the systemd user service for an enrolled profile.
    Install {
        #[arg(long)]
        profile: String,
    },
    /// Stop and remove the service; --purge also deletes its configuration and state.
    Uninstall {
        #[arg(long)]
        profile: String,
        #[arg(long)]
        purge: bool,
    },
    Status {
        #[arg(long)]
        profile: String,
    },
    /// Recover a retained checkout for an absent or quarantined sandbox.
    RecoverCheckout(recover_checkout::Checkout),
    /// Queue a retained reconciliation archive after its recovery failure is fixed.
    RecoverArchive {
        #[arg(long)]
        profile: String,
        #[arg(long)]
        node: u32,
        #[arg(long)]
        slot: u32,
        #[arg(long)]
        archive_id: Uuid,
    },
    /// Verify this worker's digest and checkpoint command in a pinned sandbox image.
    #[cfg(feature = "provider_records")]
    CheckSandboxWorker {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        image: String,
    },
    /// Read the current hold and journal identity for one slot of an enrolled node.
    DiagnoseHold(recover_checkout::diagnose::DiagnoseHold),
    /// Destroy the stopped sandbox an attempt of this slot preserved (its work was never
    /// copied back, so the service never destroys it). The reason is recorded as the destroy
    /// evidence.
    ReleaseSandbox(release_sandbox::ReleaseSandbox),
}
#[derive(Args)]
pub struct ServiceEnrollArgs {
    #[arg(long)]
    profile: String,
    #[arg(long)]
    server: String,
    /// Enrolled nodes on this machine. Agent slots are controlled by the server.
    #[arg(long = "nodes", alias = "slots", default_value_t = 1)]
    nodes: u32,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    machine_key: Option<String>,
    #[arg(long)]
    cf_service_token: bool,
    #[arg(long)]
    native_template: PathBuf,
    #[arg(long)]
    aq_git: PathBuf,
    #[arg(long, default_value = "/usr/bin/git")]
    git_executable: PathBuf,
    /// Enroll a profile that is already enrolled (after a revoke): redeems a new code and
    /// replaces its credentials and configuration. `service install` then restarts it.
    #[arg(long)]
    reconfigure: bool,
}

pub async fn dispatch(cmd: ServiceCmd) -> Result<()> {
    match cmd {
        ServiceCmd::Enroll(args) => enroll(args).await,
        ServiceCmd::Install { profile } => install(&profile),
        ServiceCmd::Uninstall { profile, purge } => uninstall(&profile, purge),
        ServiceCmd::Status { profile } => status(&profile),
        ServiceCmd::RecoverCheckout(checkout) => checkout.run().await,
        ServiceCmd::RecoverArchive {
            profile,
            node,
            slot,
            archive_id,
        } => {
            let (machine, _) = loaded(&profile)?;
            ensure!(
                machine.enrolled_nodes().contains(&node)
                    && (1..=aq_protocol::MAX_NODE_SLOTS).contains(&slot),
                "unknown node or slot"
            );
            machine
                .for_node(node)
                .request_archived_recovery(slot, archive_id)
        }
        #[cfg(feature = "provider_records")]
        ServiceCmd::CheckSandboxWorker { socket, image } => {
            use aq_sandbox_archive::docker_engine::{Api, UnixSocketTransport, validate_socket};
            let (_, digest) = image
                .rsplit_once('@')
                .context("sandbox image must be pinned")?;
            aq_worker::backend::TemplateDigest::parse(digest)?;
            validate_socket(&socket).map_err(anyhow::Error::msg)?;
            let worker = aq_worker::native::launch::claude_docker::own_driver()?
                .0
                .checkpoint_worker();
            let api = Api::new(
                UnixSocketTransport::new(socket),
                "/v1.44",
                std::time::Duration::from_secs(15),
            );
            worker.probe(&api, &image).await?;
            println!("sandbox checkpoint worker self-check passed");
            Ok(())
        }
        ServiceCmd::DiagnoseHold(diagnose) => diagnose.run(),
        ServiceCmd::ReleaseSandbox(release) => release.run().await,
    }
}

/// The native pipeline behind the supervisor: one `run_until_attempt` per call.
pub struct NativeSlotBackend {
    template: PathBuf,
    source_recovery_pass_limit: u32,
    conversation_root: Option<PathBuf>,
    /// Attempts whose restart handoff notice the server accepted; a retried recovery does
    /// not post them again.
    notified: std::sync::Mutex<std::collections::HashSet<Uuid>>,
    manual_pause: std::collections::BTreeMap<Uuid, watch::Receiver<bool>>,
    native_active: std::collections::BTreeMap<Uuid, Arc<std::sync::atomic::AtomicUsize>>,
    sessions: std::collections::BTreeMap<Uuid, Arc<NodeSession>>,
    /// Each node's observation registrar. The docker-local executor registers each
    /// launched attempt's transcript with it.
    observations: std::collections::BTreeMap<Uuid, Observations>,
    /// `[observations] transcript_max_bytes` and `transcript_max_files`.
    transcript_bound: Option<aq_handoff_note::TranscriptBound>,
    /// Spec 0017: each node's pulled admitted environments, shared by its slots.
    #[cfg(feature = "project_environments")]
    environments: std::collections::BTreeMap<Uuid, aq_environment_builder::node::Held>,
    /// Each supervisor shares its report and template advertisements with its slots.
    /// Installs, holds and removals meet on disk under `<state_root>/harnesses`.
    #[cfg(feature = "provider_records")]
    bundles: std::collections::BTreeMap<Uuid, aq_node_service::harness_bundles::NodeBundles>,
    /// The sandbox daemon's storage roots, read once for every node and slot of this service
    /// (they share the template's daemon), not on each admission check.
    daemon: aq_sandbox_archive::docker_engine::DaemonCache,
}
/// Starts a node's observation service: its store under `<state_root>/observations/<node id>`,
/// the transport owner handshake and delivery. A failure leaves the node running unobserved.
fn start_observations(
    config: &ServiceConfig,
    worker: &WorkerConfig,
    boot_id: Uuid,
) -> Option<ObservationNode> {
    let (o, node) = (&config.observations, worker.node_id);
    let ms = std::time::Duration::from_millis;
    let start = || -> Result<ObservationNode> {
        let edge: Vec<(&str, &str)> = match (&worker.cf_client_id, &worker.cf_client_secret) {
            (Some(id), Some(secret)) => vec![
                ("cf-access-client-id", id),
                ("cf-access-client-secret", secret),
            ],
            _ => vec![],
        };
        let peer = HttpOwnerPeer::for_node(
            &worker.server_url,
            node,
            &worker.credential,
            &edge,
            ms(o.request_timeout_ms),
        )?;
        let limits = NodeLimits {
            store_file_bytes: o.store_file_bytes,
            store_data_bytes: o.store_data_bytes,
            store_cache_bytes: o.store_cache_bytes as usize,
            tracked_identities: o.tracked_identities as usize,
            max_sources: u64::from(o.max_sources),
            resume_grace: ms(o.resume_grace_ms),
            discovery_entries: o.discovery_entries as usize,
            poll: ms(o.poll_ms),
            retry_start: ms(o.retry_start_ms),
            retry_max: ms(o.retry_max_ms),
            refusal_window: std::time::Duration::from_secs(60),
            finish_drain: ms(o.finish_drain_ms),
        };
        let directory = config.state_root.join("observations");
        ObservationNode::start(
            &directory,
            node,
            boot_id,
            limits,
            peer,
            move |line| tracing::info!(%node, "{line}"),
        )
    };
    start()
        .inspect_err(|e| tracing::error!(%node, "node observations not started: {e:#}"))
        .ok()
}
/// Runs `f` on a scoped std thread, which is outside the async runtime: a blocking HTTP client
/// panics when built or dropped on a runtime thread. `None` when `f` panicked.
fn off_runtime<T: Send>(f: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|s| s.spawn(f).join().ok())
}
/// Stops each node's observation service and drops it (and its blocking HTTP client) off the
/// async runtime. Each `shutdown` waits for its thread, at most one server call.
fn stop_observations(nodes: Vec<ObservationNode>) {
    if off_runtime(move || nodes.into_iter().for_each(ObservationNode::shutdown)).is_none() {
        tracing::error!("node observations shutdown panicked");
    }
}
/// Starts the observation service of every enrolled node this service runs. A retired node
/// (an enrolled node above `nodes`) never registers this boot, so the server refuses its
/// Prepare forever: its retained observation data is left untouched, nothing is sent for it,
/// and one line per boot says so.
fn start_node_observations(
    config: &ServiceConfig,
    nodes: Vec<(WorkerConfig, Arc<NodeSession>)>,
) -> (
    Vec<ObservationNode>,
    std::collections::BTreeMap<Uuid, Observations>,
) {
    let (mut started, mut registrars) = (Vec::new(), std::collections::BTreeMap::new());
    for (worker, session) in nodes {
        let node = worker.node_id;
        if session.retired() {
            let retained = config
                .state_root
                .join("observations")
                .join(node.to_string());
            if retained.exists() {
                tracing::info!(%node, nodes = config.nodes, retained = %retained.display(),
                    "node observations not run: node is not run by this service; its retained observation data is left in place and not retried");
            }
            continue;
        }
        // Off the async runtime: a failed start drops a blocking HTTP client, which panics there.
        let service = std::thread::scope(|s| {
            s.spawn(|| start_observations(config, &worker, session.boot_id))
                .join()
                .ok()
                .flatten()
        });
        if let Some(service) = service {
            registrars.insert(node, service.observations());
            started.push(service);
        }
    }
    (started, registrars)
}
impl NativeSlotBackend {
    pub fn new(template: PathBuf) -> Self {
        Self {
            template,
            source_recovery_pass_limit: aq_node_service::RetryConfig::default().recovery_pass_limit
                - 1,
            conversation_root: None,
            notified: Default::default(),
            manual_pause: Default::default(),
            native_active: Default::default(),
            sessions: Default::default(),
            observations: Default::default(),
            transcript_bound: None,
            #[cfg(feature = "project_environments")]
            environments: Default::default(),
            #[cfg(feature = "provider_records")]
            bundles: Default::default(),
            daemon: Default::default(),
        }
    }
    fn load_native_config(&self, _node: Uuid) -> Result<NativeConfig> {
        #[cfg(feature = "provider_records")]
        if let Some(bundles) = self
            .bundles
            .get(&_node)
            .and_then(|bundles| bundles.0.as_ref())
        {
            return NativeConfig::load_for_node(bundles.template_allowlist(&self.template));
        }
        NativeConfig::load(&self.template)
    }
    fn native_config(&self, ctx: &SlotContext) -> Result<NativeConfig> {
        let cfg = configure_slot(self.load_native_config(ctx.node_id)?, ctx)?;
        Ok(self.node_settings(cfg, ctx.node_id))
    }
    /// The node's live Settings, held environments and bundles over its template: what a
    /// slot's admission check and a qualification job (`qualification`) both see.
    fn node_settings(&self, mut cfg: NativeConfig, node_id: Uuid) -> NativeConfig {
        // The node's Settings, live: a change applies at the slot's next admission check.
        if let (Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }), Some(node)) =
            (&mut cfg.executor, self.sessions.get(&node_id))
        {
            let limits = aq_sandbox_archive::LiveLimits(node.limits.clone());
            if let Some(cache) = &mut settings.host.build_cache {
                cache.with_node_limits(limits.clone());
            }
            settings.host.docker_local.node_limits = limits;
            settings.host.docker_local.daemon = self.daemon.clone();
        }
        // Spec 0022: a bundle installed since the last cycle is used at this one, no restart.
        #[cfg(feature = "provider_records")]
        if let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) =
            &mut cfg.executor
        {
            settings.host.docker_local.harness_bundles =
                self.bundles.get(&node_id).cloned().unwrap_or_default();
        }
        #[cfg(feature = "project_environments")]
        if let (Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }), Some(held)) =
            (&mut cfg.executor, self.environments.get(&node_id))
        {
            settings.host.docker_local.environments = held.clone();
        }
        cfg
    }
}
/// Recovery's `launch_closure_pending`: an execution was granted and the journal holds no
/// launch intent, host history or result for it (`runner::recovery::pre_launch`).
fn never_launched<T>(recovered: &Result<T>) -> bool {
    let hold = recovered.as_ref().err().and_then(|e| e.downcast_ref());
    matches!(hold, Some(RecoveryHold("launch_closure_pending", _)))
}
/// R1: a recovery that retrying cannot change (an unreadable or inconsistent journal, a
/// Prepare or launch whose disposition recovery cannot settle) holds the slot with its reason,
/// shown by `service status`, instead of being retried with backoff forever.
fn held_if_permanent(recovered: Result<RecoverOutcome>) -> Result<RecoverOutcome> {
    match recovered {
        Err(e) => match e.downcast_ref::<RecoveryHold>() {
            Some(RecoveryHold(reason, cause)) => {
                Ok(RecoverOutcome::Held(format!("{reason}: {cause:#}")))
            }
            None => Err(e),
        },
        ok => ok,
    }
}
/// The executor a node registers with. The template's own session host root is a placeholder:
/// every slot replaces it (`slot_native_config`) and an installer does not have to create it,
/// yet the executor's preflight opens it. A node whose template named a missing directory
/// never registered, so none of its slots polled. The preflight is given the service's runtime
/// root (the parent of each slot's runtime directory), which exists before any node starts.
fn registration_host_root(executor: &mut Option<ExecutorConfig>, ctx: &SlotContext) -> Result<()> {
    let runtime = ctx.git_socket.parent().and_then(Path::parent);
    if let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = executor {
        settings.host.root = runtime.context("slot runtime directory")?.to_owned();
    }
    Ok(())
}
/// The native template, pointed at the slot's state (journal, Git) and runtime directory
/// (aq-git's socket, the session host root). The renderer is the template's own.
fn slot_native_config(template: &Path, ctx: &SlotContext) -> Result<NativeConfig> {
    configure_slot(NativeConfig::load(template)?, ctx)
}
fn configure_slot(mut cfg: NativeConfig, ctx: &SlotContext) -> Result<NativeConfig> {
    cfg.capacity.slots = 1;
    cfg.state_dir = ctx.state_dir.clone();
    cfg.git_socket = ctx.git_socket.clone();
    cfg.git_root = ctx.state_dir.join("git");
    if let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &mut cfg.executor {
        settings.host.root = ctx.host_root.clone();
    } else {
        bail!("the worker service needs the Claude docker-local executor in its native template");
    }
    cfg.validate()?;
    Ok(cfg)
}
/// D2: a recovery that failed because the guardian was lost: the outside proof that its
/// processes are dead, if one holds, and the reason. (The stopped contract carries only a
/// guardian's own evidence, so the stop itself is never reported.)
fn unproven<T>(result: &Result<T>) -> Option<(Option<aq_protocol::StopProof>, String)> {
    let e = result.as_ref().err()?;
    let lost = e.downcast_ref::<aq_session_host::StopUnproven>()?;
    Some((lost.proof.clone(), format!("{e:#}")))
}
/// Stops (never destroys) every sandbox of `attempt` that may still run; a stop must be
/// confirmed. The stopped sandbox stays for the operator (`service release-sandbox`).
async fn stop_attempt_sandboxes(
    backend: &mut impl aq_worker::backend::PlacementBackend,
    node: Uuid,
    attempt: Uuid,
) -> Result<()> {
    use aq_worker::backend::SandboxState;
    for entry in backend.list_owned(node).await? {
        let done = matches!(
            entry.state,
            SandboxState::Stopped | SandboxState::Archived | SandboxState::Destroyed
        );
        if entry.sandbox.owner.attempt_id == attempt && !done {
            let stopped = backend.stop(&entry.sandbox).await;
            ensure!(
                stopped.is_confirmed(),
                "sandbox {} stop unconfirmed",
                entry.sandbox.backend_id
            );
        }
    }
    Ok(())
}
/// What a restarted node tells the server about an interrupted attempt: the reason recorded
/// before the cut (an owner stop stays exempt from budgets), else a plain restart.
fn restart_reason(ctx: &SlotContext, attempt: Uuid) -> HandoffReason {
    recorded_handoff(&ctx.host_root, attempt).unwrap_or(HandoffReason::Restart)
}

impl NativeSlotBackend {
    /// Failed source recovery passes before its hold: one pass before the supervisor's own
    /// limit, which follows the server's Setting once a control reply carried it.
    fn source_pass_limit(&self, node: Uuid) -> u32 {
        let limits = self.sessions.get(&node).and_then(|session| {
            *(session.limits.read()).unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let configured = self.source_recovery_pass_limit + 1;
        aq_protocol::NodeLimits::recovery_pass_limit(limits.as_ref(), configured) - 1
    }
}
#[async_trait::async_trait]
impl SlotBackend for NativeSlotBackend {
    async fn node_control(
        &self,
        ctx: SlotContext,
        reply: &aq_protocol::ControlResponse,
    ) -> Result<()> {
        let session = self
            .sessions
            .get(&ctx.node_id)
            .context("node session absent")?;
        session.update(reply)?;
        if !session.aware() {
            return Ok(());
        }
        session
            .register_current(|operation_id, slots| async move {
                let worker = WorkerConfig::load(&ctx.enrollment)?;
                let template = self.template.display();
                let mut config = self
                    .load_native_config(ctx.node_id)
                    .with_context(|| format!("native template {template}"))?;
                registration_host_root(&mut config.executor, &ctx)?;
                ClaudeDockerExecutor::configured(&worker)?
                    .preflight(&config)
                    .with_context(|| format!("executor of native template {template}"))?;
                // Reprobed on every registration, so no source feature outlives its runtime.
                let capabilities = config.registered_capabilities()?;
                let client = aq_worker::native::http::NativeClient::from_config(&worker)?
                    .for_node_slot(1, slots);
                client
                    .register(&aq_admission::transport::Register {
                        schema_version: 1,
                        operation_id,
                        identity: aq_admission::transport::WorkerIdentity {
                            node_id: worker.node_id,
                            boot_id: session.boot_id,
                        },
                        runtime: config.runtime.runtime,
                        capabilities,
                        features: config.features,
                    })
                    .await?;
                Ok(())
            })
            .await
    }

    async fn ready(&self, node_id: Uuid) {
        if let Some(session) = self.sessions.get(&node_id) {
            session.room().await;
        }
    }
    async fn run_attempt(
        &self,
        ctx: SlotContext,
        shutdown: watch::Receiver<bool>,
        pause: watch::Receiver<bool>,
    ) -> Result<AttemptOutcome> {
        self.run_slot_attempt(ctx, shutdown, pause).await
    }
    async fn recover(&self, ctx: SlotContext) -> Result<RecoverOutcome> {
        held_if_permanent(Box::pin(self.recover_attempts(ctx)).await)
    }
    async fn runtime_available(&self, ctx: &SlotContext) -> bool {
        let Ok(cfg) = self.native_config(ctx) else {
            return true;
        };
        let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = cfg.executor
        else {
            return true;
        };
        let docker = settings.host.docker_local;
        aq_worker::backend::docker_local::DockerLocalBackend::connect_unix(docker)
            .await
            .is_ok()
    }
    async fn release_claimed(&self, ctx: SlotContext) -> Result<usize> {
        let cfg = self.native_config(&ctx)?;
        let claimed = destroyable(&ctx.state_dir, settled_claimed_attempts(&cfg, ctx.node_id)?);
        let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &cfg.executor
        else {
            return Ok(0);
        };
        if claimed.is_empty() {
            return Ok(0);
        }
        let docker = settings.host.docker_local.clone();
        let mut backend =
            aq_worker::backend::docker_local::DockerLocalBackend::connect_unix(docker).await?;
        let root = &settings.host.root;
        destroy_claimed_sandboxes(&mut backend, root, ctx.node_id, &claimed).await
    }
    fn reclamation_receipts(
        &self,
        ctx: &SlotContext,
    ) -> Result<Option<Vec<aq_node_service::disk::RetainedSource>>> {
        aq_worker::native::runner::reclamation_receipts(&self.native_config(ctx)?, ctx.node_id)
    }
    fn host_alive(&self, ctx: &SlotContext) -> bool {
        aq_session_host::SessionHost::any_running(&ctx.host_root)
    }
    fn retained_attempts(&self, ctx: &SlotContext) -> Result<Vec<Uuid>> {
        retained_attempts(&self.native_config(ctx)?, ctx.node_id)
    }
    fn unconfirmed_retention(&self, ctx: &SlotContext) -> Result<Option<Uuid>> {
        unconfirmed_retention_attempt(&self.native_config(ctx)?, ctx.node_id)
    }
    fn unconfirmed_worktree_claim(&self, ctx: &SlotContext) -> Result<Option<Uuid>> {
        let pending = aq_worker::native::runner::unconfirmed_worktree_claim(
            &self.native_config(ctx)?,
            ctx.node_id,
        )?;
        let kept = recovery::terminal_retention::released(&ctx.state_dir)?;
        Ok(pending.filter(|attempt| kept.as_ref().is_none_or(|k| k.attempt_id != *attempt)))
    }
    fn build(&self) -> &str {
        env!("AQ_WORKER_VERSION")
    }
    async fn owed_push(&self, ctx: &SlotContext) -> Result<Option<Uuid>> {
        self.owed_source_push(ctx).await
    }
    async fn push_owed(&self, ctx: &SlotContext, attempt: Uuid) -> Result<()> {
        self.push_owed_source(ctx, attempt).await
    }
    async fn owed_push_final(
        &self,
        ctx: &SlotContext,
        attempt: Uuid,
        error: &anyhow::Error,
    ) -> bool {
        self.owed_push_refused_for_good(ctx, attempt, error).await
    }
    async fn keep_owed(
        &self,
        ctx: &SlotContext,
        attempt: Uuid,
    ) -> Result<aq_node_service::KeptPush> {
        self.keep_owed_source(ctx, attempt).await
    }
}

/// The outbox survives slot rotation and worker restart. An attempt may still
/// be settling when its snapshot appears, so retry until the server accepts it.
async fn upload_attempt_conversations(
    directory: PathBuf,
    link: Arc<ServerLink>,
    mut stop: watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while !*stop.borrow() {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            _ = tick.tick() => {}
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(attempt) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| Uuid::parse_str(n).ok())
            else {
                continue;
            };
            let result = async {
                let body = aq_handoff_note::read_private(
                    &path,
                    aq_worker::conversation::MAX_SNAPSHOT_BYTES as u64,
                )?;
                let receipt = link
                    .attempt_conversation(attempt, &serde_json::from_slice(&body)?)
                    .await?;
                ensure!(
                    receipt["attempt_id"] == attempt.to_string(),
                    "unexpected attempt conversation acknowledgement"
                );
                std::fs::remove_file(path)?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = result {
                tracing::debug!(attempt_id = %attempt, %error, "provider conversation upload pending");
            }
            if *stop.borrow() {
                return;
            }
        }
    }
}

/// Spec 0017: the node's sandbox daemon as the admitted-environments poll uses it,
/// through the template's docker-local configuration (its static templates only).
#[cfg(feature = "project_environments")]
struct NodeTemplates(aq_worker::backend::docker_local::DockerLocalConfig);
#[cfg(feature = "project_environments")]
impl aq_environment_builder::node::Templates for NodeTemplates {
    async fn pull(
        &mut self,
        environment: &aq_environment_builder::node::AdmittedEnvironment,
    ) -> Result<()> {
        let mut docker = self.0.clone();
        docker.admit(std::slice::from_ref(environment))?;
        let digest = aq_worker::backend::TemplateDigest::parse(environment.digest.clone())?;
        let transport =
            aq_worker::backend::docker_local::UnixSocketTransport::new(docker.socket.clone());
        let mut backend =
            aq_worker::backend::docker_local::DockerLocalBackend::connect_template_checker(
                docker, transport,
            )
            .await
            .map_err(|error| {
                use aq_environment_builder::node::PullError;
                use aq_worker::backend::BackendError;
                let detail = format!("connect sandbox daemon: {error}");
                match error {
                    BackendError::Uncertain(_) | BackendError::Unavailable(_) => {
                        PullError::Uncertain(detail)
                    }
                    _ => PullError::Failed(detail),
                }
            })?;
        Ok(backend.ensure_template(&digest).await?)
    }
    async fn remove(
        &mut self,
        environment: &aq_environment_builder::node::AdmittedEnvironment,
    ) -> Result<aq_environment_builder::node::Removal> {
        let digest = aq_worker::backend::TemplateDigest::parse(environment.digest.clone())?;
        let mut backend =
            aq_worker::backend::docker_local::DockerLocalBackend::connect_unix(self.0.clone())
                .await?;
        Ok(backend.remove_template(&digest, &environment.image).await?)
    }
}
/// Spec 0017: pulls the server's admitted environments by digest, reports those
/// this node holds ready, and removes the images of those that left the list once
/// nothing uses them, on the node's idle presence interval.
#[cfg(feature = "project_environments")]
async fn hold_environments(
    worker: WorkerConfig,
    config: ServiceConfig,
    held: aq_environment_builder::node::Held,
    stop: watch::Receiver<bool>,
) {
    let node = worker.node_id;
    let native = match NativeConfig::load(&config.native_template) {
        Ok(native) => native,
        Err(e) => return tracing::error!(%node, "admitted environments not held: {e:#}"),
    };
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = native.executor
    else {
        return;
    };
    let server = aq_environment_builder::Server {
        url: worker.server_url,
        credential: worker.credential,
        cf_access: worker.cf_client_id.zip(worker.cf_client_secret),
        max_reply_bytes: config.environments.max_reply_bytes,
    };
    let poll = aq_environment_builder::node::Poll {
        // As often as an idle node renews its presence (`NodeInventory::poll_need`).
        interval: std::time::Duration::from_millis(native.inventory_ttl_ms / 2),
        max_list_bytes: config.environments.max_list_bytes,
    };
    let templates = NodeTemplates(settings.host.docker_local);
    if let Err(e) = aq_environment_builder::node::hold(&server, held, poll, stop, templates).await {
        tracing::error!(%node, "admitted environments not held: {e:#}");
    }
}
/// Self-repair P47, R16: runs the node's qualification jobs (the projects' `node_check`) in
/// sandboxes set up as its attempts' are, from the same live settings a slot admits with.
#[cfg(feature = "project_environments")]
async fn qualify_node(
    worker: WorkerConfig,
    config: ServiceConfig,
    backend: Arc<NativeSlotBackend>,
    stop: watch::Receiver<bool>,
) {
    use aq_environment_builder::qualify;
    use aq_worker::backend::{Ownership, docker_local::DockerLocalBackend};
    let node = worker.node_id;
    let (Ok(native), Some(session)) = (
        backend.load_native_config(node),
        backend.sessions.get(&node),
    ) else {
        return tracing::error!(%node, "qualification jobs not run: no native config or session");
    };
    let boot = session.boot_id;
    let cf = (worker.cf_client_id.as_deref()).zip(worker.cf_client_secret.as_deref());
    let remote = || aq_node_git::Remote::new(&worker.server_url, &worker.credential, cf);
    let git = native.node_git.as_ref().map(|c| c.node(remote()));
    let server = aq_environment_builder::Server {
        url: worker.server_url.clone(),
        credential: worker.credential.clone(),
        cf_access: worker
            .cf_client_id
            .clone()
            .zip(worker.cf_client_secret.clone()),
        max_reply_bytes: config.environments.max_reply_bytes,
    };
    // As often as an idle node renews its presence (`NodeInventory::poll_need`).
    let interval = std::time::Duration::from_millis(native.inventory_ttl_ms / 2);
    let work = config
        .state_root
        .join("qualifications")
        .join(node.to_string());
    let sandbox = |job: qualify::Job, tree: PathBuf| {
        let (backend, stop) = (backend.clone(), stop.clone());
        async move {
            let cfg = backend.node_settings(backend.load_native_config(node)?, node);
            let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = cfg.executor
            else {
                bail!("this node has no docker-local executor");
            };
            use aq_worker::sandbox_driver::qualify::{driver_config, harness};
            if harness(&job.harness).is_none() {
                let reason = format!(
                    "harness {:?} does not run in a docker-local sandbox",
                    job.harness
                );
                return Ok(qualify::refused(reason));
            }
            let owner = Ownership {
                node_id: node,
                boot_id: boot,
                attempt_id: job.job_id,
            };
            // An environment the node does not hold is the job's failure, with that reason.
            let limit =
                (job.limit_secs > 0).then(|| std::time::Duration::from_secs(job.limit_secs));
            let (driver, _lease) = driver_config(&settings, owner, &job, tree)?;
            let connect = DockerLocalBackend::connect_unix;
            let commands = &job.commands;
            aq_worker::sandbox_driver::qualify::run(&driver, commands, limit, connect, stop).await
        }
    };
    if let Err(e) = qualify::run(&server, git, work, interval, stop.clone(), sandbox).await {
        tracing::error!(%node, "qualification jobs stopped: {e:#}");
    }
}
/// The node's one heartbeat. Only AQ's own refusal of the credential (revoked or invalid) stops
async fn node_presence(
    worker: WorkerConfig,
    backend: Arc<NativeSlotBackend>,
    mut stop: watch::Receiver<bool>,
) {
    let node = worker.node_id;
    let Ok(base) = backend.load_native_config(node) else {
        return;
    };
    let Some(session) = backend.sessions.get(&node).cloned() else {
        return;
    };
    let interval = std::time::Duration::from_millis((base.inventory_ttl_ms / 3).clamp(250, 5_000));
    while !*stop.borrow() {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stop.changed() => break,
        }
        let Ok(raw) = backend.load_native_config(node) else {
            continue;
        };
        let cfg = backend.node_settings(raw, node);
        if let Err(e) = aq_worker::native::runner::keep_node_presence(&worker, &cfg, &session).await
        {
            tracing::warn!(%node, "node presence keepalive failed: {e:#}");
        }
    }
}

/// The node's one heartbeat. Only AQ's own refusal of the credential (revoked or invalid) stops
/// the node; any other error (an edge 401/403, a 5xx AQ did not mark transient, a protocol
/// refusal) is logged and the loop is started again after a jittered back-off.
async fn node_heartbeat(
    worker: WorkerConfig,
    node_stop: watch::Sender<bool>,
    stop: watch::Receiver<bool>,
) -> Result<()> {
    use aq_worker::client::CallError;
    let node = worker.node_id;
    let client = Client::from_config(&worker).inspect_err(|e| {
        tracing::error!(%node, "node stopped: its heartbeat client was not built: {e:#}");
        node_stop.send_replace(true);
    })?;
    let mut attempt = 0;
    loop {
        let (mut wait, mut ended) = (stop.clone(), stop.clone());
        let started = tokio::time::Instant::now();
        let stopped = async move { drop(wait.wait_for(|v| *v).await) };
        match aq_worker::client::run_loop(&client, stopped).await {
            Ok(()) => return Ok(()),
            Err(e @ (CallError::Revoked | CallError::InvalidCredential)) => {
                tracing::error!(%node, "node stopped: the server refused its credential: {e}");
                node_stop.send_replace(true);
                return Err(e.into());
            }
            Err(e) => {
                if started.elapsed() > std::time::Duration::from_secs(120) {
                    attempt = 0;
                }
                let delay = aq_node_service::backoff::delay(attempt, &mut rand::thread_rng());
                tracing::warn!(%node, attempt, "heartbeat failed, retrying in {delay:?}: {e}");
                attempt += 1;
                tokio::select! { _ = tokio::time::sleep(delay) => {}, _ = ended.wait_for(|v| *v) => return Ok(()) }
            }
        }
    }
}
/// The enrolled profile's configuration and the layout it describes (its own state and runtime
/// roots, not the defaults).
fn loaded(profile: &str) -> Result<(Layout, ServiceConfig)> {
    loaded_in(Layout::for_profile(profile)?, profile)
}
fn loaded_in(defaults: Layout, profile: &str) -> Result<(Layout, ServiceConfig)> {
    let config = ServiceConfig::load(&defaults.service_toml()).with_context(|| {
        format!("profile {profile} is not enrolled; run `aq-worker service enroll` first")
    })?;
    Ok((Layout::for_service(&defaults.config_dir, &config), config))
}
fn install(profile: &str) -> Result<()> {
    let (layout, config) = loaded(profile)?;
    let host = aq_node_service::os_service::RealHost;
    let pre = aq_node_service::preflight(&host)?;
    let manager = aq_node_service::detect()?;
    let sandbox_unit = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .is_some_and(|c| c.join("systemd/user/aq-sandbox-podman.service").exists());
    manager.install(&UnitSpec {
        profile: profile.to_owned(),
        aq_worker: std::fs::canonicalize(std::env::current_exe()?)?,
        service_toml: layout.service_toml(),
        requires_sandbox_unit: sandbox_unit,
        stop_timeout_secs: config.stop_timeout_secs(),
    })?;
    println!("installed aq-node@{profile} ({})", manager.kind());
    if !pre.linger {
        println!(
            "the service stops when you log out; run `loginctl enable-linger $USER` to keep it running"
        );
    }
    Ok(())
}
fn uninstall(profile: &str, purge: bool) -> Result<()> {
    // A custom state_root (or runtime_root) in service.toml is purged too.
    let layout = match loaded(profile) {
        Ok((layout, _)) => layout,
        Err(_) => Layout::for_profile(profile)?,
    };
    let manager = aq_node_service::detect()?;
    if manager.status(profile)? == ServiceState::NotInstalled {
        println!("aq-node@{profile}: not installed");
    } else {
        manager.uninstall(profile)?;
        println!("aq-node@{profile}: removed");
    }
    if purge {
        purge_dirs(&layout)?;
        println!("configuration and state purged");
    }
    Ok(())
}
fn purge_dirs(layout: &Layout) -> Result<()> {
    for dir in [&layout.state_root, &layout.runtime_root, &layout.config_dir] {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {}", dir.display())),
        }
    }
    Ok(())
}
fn status(profile: &str) -> Result<()> {
    let manager = aq_node_service::detect()?;
    let state = match manager.status(profile)? {
        ServiceState::Active => "active".to_owned(),
        ServiceState::Inactive => "inactive".to_owned(),
        ServiceState::Failed => "failed".to_owned(),
        ServiceState::NotInstalled => "not installed".to_owned(),
        ServiceState::Other(s) => s,
    };
    println!("aq-node@{profile} ({}): {state}", manager.kind());
    if state != "not installed"
        && let Ok(Some(mask)) = manager.umask(profile)
    {
        println!("{}", umask_line(profile, mask));
    }
    if let Ok((layout, config)) = loaded(profile) {
        println!("machine {}: {} node(s)", config.machine_key, config.nodes);
        for node in layout.enrolled_nodes() {
            let view = layout.for_node(node);
            let enrolled = EnrollmentFile::load(&view.slot_enrollment(1)).ok();
            let id = enrolled
                .as_ref()
                .map_or_else(|| "unenrolled".into(), |e| e.node_id.to_string());
            println!(
                "node {node}: {id}{}",
                if node > config.nodes {
                    " (retiring)"
                } else {
                    ""
                }
            );
            let slots = view.existing_slots();
            for &slot in &slots {
                println!("  {}", slot_line(&view, slot));
                if let Some(action) = view
                    .held_reason(slot)
                    .map(|why| recovery_action(profile, node, slot, &why))
                {
                    println!("    {action}");
                }
                if let Some(enrolled) = &enrolled {
                    recover_checkout::detach::print_custody(&view, slot, enrolled.node_id);
                }
                for (attempt, why) in push_failures(&view.current(slot).join("git/worktrees")) {
                    println!("    recorded commits of attempt {attempt} not pushed yet: {why}");
                }
            }
            println!("  {}", usable_line(&view, &slots));
        }
        // One repository per project for the whole profile: its first fetch runs once
        // for every slot, and may take hours.
        let native = NativeConfig::load(&config.native_template).ok();
        if let Some(node_git) = native.and_then(|n| n.node_git) {
            for seed in aq_node_git::seeding(&node_git.repositories) {
                println!("{}", seed.line());
            }
        }
    }
    Ok(())
}
/// The background pushes of recorded commits that failed (`<worktree>.push-failed`), by
/// attempt. The next record or the result push retries them.
fn push_failures(worktrees: &Path) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(worktrees) else {
        return vec![];
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|e| e == aq_node_git::PUSH_FAILED)
        })
        .filter_map(|path| {
            let attempt = path.file_stem()?.to_string_lossy().into_owned();
            let why = std::fs::read_to_string(&path).ok()?;
            Some((attempt, why.trim().chars().take(240).collect()))
        })
        .collect()
}
/// The service's umask line of `service status`. A umask that leaves group or world write on
/// the worktrees the worker's Git creates fails every attempt's result source check.
fn umask_line(profile: &str, mask: u32) -> String {
    if aq_node_service::os_service::permissive_umask(mask) {
        format!(
            "umask {mask:04o}: too permissive: slot worktrees become group/world-writable and every attempt fails the result source owner/mode check; run `aq-worker service install --profile {profile}` (its unit sets UMask={:04o})",
            aq_node_service::os_service::WORKER_UMASK
        )
    } else {
        format!("umask {mask:04o}")
    }
}
/// One slot of `service status`, including any owner hold or automatic readiness wait.
fn slot_line(layout: &Layout, slot: u32) -> String {
    if let Some(why) = layout.held_reason(slot) {
        format!(
            "slot {slot}: held until the owner releases it: {}",
            why.trim()
        )
    } else if let Some(why) = layout.admission_wait_reason(slot) {
        format!("slot {slot}: waiting for sandbox readiness (automatic retry): {why}")
    } else {
        format!("slot {slot}: not held")
    }
}
/// The reason code of a slot hold: the text before its first `:`, as `recover-checkout`
/// compares it (a hold written before reasons named their attempt is the bare code).
pub(crate) fn hold_code(why: &str) -> &str {
    why.split(':').next().unwrap_or_default().trim()
}
/// The attempt a hold names (`<code>: attempt <id>`), if it names one.
pub(crate) fn hold_attempt(why: &str) -> Option<Uuid> {
    let (_, rest) = why.split_once("attempt ")?;
    Uuid::parse_str(rest.get(..36)?).ok()
}
/// The hold reason recovery records for an unsalvageable attempt: its code and the attempt.
pub(crate) fn held_attempt(code: &str, attempt: Uuid) -> String {
    format!("{code}: attempt {attempt}")
}
/// What the owner can do about a held slot. Local automated recovery stopped because it is
/// unsafe (the work cannot be copied back, or there is none to copy); the supported command
/// records exactly one failed handoff for the named attempt and keeps the stopped sandbox.
/// A hold with no local command is escalated to the AQ owner with its reason.
fn recovery_action(profile: &str, node: u32, slot: u32, why: &str) -> String {
    let attempt = hold_attempt(why).map_or_else(|| "<attempt>".to_owned(), |a| a.to_string());
    let command = |source: &str, flag: &str| {
        format!(
            "recovery: verify {source}, then run `aq-worker service recover-checkout --profile {profile} --node {node} --slot {slot} --attempt-id {attempt} --expected-head <commit>{flag}` to record one failed handoff. For an expired publication grant, add `--terminal-retention` to confirm the admitted export and keep the slot held."
        )
    };
    match hold_code(why) {
        "sandbox_absent" => format!(
            "{} Add `--terminal-retention --detach` to keep the stopped generation in custody and return the slot to polling after confirmation.",
            command("the retained checkout's commit", "")
        ),
        "credential_in_workspace" | "copy_back_refused" => command(
            "the attempt's original input checkpoint",
            " --original-checkpoint",
        ),
        "terminal_retention_pending" | "terminal_detach_failed" => format!(
            "recovery: automatic terminal retention rechecks attempt {attempt}. Run `aq-worker service diagnose-hold --profile {profile} --node {node} --node-id <node-uuid> --slot {slot} --expected-attempt-id {attempt}` and share the original output identity and recorded cause with the AQ owner."
        ),
        "result_source_workspace_missing" => format!(
            "recovery: source retention is held for stopped attempt {attempt}. Ask the enrolled host owner and AQ owner to check local custody and central aq-git receipts for the original assignment."
        ),
        "result_source_workspace_changed" => format!(
            "recovery: source retention is held for stopped attempt {attempt}. Verify the original workspace route, directory identity and permissions with the enrolled host owner."
        ),
        "result_source_retention_failed" => format!(
            "recovery: source retention is held for stopped attempt {attempt}. Share this reason with the AQ owner"
        ),
        aq_node_service::RECOVERY_EXHAUSTED => format!(
            "recovery: the slot reached its recovery pass limit. The attempt's sandbox and the slot's state are kept. The slot is rechecked every minute and freed once recovery succeeds. Fix the recorded cause or escalate it with attempt {attempt} to the AQ owner"
        ),
        code => format!(
            "recovery: no local recovery command for {code}; escalate to the AQ owner with this slot's reason (the slot takes no work until then)"
        ),
    }
}
/// How many of the node's slots can take work: the slots that recovery does not hold.
fn usable_line(layout: &Layout, slots: &[u32]) -> String {
    let held = slots
        .iter()
        .filter(|slot| layout.held_reason(**slot).is_some())
        .count();
    format!(
        "usable slots: {} of {} ({held} held for the owner)",
        slots.len() - held,
        slots.len()
    )
}
/// `service release-sandbox`: the operator release of a sandbox one of the slot's attempts
/// preserved, through the slot's own node and the profile's native template.
/// Whether the slot's recovery still holds `attempt` for salvage: its `current` journal retains
/// it and it did not go through the lost path. An unreadable journal (a running service owns the
/// state) counts as held.
fn held_for_salvage(
    current: &Path,
    attempt: Uuid,
    retained: impl FnOnce() -> Result<Vec<Uuid>>,
) -> bool {
    current.join("journal").exists()
        && !preserved_sandbox_record(current, attempt).exists()
        && retained().map_or(true, |r| r.contains(&attempt))
}

#[cfg(test)]
mod tests;
