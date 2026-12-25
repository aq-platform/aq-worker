use super::machine_reporting::{machine_reporter, report_node};
use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use tokio::task::{JoinHandle, JoinSet};

#[cfg(feature = "provider_records")]
mod legacy_holds;
mod lost_attempts;

/// D2, proof (b): before any slot starts a process, check that the unit's cgroup holds only
/// this invocation; then a lost guardian older than this process is known dead. The proof is
/// named when such a slot is held (the stopped contract cannot carry it yet).
fn attest_prior_invocation() {
    let attested = aq_node_service::invocation::prior_invocation_gone().and_then(|gone| {
        if let Some((invocation, unit)) = &gone {
            let own = aq_session_host::ownership::process_evidence(std::process::id())?;
            aq_session_host::lost_guardian::attest_prior_invocation_gone(
                own.start_ticks,
                invocation.clone(),
                unit.clone(),
            )?;
        }
        Ok(gone)
    });
    match attested {
        Ok(Some((invocation, unit))) => tracing::info!(
            %invocation, %unit,
            "the unit's cgroup holds no process of a previous invocation"
        ),
        Ok(None) => tracing::info!(
            "not under systemd, or the unit's cgroup holds other processes: no teardown proof"
        ),
        Err(e) => tracing::warn!("previous invocation check: {e:#}"),
    }
}

fn watch_shutdown() -> (JoinHandle<()>, watch::Receiver<bool>) {
    let (tx, rx) = watch::channel(false);
    let watcher = tokio::spawn(async move {
        crate::shutdown_signal().await;
        let _ = tx.send(true);
    });
    (watcher, rx)
}
type NodeView = (u32, Layout, Arc<ServerLink>);
#[derive(Default)]
struct Nodes {
    manual_pause: BTreeMap<Uuid, watch::Receiver<bool>>,
    manual_pause_tx: BTreeMap<Uuid, watch::Sender<bool>>,
    native_active: BTreeMap<Uuid, Arc<AtomicUsize>>,
    sessions: BTreeMap<Uuid, Arc<NodeSession>>,
    views: Vec<NodeView>,
}
impl Nodes {
    fn load(layout: &Layout, config: &ServiceConfig) -> Result<Self> {
        let mut nodes = Self::default();
        let mut node_indices = layout.enrolled_nodes();
        for node in 1..=config.nodes {
            if !node_indices.contains(&node) {
                node_indices.push(node);
            }
        }
        for node in node_indices {
            nodes.register(node, layout.for_node(node), config.nodes)?;
        }
        nodes.restore_manual(&config.state_root);
        Ok(nodes)
    }
    fn register(&mut self, node: u32, view: Layout, active_nodes: u32) -> Result<()> {
        let enrollment = EnrollmentFile::load(&view.slot_enrollment(1))?;
        let id = enrollment.node_id;
        ensure!(
            !self.sessions.contains_key(&id),
            "two machine node entries share one node identity"
        );
        let (tx, rx) = watch::channel(false);
        self.manual_pause.insert(id, rx);
        self.manual_pause_tx.insert(id, tx);
        self.native_active
            .insert(id, Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let session = Arc::new(NodeSession::pending());
        if node > active_nodes {
            session.retire();
        }
        self.sessions.insert(id, session);
        self.views.push((
            node,
            view,
            Arc::new(ServerLink::from_enrollment(&enrollment)?),
        ));

        Ok(())
    }
    fn restore_manual(&self, state_root: &Path) {
        let Ok(entries) = std::fs::read_dir(state_root.join("manual-agents")) else {
            return;
        };
        for entry in entries.flatten() {
            if let Some((node, agent)) = active_agent(&entry.path())
                && let Some(session) = self.sessions.get(&node)
            {
                session.restore_manual(agent);
            }
        }
    }
    fn start_manual(
        &mut self,
        config: &ServiceConfig,
        layout: &Layout,
        rx: &watch::Receiver<bool>,
    ) -> Option<JoinHandle<Result<()>>> {
        config.manual.as_ref()?;
        Some(tokio::spawn(crate::manual::run(
            config.clone(),
            layout.clone(),
            rx.clone(),
            std::mem::take(&mut self.manual_pause_tx),
            self.native_active.clone(),
            self.sessions.clone(),
        )))
    }
    fn start_native(
        &mut self,
        config: &ServiceConfig,
        conversation_root: &Path,
    ) -> Result<(Arc<NativeSlotBackend>, Vec<ObservationNode>)> {
        let mut native_backend = NativeSlotBackend::new(config.native_template.clone());
        native_backend.source_recovery_pass_limit = config.retry.recovery_pass_limit - 1;
        native_backend.conversation_root = Some(conversation_root.to_owned());
        native_backend.manual_pause = std::mem::take(&mut self.manual_pause);
        native_backend.native_active = std::mem::take(&mut self.native_active);
        native_backend.transcript_bound = Some(aq_handoff_note::TranscriptBound {
            max_bytes: config.observations.transcript_max_bytes,
            max_files: config.observations.transcript_max_files,
        });
        // One observation service per node, for the life of this process (its boot).
        let mut enrolled = Vec::new();
        for (_, view, _) in &self.views {
            let worker = WorkerConfig::load(&view.slot_enrollment(1))?;
            let session = self.sessions[&worker.node_id].clone();
            enrolled.push((worker, session));
        }
        #[cfg(feature = "provider_records")]
        for (worker, _) in &enrolled {
            native_backend.bundles.insert(
                worker.node_id,
                aq_node_service::harness_bundles::NodeBundles::open(&config.state_root),
            );
        }
        let (observation_nodes, observations) = start_node_observations(config, enrolled);
        native_backend.observations = observations;
        #[cfg(feature = "project_environments")]
        {
            let held = self.sessions.keys().map(|node| (*node, Default::default()));
            native_backend.environments = held.collect();
        }
        native_backend.sessions = std::mem::take(&mut self.sessions);
        Ok((Arc::new(native_backend), observation_nodes))
    }
}

fn active_agent(entry: &Path) -> Option<(Uuid, Uuid)> {
    let bytes = std::fs::read(entry.join("state.json")).ok()?;
    let agent: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    match agent["status"].as_str() {
        Some("stopped") => return None,
        Some("failed") if agent["sandbox"].is_null() => return None,
        _ => {}
    }
    Some((
        agent["node_id"].as_str()?.parse().ok()?,
        agent["id"].as_str()?.parse().ok()?,
    ))
}

struct Supervisors<'a> {
    config: &'a ServiceConfig,
    conversations: PathBuf,
    shutdown: watch::Receiver<bool>,
    backend: Arc<NativeSlotBackend>,
    git: Arc<AqGitFactory>,
    tasks: JoinSet<Result<()>>,
    samples: watch::Receiver<Option<aq_machine_load::MachineReport>>,
}
impl Supervisors<'_> {
    fn spawn(&mut self, (node, view, node_link): NodeView) -> Result<()> {
        let control = Arc::new(MachineLink::new(node_link.clone(), &view, 1));
        let (node_stop, node_rx) = watch::channel(false);
        let mut machine_stop = self.shutdown.clone();
        let forward = node_stop.clone();
        let forwarding = tokio::spawn(async move {
            let _ = machine_stop.wait_for(|v| *v).await;
            forward.send_replace(true);
        });
        let worker = WorkerConfig::load(&view.slot_enrollment(1))?;
        let session = self.backend.sessions[&worker.node_id].clone();
        let history = session.recovery_slots.clone();
        let losses = tokio::spawn(lost_attempts::run(
            worker.node_id,
            view.clone(),
            self.backend.clone(),
            node_link.clone(),
            node_rx.clone(),
        ));
        let reporting = tokio::spawn(report_node(
            worker.node_id,
            node == 1,
            view.clone(),
            disk::Reporting {
                config: self.backend.load_native_config(worker.node_id).ok(),
                policy: self.config.kept.clone(),
            },
            session,
            node_link.clone(),
            self.samples.clone(),
        ));
        let supervisor_rx = node_rx.clone();
        let conversations = tokio::spawn(upload_attempt_conversations(
            self.conversations.join(worker.node_id.to_string()),
            node_link,
            node_rx.clone(),
        ));
        #[cfg(feature = "project_environments")]
        let environments = tokio::spawn(hold_environments(
            worker.clone(),
            self.config.clone(),
            self.backend.environments[&worker.node_id].clone(),
            node_rx.clone(),
        ));
        #[cfg(feature = "project_environments")]
        let qualifications = tokio::spawn(qualify_node(
            worker.clone(),
            self.config.clone(),
            self.backend.clone(),
            node_rx.clone(),
        ));
        let repositories = tokio::spawn(hold_repositories(
            worker.clone(),
            self.backend.clone(),
            node_rx.clone(),
        ));
        #[cfg(feature = "provider_records")]
        let bundles = self.backend.bundles[&worker.node_id].clone();
        let heartbeat = tokio::spawn(node_heartbeat(worker.clone(), node_stop, node_rx.clone()));
        let presence = tokio::spawn(super::node_presence(worker, self.backend.clone(), node_rx));
        let sup = Supervisor::new(
            self.config.clone(),
            view,
            self.backend.clone(),
            control,
            self.git.clone(),
        )
        .with_slot_history(history)
        .retiring(node > self.config.nodes);
        #[cfg(feature = "provider_records")]
        let sup = sup.with_harness_bundles(bundles);
        // Each node is isolated; a refused sibling never stops this supervisor.
        self.tasks.spawn(async move {
            // heartbeat sends stop on fatal refusal; machine stop is forwarded above.
            let result = sup.run(supervisor_rx).await;
            forwarding.abort();
            heartbeat.abort();
            presence.abort();
            reporting.abort();
            losses.abort();
            conversations.abort();
            repositories.abort();
            #[cfg(feature = "project_environments")]
            environments.abort();
            #[cfg(feature = "project_environments")]
            qualifications.abort();
            result
        });
        Ok(())
    }
    async fn finish(mut self) -> Result<()> {
        let mut result = Ok(());
        while let Some(outcome) = self.tasks.join_next().await {
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::error!("node stopped: {e:#}");
                    result = Err(e);
                }
                Err(e) => {
                    result = Err(e.into());
                }
            }
        }
        result
    }
}
/// Ticket a4d9e40d: keeps the repository of every project routable to the node ready in the
/// node's git (`aq_node_git::seed`), so no attempt waits for a first fetch. A seed starts and
/// runs only while no attempt of the machine runs (its slots share the repositories), and
/// stops at once when one starts or the node stops.
async fn hold_repositories(
    worker: WorkerConfig,
    backend: Arc<NativeSlotBackend>,
    mut stop: watch::Receiver<bool>,
) {
    let node = worker.node_id;
    let config = match backend.load_native_config(node) {
        Ok(native) => native.node_git,
        Err(e) => return tracing::error!(%node, "repositories not seeded: {e:#}"),
    };
    let Some(config) = config else {
        return;
    };
    let cf = (worker.cf_client_id.as_deref()).zip(worker.cf_client_secret.as_deref());
    let git = config.node(aq_node_git::Remote::new(
        &worker.server_url,
        &worker.credential,
        cf,
    ));
    let stopped = stop.clone();
    let idle: aq_node_git::seed::Idle =
        Arc::new(move || !*stopped.borrow() && aq_node_git::seed::attempts() == 0);
    loop {
        let round = match git.seed_round(idle.clone()).await {
            Ok(round) => round,
            Err(e) => {
                tracing::warn!(%node, "repository seed round failed: {e:#}");
                None
            }
        };
        for (repository, e) in round.iter().flat_map(|r| &r.failed) {
            tracing::warn!(%node, %repository, "repository seed failed: {e}");
        }
        for repository in round.iter().flat_map(|r| &r.seeded) {
            tracing::info!(%node, %repository, "repository ready");
        }
        for repository in round.iter().flat_map(|r| &r.removed) {
            tracing::info!(%node, %repository, "repository removed after retention");
        }
        tokio::select! {
            _ = tokio::time::sleep(git.next_round(round.as_ref())) => {}
            _ = stop.wait_for(|v| *v) => return,
        }
    }
}
async fn stop_manual(manual: Option<JoinHandle<Result<()>>>) {
    if let Some(manual) = manual {
        match manual.await {
            Ok(Ok(())) => {}
            _ => tracing::error!(
                "manual session supervisor stopped with an error; sandboxes retain their expiring watchdog"
            ),
        }
    }
}
/// `aq-worker run --service-config`: supervise every slot until SIGTERM or ctrl-c.
pub(crate) async fn run_service(service_config: &Path) -> Result<()> {
    let config = ServiceConfig::load(service_config)?;
    let config_dir = service_config
        .parent()
        .context("service config has no directory")?;
    let layout = Layout::for_service(config_dir, &config);
    // Every socket lives under the runtime root (D1): create and check it before any slot.
    layout.prepare_runtime()?;
    attest_prior_invocation();
    let (sample_tx, samples) = watch::channel(None);
    let (watcher, rx) = watch_shutdown();
    let machine = machine_reporter(&layout, sample_tx, rx.clone());
    tracing::info!(profile = %config.profile, machine = %config.machine_key, nodes = config.nodes,
        runtime = %layout.runtime_root.display(), "worker service starting");
    let mut nodes = Nodes::load(&layout, &config)?;
    #[cfg(feature = "provider_records")]
    legacy_holds::prune(&config, &nodes.views).await;
    let manual = nodes.start_manual(&config, &layout, &rx);
    let conversations = config.state_root.join("attempt-conversations");
    let (backend, observations) = nodes.start_native(&config, &conversations)?;
    let mut supervisors = Supervisors {
        config: &config,
        conversations,
        shutdown: rx,
        backend,
        git: Arc::new(AqGitFactory(config.aq_git.clone())),
        tasks: JoinSet::new(),
        samples,
    };
    for node in nodes.views {
        supervisors.spawn(node)?;
    }
    let result = supervisors.finish().await;
    stop_manual(manual).await;
    stop_observations(observations);
    watcher.abort();
    if let Some(machine) = machine {
        machine.abort();
    }
    result
}
