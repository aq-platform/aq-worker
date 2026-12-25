//! Recovery regression using APIs that also exist on pre-fix main 4ac1f5f2.
//! Source custody is seeded before recovery so a missing comment cannot be
//! mistaken for a failure of the separate source-retention change.
use super::*;
use aq_handoff_note::final_message::{MAX_COMMENT_BYTES, comment_body, comment_operation};
use axum::http::Uri;
use serde_json::json;

#[derive(Default)]
struct Comments {
    requests: Vec<Value>,
    stored: BTreeMap<String, Value>,
}

pub(super) async fn issue(Json(request): Json<Value>) -> Json<Value> {
    Json(json!({
        "api_version": 1,
        "token": format!("{}{}", aq_agent_channel::CREDENTIAL_PREFIX, "Z".repeat(64)),
        "context": {"credential": {
            "version": (request["expected_credential_version"].as_u64().unwrap() + 1).to_string(),
            "expires_at": (chrono::Utc::now() + chrono::Duration::minutes(5)).to_rfc3339(),
        }},
    }))
}

async fn comment(
    State(comments): State<Arc<Mutex<Comments>>>,
    Json(body): Json<Value>,
) -> StatusCode {
    let mut comments = comments.lock().unwrap();
    comments.requests.push(body.clone());
    comments
        .stored
        .entry(body["operation_id"].as_str().unwrap().to_owned())
        .or_insert(body);
    StatusCode::OK
}

async fn empty_daemon(uri: Uri) -> Json<Value> {
    if uri.path().ends_with("/info") {
        Json(
            json!({"SecurityOptions": ["name=rootless"], "CgroupDriver": "systemd", "CgroupVersion": "2"}),
        )
    } else if uri.path().ends_with("/volumes") {
        Json(json!({"Volumes": []}))
    } else {
        assert!(uri.path().ends_with("/containers/json"), "{uri}");
        Json(json!([]))
    }
}

/// A docker-local executor whose sandbox daemon listens on `socket`.
pub(super) fn docker_executor(
    config: &NativeConfig,
    socket: &FsPath,
    host_root: &FsPath,
) -> ExecutorConfig {
    let reference = serde_json::to_value(&config.renderer).unwrap();
    let pinned = json!({"artifact":reference,"path":config.adapter_manifest});
    let template = format!("sha256:{}", "5".repeat(64));
    serde_json::from_value(json!({
        "kind":"claude-docker-local-result-local-v1",
        "composite_definition":config.adapter_manifest,
        "settings":{
            "environment":reference,
            "host":{
                "root":host_root,"helper":pinned,"tmux":pinned,"renderer":reference,
                "columns":120,"rows":40,"claude_executable":"/opt/aq/bin/claude",
                "max_workspace_bytes":268435456,"template":template,
                "docker_local":{"socket":socket,"shared_root_fs":true,
                    "templates":[{"digest":template,"image":format!("registry.invalid/template@{template}")}]},
            },
        },
    }))
    .unwrap()
}

async fn replay(harness: &str, trigger: &str) {
    use crate::native::result::terminal_retention as tr;
    let comments = Arc::new(Mutex::new(Comments::default()));
    let routes = Router::new()
        .route("/v2/worker/agent-session", post(issue))
        .route("/v1/agent/comments", post(comment))
        .with_state(comments.clone());
    let mut slot = WorktreeSlot::with_routes(routes).await;
    // A failed regression must also dispose of the peer's Tokio runtime outside
    // this test runtime. Dropping the sender on unwind releases this owner.
    let central = slot.git_central.take().unwrap();
    let (release, stopped) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let _ = stopped.recv();
        drop(central);
    });
    // NodeIssuer requires a node credential of at least sixteen bytes.
    slot.worker.credential = "synthetic-node-credential".into();
    slot.leave_unpushed_and_uncommitted_work();
    let (_, pushed) = slot
        .node
        .finish(slot.worktree.clone(), "AQ attempt".into())
        .await
        .unwrap();
    let aq_node_git::Pushed::Pushed { commit, .. } = &pushed else {
        panic!("source must be pushed before recovery");
    };
    let mut attempt = slot.build_attempt(false);
    attempt.result.as_mut().unwrap().source.head = Some(ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex: commit.clone(),
    });
    attempt.result.as_mut().unwrap().source.pushed = Some(pushed);
    slot.central.lock().unwrap().stopped_receipt = Some(
        attempt
            .result
            .as_ref()
            .unwrap()
            .stop
            .as_ref()
            .unwrap()
            .stopped_receipt
            .clone(),
    );
    let client = NativeClient::from_config(&slot.worker).unwrap();
    let identity = tr::Identity::for_pushed_attempt(&attempt, slot.worker.node_id).unwrap();
    let held = tr::open_state_dir(&slot.config.state_dir).unwrap();
    let operation = tr::Operation::open(&slot.config.state_dir, &held, identity).unwrap();
    let receipt = operation
        .acknowledge_with(|bytes| client.confirm_terminal_retention(bytes))
        .await
        .unwrap();
    drop(held);
    let history = attempt.result.as_mut().unwrap();
    history.source.terminal_retention_receipt = Some(receipt.retention);
    // The recovery fixture represents the no-claim stop after source retention.
    // No claimed-result path is run by either reconciliation below.
    history.claim = None;
    history.stop = None;
    history.validate().unwrap();

    let host_root = slot._dir.path().join("host");
    std::fs::create_dir_all(host_root.join("channels")).unwrap();
    let host = attempt.native_host.as_mut().unwrap();
    let stopped = &mut host.stopped.as_mut().unwrap().observation;
    stopped.root_status = Some(if trigger == "natural" { 0 } else { 137 });
    stopped.stop_reason = Some(trigger.to_owned());
    let stopped_bytes = serde_json::to_vec(stopped).unwrap();
    host.intent.host_root = host_root.clone();
    let deadline = crate::native::http::boot_ns().unwrap() + 60_000_000_000;
    host.intent.deadline_ns = deadline;
    host.intent.hard_deadline_ns = deadline;
    let transcript = crate::native::launch::claude_driver_dir(&host_root, host.intent.launch_id)
        .join("transcript");
    std::fs::create_dir_all(&transcript).unwrap();
    let text = format!(
        "{harness} {trigger}: done\u{7}\n```\n{}",
        "é".repeat(20_000)
    );
    let record = if harness == "claude_docker" {
        json!({"type":"assistant","message":{"model":"claude","content":[{"type":"text","text":text}]}})
    } else {
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","phase":"final_answer","content":[{"type":"Text","text":text}]}}})
    };
    std::fs::write(transcript.join("session.jsonl"), format!("{record}\n")).unwrap();
    let socket = slot._dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let daemon = tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(empty_daemon))
            .await
            .unwrap();
    });
    slot.config.executor = Some(docker_executor(&slot.config, &socket, &host_root));
    let root = slot.config.state_dir.join("journal");
    let mut journal =
        Journal::create(&root, slot.worker.node_id, slot.config.capacity.clone()).unwrap();
    journal
        .insert_synthetic(10, vec![(slot.id, attempt)])
        .unwrap();
    drop(journal);

    for restart in 0..2 {
        let result = reconcile_native(&slot.worker, &slot.config, slot.id)
            .await
            .unwrap();
        assert_eq!(result, ReconcileDisposition::StopReported);
        let comments = comments.lock().unwrap();
        assert_eq!(
            comments.requests.len(),
            restart + 1,
            "{harness}/{trigger}: recovery must post the final message"
        );
        assert_eq!(
            comments.stored.len(),
            1,
            "restart must not create a second comment"
        );
        let request = &comments.requests[restart];
        assert_eq!(
            request["operation_id"],
            comment_operation(slot.id).to_string()
        );
        assert_eq!(request["body"], comment_body(slot.id, &text));
        let body = request["body"].as_str().unwrap();
        assert!(body.len() <= MAX_COMMENT_BYTES && body.contains("[clipped:"));
        assert!(!body.contains('\u{7}'));
        assert!(body.contains("\n\u{200b}```\n"));
        let history = slot.history();
        assert!(history.claim.is_none() && history.report.is_none());
        assert!(history.source.has_confirmed_retention());
        assert!(slot.central.lock().unwrap().reports.is_empty());
        assert_eq!(
            crate::native::runner::unconfirmed_retention_attempt(&slot.config, slot.worker.node_id)
                .unwrap(),
            None,
            "the retained source must not hold the slot after recovery"
        );
        let journal = Journal::open(
            &slot.config.state_dir.join("journal"),
            slot.worker.node_id,
            slot.config.capacity.clone(),
        )
        .unwrap();
        let stopped = &journal.state().attempts[&slot.id]
            .native_host
            .as_ref()
            .unwrap()
            .stopped
            .as_ref()
            .unwrap()
            .observation;
        assert_eq!(serde_json::to_vec(stopped).unwrap(), stopped_bytes);
    }
    daemon.abort();
    slot.shutdown().await;
    drop(release);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unclaimed_recovery_claude_natural_replays_one_comment() {
    replay("claude_docker", "natural").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unclaimed_recovery_claude_slot_freed_replays_one_comment() {
    replay("claude_docker", "slot_freed").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unclaimed_recovery_codex_natural_replays_one_comment() {
    replay("codex", "natural").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unclaimed_recovery_codex_slot_freed_replays_one_comment() {
    replay("codex", "slot_freed").await;
}
