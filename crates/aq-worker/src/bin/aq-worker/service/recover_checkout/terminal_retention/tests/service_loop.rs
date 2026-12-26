//! Exercise slot rotation with real Git and native poll requests. The backend
//! fixture supplies stopped history in place of a running Docker/guardian.
use super::*;
use crate::service::recover_checkout::detach;
use crate::service::{
    AttemptOutcome, Layout, RecoverOutcome, SlotBackend, SlotContext, Supervisor,
};
use aq_admission::{
    control::NativePollPage,
    startup::NativeOffer,
    transport::{Poll, WorkerIdentity},
};
use aq_node_git::test_support::{Central, config, git, remote};
use aq_node_service::{ControlSource, EnrollmentFile, GitChild, GitFactory, ServiceConfig};
use aq_protocol::{ControlResponse, DesiredState};
use aq_worker::{
    config::WorkerConfig,
    native::{
        http::NativeClient,
        journal::{Journal, RuntimeIdentity},
    },
};
use std::{collections::HashMap, sync::atomic::Ordering};
use tokio::sync::{Notify, watch};

mod managed;

#[derive(Default)]
struct Ledger(Mutex<HashMap<Uuid, Vec<Vec<u8>>>>);

async fn retain(
    State(ledger): State<Arc<Ledger>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Json<Value> {
    assert_eq!(
        headers["authorization"],
        format!("Bearer {}", node_credential())
    );
    let request: Request = serde_json::from_slice(&bytes).unwrap();
    let mut records = ledger.0.lock().unwrap();
    let recorded = records.entry(request.binding.attempt_id).or_default();
    assert!(recorded.iter().all(|original| original == bytes.as_ref()));
    recorded.push(bytes.to_vec());
    let mut receipt = fixture()["confirmed"]["receipt"].clone();
    receipt["operation_id"] = json!(request.operation_id);
    receipt["attempt_id"] = json!(request.binding.attempt_id);
    receipt["request_digest"] = json!(Digest::of(&bytes));
    receipt["stopped_receipt"] = json!(request.stopped_receipt);
    receipt["retention_identity"] = json!(request.retention);
    if let Retention::SourceExport { artifact_id, .. } = request.retention {
        receipt["retention"]["id"] = json!(format!("aq.source-export/{artifact_id}"));
    }
    Json(json!({"outcome":"confirmed", "receipt":receipt}))
}

fn offer(identity: &WorkerIdentity, attempt: Uuid, generation: u64, task: Uuid) -> NativeOffer {
    let f: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/aq-admission-0.1.7/artifacts/control.fixture.json"
    )))
    .unwrap();
    let mut native: NativeOffer = serde_json::from_value(f["native_offer"].clone()).unwrap();
    let offered = &mut native.offered;
    let session = SessionIdentity::Remote {
        node_id: identity.node_id,
        boot_id: identity.boot_id,
        attempt_id: attempt,
        session_id: attempt,
        assignment_generation: generation,
    };
    offered.offer.binding.attempt_id = attempt;
    offered.offer.binding.assignment_generation = generation;
    offered.offer.binding.session = session.clone();
    offered.offer.manifest.bindings.attempt_id = attempt;
    offered.offer.manifest.bindings.assignment_generation = generation;
    offered.offer.manifest.bindings.task_id = task;
    offered.offer.manifest.bindings.session = session;
    offered.offer.binding.launch_manifest_digest =
        aq_session_protocol::canonical_digest(&offered.offer.manifest).unwrap();
    offered.lifecycle_binding = aq_admission::transport::lifecycle_binding(&offered.offer).unwrap();
    native
}

struct PeerState {
    task: Uuid,
    next: Uuid,
    generation: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cut {
    HelperStop,
    BeforePoll,
    None,
}

struct Backend {
    launch: LaunchBinding,
    task_id: Uuid,
    git: aq_node_git::Node,
    progress: Arc<Notify>,
    cut: Cut,
    reserved: Mutex<Option<LaunchBinding>>,
    managed: Option<managed::Fixture>,
}

#[async_trait::async_trait]
impl SlotBackend for Backend {
    async fn recover(&self, ctx: SlotContext) -> Result<RecoverOutcome> {
        if let Some(managed) = &self.managed {
            return managed.recover(&ctx, &self.launch).await;
        }
        let attempt = self.launch.attempt_id;
        let primary = ctx
            .state_dir
            .join("git/worktrees")
            .join(attempt.to_string());
        if detach::pending(&ctx.state_dir)?.is_none() {
            let refused = self
                .git
                .finish(primary.clone(), "stopped edits".into())
                .await
                .unwrap_err();
            let refusal = refused
                .downcast_ref::<aq_node_git::PublicationRefused>()
                .unwrap();
            assert_eq!(refusal.attempt, attempt);
            assert_eq!(refusal.target, format!("refs/heads/aq/{}", self.task_id));
        }
        let held = lock(&ctx.state_dir);
        detach::fence(&ctx.state_dir, &held, &self.launch)?;
        let mut identity = identity();
        identity.request.binding = self.launch.clone();
        identity.request.stopped_receipt.id =
            aq_admission::Text::new(format!("aq.native-stopped/{attempt}"))?;
        let worker = WorkerConfig::load(&ctx.enrollment)?;
        let generation = detach::retain(
            &ctx.state_dir,
            &held,
            identity,
            &link(&worker.server_url),
            &self.git,
            primary,
            (Uuid::from_u128(7), self.task_id),
        )
        .await?;
        Ok(RecoverOutcome::TerminalRetained {
            attempt,
            generation,
            managed: None,
        })
    }

    async fn ready(&self, _: Uuid) {
        if self.cut == Cut::BeforePoll {
            self.progress.notify_one();
            std::future::pending::<()>().await;
        }
    }

    async fn run_attempt(
        &self,
        ctx: SlotContext,
        _: watch::Receiver<bool>,
        _: watch::Receiver<bool>,
    ) -> Result<AttemptOutcome> {
        let worker = WorkerConfig::load(&ctx.enrollment)?;
        let identity = WorkerIdentity {
            node_id: ctx.node_id,
            boot_id: Uuid::new_v4(),
        };
        let capacity = limits();
        let mut polled = NativeClient::from_config(&worker)?
            .for_node_slot(ctx.slot, 1)
            .poll(&Poll {
                schema_version: 1,
                operation_id: Uuid::new_v4(),
                identity: identity.clone(),
                inventory_sequence: 1,
                available: aq_admission::Resources {
                    slots: capacity.slots,
                    memory_bytes: capacity.memory_bytes,
                    cpu_millis: capacity.cpu_millis,
                    disk_bytes: capacity.disk_bytes,
                },
                limit: 1,
                after_offer: None,
            })
            .await?;
        let offered = polled
            .page
            .offers
            .pop()
            .context("subsequent offer missing")?;
        let binding = offered.offered.offer.binding.clone();
        let runtime = RuntimeIdentity {
            runtime: offered.offered.offer.manifest.harness.adapter.clone(),
            qualification: offered.offered.offer.manifest.harness.adapter.clone(),
        };
        let mut journal =
            Journal::create_identity(&ctx.state_dir.join("journal"), identity, limits())?;
        journal.reserve(offered, runtime, polled.offer_deadlines_ns[0], 1)?;
        let reserved = &journal.state().attempts[&binding.attempt_id];
        assert!(Identity::from_attempt(reserved, ctx.node_id, &"a".repeat(40)).is_err());
        *self.reserved.lock().unwrap() = Some(binding);
        self.progress.notify_one();
        Ok(AttemptOutcome::ShutdownBeforeAdmission)
    }

    fn retained_attempts(&self, ctx: &SlotContext) -> Result<Vec<Uuid>> {
        if ctx.state_dir.join("journal").exists() {
            let journal = Journal::open(&ctx.state_dir.join("journal"), ctx.node_id, limits())?;
            return Ok(journal.state().attempts.keys().copied().collect());
        }
        Ok(vec![])
    }

    async fn release_claimed(&self, ctx: SlotContext) -> Result<usize> {
        assert!(
            !ctx.state_dir.join("stopped").exists(),
            "terminal recovery tried to release its sandbox"
        );
        Ok(0)
    }
}

fn limits() -> aq_worker::native::journal::Limits {
    aq_worker::native::journal::Limits {
        slots: 1,
        memory_bytes: 1 << 40,
        cpu_millis: 100_000,
        disk_bytes: 1 << 40,
    }
}

struct Control;

#[async_trait::async_trait]
impl ControlSource for Control {
    async fn control(&self) -> Result<ControlResponse> {
        Ok(ControlResponse {
            schema_version: 1,
            machine_key: "desk".into(),
            desired: DesiredState::Running,
            generation: 1,
            handoff: vec![],
            qualification: None,
            slots: None,
            limits: None,
            harnesses: None,
        })
    }

    async fn decline(&self, _: u32, _: &aq_protocol::WorkerDecline) -> Result<()> {
        Ok(())
    }
}

struct Helper(Cut, Arc<Notify>, Option<aq_node_service::AqGitConfig>);
struct StartedHelper(Cut, Arc<Notify>, Option<aq_node_service::AqGit>);

#[async_trait::async_trait]
impl GitFactory for Helper {
    async fn start(&self, state: &Path, socket: &Path) -> Result<Box<dyn GitChild>> {
        let helper = if let Some(config) = &self.2 {
            Some(aq_node_service::AqGit::start(config, state, socket).await?)
        } else {
            None
        };
        Ok(Box::new(StartedHelper(self.0, self.1.clone(), helper)))
    }
}

#[async_trait::async_trait]
impl GitChild for StartedHelper {
    async fn stop(self: Box<Self>) -> Result<()> {
        if let Some(helper) = self.2 {
            helper.stop().await?;
        }
        if self.0 == Cut::HelperStop {
            self.1.notify_one();
            anyhow::bail!("simulated helper stop failure after confirmation");
        }
        Ok(())
    }
}

async fn run(
    layout: &Layout,
    central: &Central,
    launch: LaunchBinding,
    task_id: Uuid,
    cut: Cut,
    managed: Option<managed::Fixture>,
) -> Option<LaunchBinding> {
    let cfg = ServiceConfig {
        schema_version: 1,
        profile: "t".into(),
        machine_key: "desk".into(),
        nodes: 1,
        native_template: "/unused".into(),
        state_root: layout.state_root.clone(),
        runtime_root: Some(layout.runtime_root.clone()),
        aq_git: aq_node_service::AqGitConfig {
            binary: "/unused".into(),
            git_executable: "/usr/bin/git".into(),
        },
        manual: None,
        shutdown_grace_ms: 1000,
        retry: Default::default(),
        kept: Default::default(),
        observations: Default::default(),
        #[cfg(feature = "project_environments")]
        environments: Default::default(),
    };
    let progress = Arc::new(Notify::new());
    let backend = Arc::new(Backend {
        launch,
        task_id,
        git: config(&layout.state_root).node(remote(central)),
        progress: progress.clone(),
        cut,
        reserved: Mutex::new(None),
        managed,
    });
    let sup = Supervisor::new(
        cfg,
        layout.clone(),
        backend.clone(),
        Arc::new(Control),
        Arc::new(Helper(
            cut,
            progress.clone(),
            backend
                .managed
                .as_ref()
                .map(|fixture| fixture.config.clone()),
        )),
    );
    let (stop, signal) = watch::channel(false);
    // All progress producers use notify_one, which stores a permit even if
    // this future has not been polled yet. Create it before starting the service.
    let progressed = progress.notified();
    let service = tokio::spawn(sup.run(signal));
    // Real Git and polling can be slow under CI load; this is only a hang guard.
    tokio::time::timeout(std::time::Duration::from_secs(60), progressed)
        .await
        .expect("terminal-retention service did not report progress within 60 seconds");
    stop.send_replace(true);
    service.await.unwrap().unwrap();
    backend.reserved.lock().unwrap().take()
}

fn polling_peer(ledger: Arc<Ledger>, next: Arc<Mutex<PeerState>>) -> Central {
    Central::start_with(
        Router::new()
            .route(
                "/v1/worker/profiled/terminal-retention",
                post({
                    let ledger = ledger.clone();
                    move |headers, bytes| retain(State(ledger.clone()), headers, bytes)
                }),
            )
            .route(
                "/v1/worker/profiled/poll",
                post(move |headers: HeaderMap, Json(poll): Json<Poll>| {
                    let next = next.lock().unwrap();
                    assert_eq!(headers[aq_admission::node_slots::SLOT_HEADER], "1");
                    let offered = offer(&poll.identity, next.next, next.generation, next.task);
                    let page = NativePollPage {
                        schema_version: 1,
                        operation_id: poll.operation_id,
                        identity: poll.identity,
                        server_time_ms: offered.offered.clock.server_time_ms,
                        offers: vec![offered],
                        cancellations: vec![],
                        next_after: None,
                    };
                    async move { Json(json!({"kind":"poll", "body":page})) }
                }),
            ),
    )
}

#[test]
fn terminal_retention_service_loop_reuses_the_slot_and_keeps_both_generations() {
    let ledger = Arc::new(Ledger::default());
    let state = Arc::new(Mutex::new(PeerState {
        task: identity().task_id,
        next: Uuid::new_v4(),
        generation: 2,
    }));
    let central = polling_peer(ledger.clone(), state.clone());
    let dir = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let layout = Layout {
        node: Some(1),
        config_dir: dir.path().join("cfg"),
        state_root: dir.path().join("state"),
        runtime_root: dir.path().join("run"),
    };
    let first = identity();
    let task = first.task_id;
    EnrollmentFile {
        server_url: central.url.clone(),
        node_id: first.request.node_id().unwrap(),
        credential: node_credential(),
        cf_client_id: None,
        cf_client_secret: None,
    }
    .save(&layout.slot_enrollment(1))
    .unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let git_node = config(&layout.state_root).node(remote(&central));
        let grant = central.grant(&task.to_string(), None);
        let mut launch = first.request.binding;
        let mut kept = Vec::new();
        for generation in 1..=2u64 {
            // The second launch repairs a different task's leased PR branch.
            // Its confirmed retention receipt must still name the assigned task.
            let (task, grant) = if generation == 1 {
                (task, grant.clone())
            } else {
                let original = Uuid::new_v4();
                let mut repair = central.grant(&original.to_string(), None);
                repair.lease =
                    Some(central.commit(&repair.task_ref, &repair.base, "pr.txt", "original"));
                repair.update_from_main = true;
                (original, repair)
            };
            let current = layout.fresh_current(1).unwrap();
            let attempt = launch.attempt_id;
            let relative = Path::new("git/worktrees").join(attempt.to_string());
            let checkout = current.join(&relative);
            central.refuse.store(false, Ordering::SeqCst);
            git_node
                .start(attempt, checkout.clone(), grant.clone())
                .await
                .unwrap();
            let work = format!("work of generation {generation}");
            fs::write(checkout.join("a.txt"), &work).unwrap();
            let journal = Path::new("journal/stopped");
            write_private(&current.join(journal), attempt.as_bytes()).unwrap();
            let result = Path::new("result")
                .join(attempt.to_string())
                .join("submission");
            write_private(&current.join(&result), work.as_bytes()).unwrap();
            write_private(&current.join("stopped"), attempt.as_bytes()).unwrap();
            central.refuse.store(generation == 1, Ordering::SeqCst);
            central.refuse_push.store(generation == 2, Ordering::SeqCst);
            let target = layout.terminal_custody(1, attempt, generation);
            if generation == 1 {
                assert!(
                    run(
                        &layout,
                        &central,
                        launch.clone(),
                        task,
                        Cut::HelperStop,
                        None
                    )
                    .await
                    .is_none()
                );
                assert!(current.exists() && !target.exists());
                assert!(path(&current, attempt, "receipt").exists());
                assert!(
                    layout
                        .held_reason(1)
                        .unwrap()
                        .contains("terminal_detach_failed")
                );
            }
            assert!(
                run(
                    &layout,
                    &central,
                    launch.clone(),
                    task,
                    Cut::BeforePoll,
                    None
                )
                .await
                .is_none()
            );
            assert!(target.is_dir() && !current.exists());
            assert_eq!(central.head(&grant.task_ref), grant.lease);
            assert_eq!(detach::pending(&target).unwrap(), Some(launch.clone()));
            let received = ledger.0.lock().unwrap()[&attempt].clone();
            assert_eq!(received.len(), 1);
            assert_eq!(
                fs::read(path(&target, attempt, "request")).unwrap(),
                received[0]
            );
            let next = run(&layout, &central, launch, task, Cut::None, None)
                .await
                .unwrap();
            {
                let mut state = state.lock().unwrap();
                assert_eq!(next.attempt_id, state.next);
                assert_eq!(next.assignment_generation, state.generation);
                state.next = Uuid::new_v4();
                state.generation += 1;
            }
            launch = next;
            kept.push((target, relative, result, attempt, work));
            git(
                &layout
                    .state_root
                    .join("repositories")
                    .join(format!("{}.git", grant.repository_id)),
                &["worktree", "prune", "--expire", "now"],
            );
            for (target, relative, result, attempt, work) in &kept {
                assert_eq!(fs::read(target.join(journal)).unwrap(), attempt.as_bytes());
                assert_eq!(fs::read(target.join(result)).unwrap(), work.as_bytes());
                let checkout = target.join(relative);
                assert_eq!(git(&checkout, &["show", "HEAD:a.txt"]), *work);
                assert!(git(&checkout, &["status", "--porcelain"]).is_empty());
            }
        }
        assert!(central.head(&grant.task_ref).is_none());
        assert_eq!(ledger.0.lock().unwrap().len(), 2);
    });
}
