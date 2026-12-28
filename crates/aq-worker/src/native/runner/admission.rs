use super::*;
use crate::native::preparation::ScopedPresenceProducer;
use aq_admission::transport::WorkerIdentity;
use aq_node_service::session::{InFlight, NodeSession};
use aq_worker_protocol::git_author::AttemptOffer;
type NodeSlot = (Arc<NodeSession>, u32);
type Pause = (watch::Receiver<bool>, std::time::Duration);
pub(super) struct Polling {
    shutdown: watch::Receiver<bool>,
    pause: Option<Pause>,
    node: Option<NodeSlot>,
}
impl Polling {
    pub(super) fn new(
        shutdown: watch::Receiver<bool>,
        pause: Option<Pause>,
        node: Option<NodeSlot>,
    ) -> Self {
        Self {
            shutdown,
            pause,
            node,
        }
    }
}
pub(super) async fn run<E: NativeExecutor>(
    worker: &WorkerConfig,
    mut config: NativeConfig,
    executor: &mut E,
    polling: Polling,
) -> Result<RunDisposition> {
    let Polling {
        shutdown,
        pause,
        node,
    } = polling;
    config.validate()?;
    config.capacity.slots = 1;
    // The service keeps one heartbeat per node, also against a server without node slots.
    let serviced = node.is_some();
    let node = node.filter(|(n, _)| n.aware());
    // No network or state-directory publication precedes this implementation gate.
    executor.preflight(&config)?;
    if *shutdown.borrow() {
        return Ok(RunDisposition::ShutdownBeforeAdmission);
    }
    let admission = Admission::open(worker, config, shutdown, (node, serviced)).await?;
    admission.dispatch(executor, pause).await
}
struct Admission {
    config: NativeConfig,
    git: GitClient,
    disk: u64,
    client: NativeClient,
    heartbeat: Option<heartbeat::Heartbeat>,
    shutdown: watch::Receiver<bool>,
    identity: WorkerIdentity,
    pipeline: Arc<InputPipeline>,
    producer: ScopedPresenceProducer,
    held: std::fs::File,
    #[cfg(test)]
    reserve_refusals: std::sync::Mutex<std::collections::VecDeque<anyhow::Error>>,
}
type Found = (AttemptOffer, bool, u64, InFlight);
impl Admission {
    async fn open(
        worker: &WorkerConfig,
        config: NativeConfig,
        shutdown: watch::Receiver<bool>,
        service: (Option<NodeSlot>, bool),
    ) -> Result<Self> {
        let (node, serviced) = service;
        let profile = config.presence_profile()?;
        let git = config.git_client(worker)?;
        let disk = git.native_reservation_bytes()?;
        ensure!(
            disk <= config.capacity.disk_bytes,
            "native Git reservation exceeds configured capacity"
        );
        let mut client = NativeClient::from_config(worker)?
            .with_git_author_support(git.supports_checkpoint_author())
            .with_workspace_expansion(
                git.node.is_some()
                    && matches!(
                        config.executor.as_ref(),
                        Some(super::codex::ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. })
                        if settings.host.docker_local.project_bind_paths().is_some_and(|paths| paths.on_daemon(git.root()).is_ok())
                    ),
            );
        if let Some((node, slot)) = &node {
            client = client.for_node_slot(*slot, node.registered_slots());
        }
        // Each inventory names the template image this node launches, as resolved here.
        let template = config.resolved_launch_template().await;
        client = client.with_sandbox_template(template.as_ref());
        // And what its sandbox can actually take: copy bound and task PostgreSQL.
        client = client.with_sandbox_capacity(&config.sandbox_capacity().await);
        let (held, journal) = open_scope(&config, worker.node_id, &node)?;
        let (heartbeat, shutdown) = if serviced {
            (None, shutdown)
        } else {
            let (heartbeat, shutdown) = heartbeat::Heartbeat::start(worker, shutdown).await?;
            (Some(heartbeat), shutdown)
        };
        let identity = journal.state().identity.clone();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(config.state_dir.join("materials"))?;
        held.sync_all()?;
        let materials =
            MaterialStore::open(&config.state_dir.join("materials"), identity.clone(), 32)?;
        let mut pipeline = InputPipeline::new(journal, materials, client.clone());
        pipeline.retain_state_root(held.try_clone()?)?;
        if let Some((node, slot)) = &node {
            pipeline = pipeline
                .with_inventory(node.inventory.clone())
                .with_node_slot(node.clone(), *slot);
        }
        let pipeline = Arc::new(pipeline);
        check_root(&config, &held)?;
        if node.is_none() {
            client
                .register(&Register {
                    schema_version: 1,
                    operation_id: Uuid::new_v4(),
                    identity: identity.clone(),
                    runtime: config.runtime.runtime.clone(),
                    capabilities: config.registered_capabilities()?,
                    features: config.features.clone(),
                })
                .await?;
        }
        let (harnesses, ollama) = config.inventory_profile(template.as_ref());
        let mut producer = pipeline.scoped_presence(profile, harnesses, 0).await?;
        producer.ollama = ollama;
        Ok(Self {
            config,
            git,
            disk,
            client,
            heartbeat,
            shutdown,
            identity,
            pipeline,
            producer,
            held,
            #[cfg(test)]
            reserve_refusals: Default::default(),
        })
    }
    async fn execute<E: NativeExecutor>(
        &self,
        executor: &mut E,
        found: Found,
    ) -> Result<RunDisposition> {
        let _running = aq_node_git::seed::attempt(); // a seed of the node's repositories yields
        if !self.backend_ready().await {
            return Ok(RunDisposition::PollingPaused);
        }
        let Self {
            config,
            git,
            disk,
            shutdown,
            pipeline,
            producer,
            held,
            heartbeat,
            ..
        } = self;
        let (offer, workspace_required, offer_deadline, in_flight) = found;
        check_root(config, held)?;
        if *shutdown.borrow() {
            return Ok(RunDisposition::ShutdownBeforeAdmission);
        };
        // Before its grant the slot declines a failed attempt at once, with this error.
        let failure = aq_node_service::LaunchFailure {
            attempt: offer.offer.offered.offer.binding.attempt_id,
            stage: "preparation",
        };
        if let Some(helpers) = config.codex_helpers(&offer.offer.offered.offer.manifest) {
            let stage = "harness_bundle";
            let fetch = || codex_package(helpers);
            (aq_sandbox_archive::codex_runtime::ensure(helpers, fetch).await)
                .context(aq_node_service::LaunchFailure { stage, ..failure })?;
        }
        let maximum = crate::native::http::boot_ns()?
            .checked_add(
                offer
                    .offer
                    .offered
                    .reservation_ttl_ms
                    .checked_mul(1_000_000)
                    .context("native reservation overflow")?,
            )
            .context("native reservation overflow")?;
        let deadline = maximum.min(offer_deadline);
        let original = offer.offer.clone();
        let reserved = pipeline
            .reserve_with_workspaces(
                offer,
                config.runtime.clone(),
                deadline,
                *disk,
                workspace_required,
            )
            .await;
        #[cfg(test)]
        let reserved = match self.reserve_refusals.lock().unwrap().pop_front() {
            Some(error) => Err(error),
            None => reserved,
        };
        let id = reserved.map_err(|e| preparation_error(e, failure))?;
        let grant = prepare::Preparation {
            pipeline,
            inventory: producer,
            config,
        }
        .collect(&original, deadline, git.clone())
        .await
        .map_err(|e| preparation_error(e, failure))?;
        drop(in_flight);
        check_root(config, held)?;
        if let Some(h) = heartbeat {
            h.check()?;
        }
        let prepared_state = pipeline.snapshot().await?;
        ensure!(
            profile::TerminalProfile::for_execution(
                prepared_state
                    .attempts
                    .get(&id)
                    .context("native prepared attempt absent")?
            )? == config.negotiation.profile(),
            "native collected profile differs from explicit configuration"
        );
        pipeline.check_phase_execution(&grant).await?;
        // Never select/cancel this future on shutdown: the executor owns physical stop
        // and durable evidence. Its guardian enforces the original execution caps.
<<<<<<< HEAD
        executor.execute(pipeline.clone(), grant, shutdown).await?;
        if super::parking::parking_recorded(&config.state_dir, &original.offered.lifecycle_binding)
            .map_err(|error| super::ParkingHeld::new(id, error))?
        {
            return Ok(RunDisposition::AttemptParked);
        }
        check_completed(&config, &pipeline, id).await?;
        if let Some(h) = &heartbeat {
=======
        executor
            .execute(pipeline.clone(), grant, shutdown.clone())
            .await?;
        check_completed(config, pipeline, id).await?;
        // Spec 0022 §3: the stopped attempt no longer holds its harness bundle.
        #[cfg(feature = "provider_records")]
        if let Some(super::codex::ExecutorConfig::ClaudeDockerLocalResultLocal {
            settings, ..
        }) = &config.executor
        {
            settings.host.docker_local.harness_bundles.release(id);
        }
        if let Some(h) = heartbeat {
>>>>>>> refs/remotes/central/main
            h.check()?;
        }
        Ok(RunDisposition::AttemptStopped)
    }
}
/// The pinned Codex npm package the helpers come from, downloaded beside their directory.
async fn codex_package(helpers: &std::path::Path) -> Result<std::fs::File> {
    use tokio::io::AsyncWriteExt as _;
    const MAX_BYTES: usize = 512 << 20;
    let parent = helpers
        .parent()
        .context("Codex helper directory has no parent")?;
    let file = parent.join(format!(".codex-package-{}", Uuid::new_v4()));
    let url = aq_sandbox_archive::codex_runtime::package_url();
    let downloaded = async {
        let mut response = reqwest::get(&url).await?.error_for_status()?;
        let mut out = tokio::fs::File::create(&file).await?;
        let mut written = 0;
        while let Some(chunk) = response.chunk().await? {
            written += chunk.len();
            ensure!(
                written <= MAX_BYTES,
                "Codex package exceeds {MAX_BYTES} bytes"
            );
            out.write_all(&chunk).await?;
        }
        out.flush().await?;
        Ok(std::fs::File::open(&file)?)
    }
    .await
    .with_context(|| format!("download {url}"));
    let _ = std::fs::remove_file(&file);
    downloaded
}
async fn check_completed(config: &NativeConfig, pipeline: &InputPipeline, id: Uuid) -> Result<()> {
    let state = pipeline.snapshot().await?;
    let attempt = state
        .attempts
        .get(&id)
        .context("native executor returned without retained attempt history")?;
    let host = attempt
        .native_host
        .as_ref()
        .context("native executor returned without retained host history")?;
    ensure!(
        host.stopped.is_some(),
        "native executor returned without retained physical stop"
    );
    let attempt = &state.attempts[&id];
    let parking = super::parking::directory(&config.state_dir, id);
    if parking.join("suspension.json").try_exists()?
        && crate::hibernation::Suspender::verified_receipt(
            &parking,
            &attempt.reservation.offer.offered.lifecycle_binding,
        )?
    {
        return Ok(());
    }
    ensure!(
        config.negotiation.profile().complete(attempt)?,
        "native executor missing matching durable lifecycle acknowledgments"
    );
    if let Some(result) = attempt.result.as_ref() {
        ensure!(
            result.source.has_confirmed_retention(),
            "native executor returned without confirmed source retention receipt"
        );
        ensure!(
            result.receipt.is_some(),
            "native executor returned without recorded result receipt"
        );
    }
    Ok(())
}
fn open_scope(
    config: &NativeConfig,
    node_id: Uuid,
    node: &Option<NodeSlot>,
) -> Result<(std::fs::File, Journal)> {
    let held = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&config.state_dir)?;
    fs2::FileExt::try_lock_exclusive(&held).context("native state scope already owned")?;
    check_root(config, &held)?;
    let journal = if let Some((node, _)) = node {
        Journal::create_identity(
            &config.state_dir.join("journal"),
            aq_admission::transport::WorkerIdentity {
                node_id,
                boot_id: node.boot_id,
            },
            config.capacity.clone(),
        )?
    } else {
        open_journal(config, node_id)?
    };
    ensure!(
        !journal.recovery_required(),
        "native history cannot admit new work; use reconcile-native to report retained outcome"
    );
    Ok((held, journal))
}
mod polling;

// Only definite, typed stale-input refusals bypass the existing preparation failure.
fn preparation_error(
    error: anyhow::Error,
    failure: aq_node_service::LaunchFailure,
) -> anyhow::Error {
    if error
        .downcast_ref::<aq_node_service::native_transport::AdmissionRace>()
        .is_some()
    {
        error
    } else {
        error.context(failure)
    }
}

#[cfg(test)]
pub(crate) async fn test_dispatch<E: NativeExecutor>(
    config: NativeConfig,
    git: GitClient,
    pipeline: Arc<InputPipeline>,
    client: NativeClient,
    producer: ScopedPresenceProducer,
    executor: &mut E,
    refusals: Vec<anyhow::Error>,
) -> Result<RunDisposition> {
    let held = std::fs::File::open(&config.state_dir)?;
    let identity = pipeline.snapshot().await?.identity;
    let (_, shutdown) = watch::channel(false);
    Admission {
        disk: git.native_reservation_bytes()?,
        config,
        git,
        pipeline,
        client,
        producer,
        held,
        identity,
        shutdown,
        heartbeat: None,
        reserve_refusals: std::sync::Mutex::new(refusals.into()),
    }
    .dispatch(executor, None)
    .await
}
