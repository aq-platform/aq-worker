//! R13: worker service restarts under an agent that still runs. The session host is the only
//! stand-in (`running`): the journal, the result channel, the agent channel and its socket, the
//! worktree and its pushes are the real ones; the server and the sandbox daemon are loopbacks.
use super::recovery_final_message::{docker_executor, issue};
use super::*;
use crate::backend::Ownership;
use crate::native::runner::readoption::{LiveHost, ask, keep_alive, live_host, serve_agent};
use aq_agent_client::completion::{ResultClient, storage::ChannelStorage};
use aq_sandbox_archive::{docker_engine::sandbox_labels as labels, staging, tar};
use axum::http::Uri;
use serde_json::json;
use std::{future::pending, sync::atomic::AtomicBool, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CONTAINER: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const RETRY: Duration = Duration::from_millis(10);

async fn refuse(Json(request): Json<Value>) -> Json<Value> {
    let asked = &request["body"];
    Json(json!({"kind":"readoption_response","body":{
        "schema_version":1,"operation_id":asked["operation_id"],
        "previous":asked["previous"],"current":asked["current"],
        "results":[{"kind":"refused","sandbox_id":asked["sandboxes"][0]["sandbox_id"],
            "code":"no_current_grant"}],
    }}))
}

/// The sandbox daemon: one sandbox, listed while `up` (as exited once `exited`), whose
/// `/aq/work` holds the agent's file.
fn daemon(owner: Ownership, up: Arc<AtomicBool>, exited: Arc<AtomicBool>) -> Router {
    let name = owner.deterministic_name();
    let labels = json!({
        (labels::LABEL_MANAGED_BY):labels::MANAGED_BY,(labels::LABEL_BACKEND):labels::BACKEND,
        (labels::LABEL_NODE):owner.node_id,(labels::LABEL_BOOT):owner.boot_id,
        (labels::LABEL_ATTEMPT):owner.attempt_id,(labels::LABEL_DEADLINE):"1",
        (labels::LABEL_DIGEST):format!("sha256:{}", "5".repeat(64)),
        (labels::LABEL_REQUEST):"6".repeat(64),
    });
    Router::new().fallback(move |uri: Uri| {
        let (path, up) = (uri.path().to_owned(), up.load(Ordering::SeqCst));
        let (name, labels) = (name.clone(), labels.clone());
        let status = match exited.load(Ordering::SeqCst) {
            true => "exited",
            false => "running",
        };
        async move {
            let container = format!("/containers/{name}");
            if path.ends_with("/info") {
                Json(json!({"SecurityOptions":["name=rootless"],"CgroupDriver":"systemd","CgroupVersion":"2"}))
                    .into_response()
            } else if path.ends_with("/containers/json") {
                let running = json!({"Names":[format!("/{name}")],"State":status,"Labels":labels});
                Json(if up { json!([running]) } else { json!([]) }).into_response()
            } else if path.ends_with("/volumes") {
                Json(json!({"Volumes":[]})).into_response()
            } else if path.ends_with(&format!("{container}/json")) {
                Json(json!({"Id":CONTAINER,"State":{"Status":status,"Running":status == "running"},"Config":{"Labels":labels}}))
                    .into_response()
            } else if path.ends_with(&format!("{container}/archive")) {
                let file = |path: &str, text: &str| tar::TreeEntry::File {
                    path: path.into(),
                    mode: 0o644,
                    data: text.into(),
                };
                let work = [file("a.txt", "one\n"), file("agent.txt", "agent work\n")];
                tar::tree_archive("work", &work).unwrap().into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
    })
}

struct Scenario {
    slot: WorktreeSlot,
    channel: PathBuf,
    result: PathBuf,
    driver: PathBuf,
    sandbox_up: Arc<AtomicBool>,
    sandbox_exited: Arc<AtomicBool>,
    daemon: tokio::task::JoinHandle<()>,
    /// The host as it stands in the journal once recovery has stopped it.
    stopped: crate::native::journal::launch::NativeHostHistory,
}

/// One attempt whose worker stopped while its host ran.
async fn restarted() -> Scenario {
    let routes = Router::new()
        .route("/v2/worker/agent-session", post(issue))
        .route("/v2/worker/readopt", post(refuse));
    let mut slot = WorktreeSlot::with_routes(routes).await;
    // NodeIssuer requires a node credential of at least sixteen bytes.
    slot.worker.credential = "synthetic-node-credential".into();
    let host_root = slot._dir.path().join("host");
    std::fs::create_dir_all(host_root.join("channels")).unwrap();

    let mut attempt = slot.build_attempt(false);
    let deadline = crate::native::http::boot_ns().unwrap() + 600_000_000_000;
    let kernel = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let h = attempt.result.as_mut().unwrap();
    slot.central.lock().unwrap().stopped_receipt =
        Some(h.stop.take().unwrap().stopped_receipt.clone());
    (h.claim, h.intake_closed) = (None, false);
    h.scope.kernel_boot_id = kernel.trim().parse().unwrap();
    (
        h.scope.original_deadline_ns,
        h.scope.original_hard_deadline_ns,
    ) = (deadline, deadline);
    let storage = ChannelStorage::create(&h.scope.root, &h.scope.workspace.path).unwrap();
    let presence = h.scope.presence().unwrap();
    storage.publish(&h.scope.binding, &presence).unwrap();
    let crate::native::result::history::StorageStage::Ready { pins, .. } = &mut h.scope.storage
    else {
        panic!("fixture storage is ready");
    };
    *pins = storage.pins().clone();
    drop(storage);
    let (result, workspace) = (h.scope.root.clone(), h.scope.workspace.path.clone());

    let host = attempt.native_host.as_mut().unwrap();
    host.intent.host_root = host_root.clone();
    (host.intent.deadline_ns, host.intent.hard_deadline_ns) = (deadline, deadline);
    host.guardian = Some(host.stopped.as_ref().unwrap().observation.guardian.clone());
    let stopped = host.clone();
    host.stopped = None;
    host.terminal.as_mut().unwrap().stopped = None;
    let driver = crate::native::launch::claude_driver_dir(&host_root, stopped.intent.launch_id);
    std::fs::create_dir_all(&driver).unwrap();

    let mut journal = Journal::create(
        &slot.config.state_dir.join("journal"),
        slot.worker.node_id,
        slot.config.capacity.clone(),
    )
    .unwrap();
    let boot_id = journal.state().identity.boot_id;
    journal
        .insert_synthetic(10, vec![(slot.id, attempt)])
        .unwrap();

    let owner = Ownership {
        node_id: slot.worker.node_id,
        boot_id,
        attempt_id: stopped.intent.binding.attempt_id,
    };
    let sandbox = crate::backend::SandboxIdentity {
        kind: crate::backend::BackendKind::DockerLocal,
        backend_id: owner.deterministic_name(),
        owner: owner.clone(),
    };
    staging::record(&workspace, &sandbox, CONTAINER, staging::Phase::Started).unwrap();
    let socket = slot._dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    slot.config.executor = Some(docker_executor(&slot.config, &socket, &host_root));
    let sandbox_up = Arc::new(AtomicBool::new(true));
    let sandbox_exited = Arc::new(AtomicBool::new(false));
    let app = daemon(owner, sandbox_up.clone(), sandbox_exited.clone());
    Scenario {
        channel: host_root
            .join("channels")
            .join(stopped.intent.binding.attempt_id.to_string()),
        daemon: tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        slot,
        result,
        driver,
        sandbox_up,
        sandbox_exited,
        stopped,
    }
}

impl Scenario {
    /// What a new service start finds.
    fn live(&self) -> LiveHost {
        let (config, node) = (&self.slot.config, self.slot.worker.node_id);
        live_host(config, node, self.slot.id, Uuid::new_v4())
            .unwrap()
            .expect("the running host is re-adopted")
    }
    /// The agent's `aq` command, repeated until its channel is open: the recorded commit.
    async fn record_commit(&self) -> String {
        let body = r#"{"message":"agent commit"}"#;
        let request = format!(
            "POST /v1/agent/workspace/commits HTTP/1.1\r\nHost: aq\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        loop {
            let Ok(mut stream) =
                tokio::net::UnixStream::connect(self.channel.join("aq.sock")).await
            else {
                tokio::time::sleep(RETRY).await;
                continue;
            };
            let mut answer = String::new();
            stream.write_all(request.as_bytes()).await.unwrap();
            stream.read_to_string(&mut answer).await.unwrap();
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            let (_, body) = answer.split_once("\r\n\r\n").unwrap();
            let body: Value = serde_json::from_str(body).unwrap();
            return body["commit"].as_str().unwrap().to_owned();
        }
    }
    /// The driver's claim, as the driver makes it.
    async fn submit(&self) -> Value {
        let root = self.result.clone();
        tokio::task::spawn_blocking(move || {
            let input = local::SubmissionInput {
                schema_version: 1,
                conclusion: local::Conclusion::new("Outcome: done; Changes: agent.txt").unwrap(),
            };
            ResultClient::open(&root)
                .unwrap()
                .submit(input)
                .unwrap()
                .value
        })
        .await
        .unwrap()
    }
    fn head(&self) -> String {
        aq_node_git::test_support::git(&self.slot.worktree, &["rev-parse", "HEAD"])
    }
    async fn end(self) {
        self.daemon.abort();
        self.slot.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_readopted_agent_records_a_commit_and_reports_one_result_across_two_restarts() {
    let s = restarted().await;
    let (worker, config) = (&s.slot.worker, &s.slot.config);

    let live = s.live();
    let commit = tokio::select! {
        _ = serve_agent(worker, config, &live, || true, pending()) => panic!("a running agent was left"),
        commit = s.record_commit() => commit,
    };
    assert_ne!(commit, s.slot.grant.base);
    assert_eq!(s.head(), commit);
    // The service stopped again: the sandbox still has this directory mounted.
    assert!(s.channel.is_dir());
    assert!(s.slot.history().claim.is_none());

    // The driver copies the sandbox's work back and records its exit before it claims.
    std::fs::write(s.slot.worktree.join("agent.txt"), "agent work\n").unwrap();
    std::fs::write(s.driver.join("exit.json"), r#"{"success":true}"#).unwrap();
    let live = s.live();
    let agent = async {
        assert_eq!(s.record_commit().await, commit, "nothing new to record");
        s.submit().await
    };
    let (readopted, claimed) = tokio::join!(
        serve_agent(worker, config, &live, || true, pending()),
        agent
    );
    assert_eq!(claimed["phase"]["kind"], "accepted", "{claimed}");
    assert!(!s.channel.exists(), "a finished agent's channel is removed");
    let claim = s.slot.history().claim.expect("claim journaled");

    // Recovery stops the host (its proof is the fixture's), then reports.
    s.sandbox_up.store(false, Ordering::SeqCst);
    let mut journal = Journal::open(
        &config.state_dir.join("journal"),
        worker.node_id,
        config.capacity.clone(),
    )
    .unwrap();
    let mut attempt = journal.state().attempts[&s.slot.id].clone();
    attempt.native_host = Some(s.stopped.clone());
    let revision = journal.state().revision;
    journal
        .insert_synthetic(revision, vec![(s.slot.id, attempt)])
        .unwrap();
    drop((journal, readopted));
    for _ in 0..2 {
        assert_eq!(
            s.slot.reconcile().await.unwrap(),
            ReconcileDisposition::ResultRecorded
        );
    }
    assert_eq!(s.slot.central.lock().unwrap().reports.len(), 1);
    s.slot.assert_retained_result(&commit, true, "Changes: ");
    let recorded = s.slot.history().claim.unwrap();
    assert_eq!(recorded.bytes, claim.bytes);
    s.end().await;
}

/// The server closed the attempt: the agent is let go at once, without a claim, for recovery
/// to stop its host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_answer_ends_a_readopted_agent() {
    let s = restarted().await;
    let (worker, config) = (&s.slot.worker, &s.slot.config);
    let live = s.live();
    let client = NativeClient::from_config(worker).unwrap();
    let answer = async || Ok(ask(&client, &live).await.expect("the server answered"));
    let kept = keep_alive(RETRY, || true, || {}, answer);
    serve_agent(worker, config, &live, || true, kept).await;
    assert!(s.slot.history().claim.is_none());
    s.end().await;
}

/// R15: the machine rebooted under a running agent. Its guardian is gone and its sandbox is
/// stopped, still holding the agent's work. Before the lost release, that work is copied back,
/// committed and pushed to the attempt's task branch; a later pass has nothing more to push.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebooted_attempts_sandbox_work_reaches_its_task_branch() {
    use crate::native::runner::{LostWork, push_lost_work};
    let s = restarted().await;
    s.sandbox_exited.store(true, Ordering::SeqCst);
    let (worker, config) = (&s.slot.worker, &s.slot.config);
    let central = s.slot.git_central.as_ref().unwrap();
    let task_ref = &s.slot.grant.task_ref;
    assert_eq!(central.head(task_ref), None, "nothing was pushed before");

    let pushed = push_lost_work(worker, config, s.slot.id).await.unwrap();
    let LostWork::Pushed {
        commit,
        copied: true,
    } = &pushed
    else {
        panic!("{pushed:?}");
    };
    assert_eq!(central.head(task_ref).as_ref(), Some(commit));
    assert_eq!(&s.head(), commit);
    let git = aq_node_git::test_support::git;
    assert_eq!(
        git(&s.slot.worktree, &["show", "HEAD:agent.txt"]),
        "agent work"
    );

    let again = push_lost_work(worker, config, s.slot.id).await.unwrap();
    assert_eq!(again, LostWork::None);
    assert_eq!(central.head(task_ref).as_ref(), Some(commit));
    s.end().await;
}
