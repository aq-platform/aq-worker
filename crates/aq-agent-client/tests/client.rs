#[path = "client/comments.rs"]
mod comment_tests;
#[path = "client/peer.rs"]
mod fixture_peer;
use aq_agent_api::{Binding, canonical, digest};
use aq_agent_client::{
    client::{AgentClient, ClientConfig, Failure, MessageRoute},
    context::{ContextContent, StartupContext},
};
use aq_session_protocol::{
    ContextDelivery, ContextRef, Digest, ProfiledOffer, SessionIdentity, canonical_digest,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use fixture_peer::endpoint;
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tempfile::TempDir;
use uuid::Uuid;
fn base() -> Value {
    serde_json::from_str(include_str!("fixtures/agent-base.json")).unwrap()
}
fn startup(context: &Value) -> StartupContext {
    let b: Binding = serde_json::from_value(context["binding"].clone()).unwrap();
    let mut offer: ProfiledOffer =
        serde_json::from_str(include_str!("fixtures/profiled-offer.json")).unwrap();
    let session = SessionIdentity::Remote {
        node_id: b.node_id,
        boot_id: b.boot_id,
        attempt_id: b.attempt_id,
        assignment_generation: b.generation,
        session_id: b.session_id,
    };
    offer.binding.session = session.clone();
    offer.binding.attempt_id = b.attempt_id;
    offer.binding.assignment_generation = b.generation;
    offer.binding.execution_spec_digest =
        serde_json::from_value(json!(b.resolved_spec_digest)).unwrap();
    offer.binding.graph_access_profile_digest =
        serde_json::from_value(json!(b.profile_digest)).unwrap();
    let m = &mut offer.manifest;
    m.bindings.session = session;
    m.bindings.project_id = b.project_id;
    m.bindings.graph_id = b.workspace_id;
    m.bindings.task_id = b.task_id;
    m.bindings.attempt_id = b.attempt_id;
    m.bindings.assignment_generation = b.generation;
    m.bindings.graph_access_profile.digest = offer.binding.graph_access_profile_digest.clone();
    let text = "Required instructions: café 世界.".to_owned();
    let content = ContextContent {
        digest: Digest::of(text.as_bytes()),
        text,
    };
    let mut artifact = m.agent_profile.clone();
    artifact.digest = content.digest.clone();
    m.context.references = vec![ContextRef {
        artifact,
        provenance: "fixture revision 1".try_into().unwrap(),
        delivery: ContextDelivery::Startup,
        bytes: content.text.len() as u64,
        tokens: 16,
        required: true,
    }];
    m.context.startup_byte_budget = 1024;
    m.context.startup_token_budget = 1024;
    m.context.context_window_tokens = 32768;
    offer.binding.launch_manifest_digest = canonical_digest(m).unwrap();
    let startup = StartupContext {
        binding: b,
        profiled_offer: offer,
        contents: vec![content],
    };
    startup.validate().unwrap();
    startup
}
fn private_write(root: &Path, name: &str, value: &Value) {
    let path = root.join(name);
    std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}
fn install(root: &Path, url: &str, context: Value) {
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let bundle = startup(&context)
        .with_graph_context(context.clone())
        .unwrap();
    let cfg = ClientConfig {
        format_version: 1,
        server_url: url.into(),
        binding: bundle.binding.clone(),
        edge_authentication: false,
    };
    private_write(root, "client.json", &serde_json::to_value(cfg).unwrap());
    private_write(root, "context.json", &serde_json::to_value(bundle).unwrap());
    private_write(
        root,
        "credential.json",
        &json!({"api_version":1,"token":format!("aqa_{}","q".repeat(40)),"context":context}),
    );
}
fn messaging(name: &str) -> Value {
    let all: Vec<Value> = serde_json::from_str(include_str!(
        "../../../vendor/aq-agent-api-0.1.0/artifacts/fixtures/messaging.json"
    ))
    .unwrap();
    all.into_iter().find(|f| f["name"] == name).unwrap()["value"].clone()
}
struct Peer {
    base: Value,
    calls: AtomicUsize,
    posts: Mutex<Vec<Vec<u8>>>,
    mode: usize,
    /// The fixture task thread, oldest first.
    comments: Mutex<Vec<Value>>,
}
fn agent_error(status: StatusCode, code: &str) -> Response {
    (
        status,
        [("X-AQ-Agent-API-Version", "1")],
        axum::Json(
            json!({"api_version":1,"request_id":Uuid::new_v4(),"operation_id":null,
            "code":code,"message":"agent access request refused","effect":"not_applied",
            "retryable":false,"recovery":null}),
        ),
    )
        .into_response()
}
async fn peer(mode: usize) -> (String, Arc<Peer>, tokio::task::JoinHandle<()>) {
    let state = Arc::new(Peer {
        base: base(),
        calls: AtomicUsize::new(0),
        posts: Mutex::new(vec![]),
        mode,
        comments: Mutex::new(vec![]),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(endpoint).with_state(state.clone());
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, state, handle)
}
#[tokio::test]
async fn published_read_shapes_and_live_context_use_only_session_authority() {
    let (url, peer, server) = peer(0).await;
    let root = TempDir::new().unwrap();
    install(root.path(), &url, base()["context"].clone());
    let client = AgentClient::open(root.path()).unwrap();
    assert_eq!(client.context().await.unwrap().exit_code, 0);
    for request in base()["read_requests"].as_object().unwrap().values() {
        assert_eq!(client.read(request.clone()).await.unwrap().exit_code, 0);
    }
    assert_eq!(peer.calls.load(Ordering::SeqCst), 7);
    server.abort();
}
#[tokio::test]
async fn message_inbox_and_send_stay_in_bound_mailbox() {
    let (url, peer, server) = peer(0).await;
    let root = TempDir::new().unwrap();
    install(root.path(), &url, base()["context"].clone());
    let client = AgentClient::open(root.path()).unwrap();
    let inbox = client.inbox_request(false, "0", 32, None);
    assert_eq!(
        inbox["recipient"],
        messaging("scoped-task-send")["recipient"]
    );
    let page = client.message(MessageRoute::Inbox, inbox).await.unwrap();
    assert_eq!(page.exit_code, 0);
    assert_eq!(page.value["next_cursor"], "1");
    let session = client.inbox_request(true, "0", 8, None);
    assert_eq!(
        session["recipient"],
        messaging("immutable-session-send")["recipient"]
    );
    assert_eq!(
        client
            .message(MessageRoute::Inbox, session)
            .await
            .unwrap()
            .exit_code,
        0
    );
    let send = messaging("scoped-task-send");
    let receipt = client
        .message(MessageRoute::Send, send.clone())
        .await
        .unwrap();
    assert_eq!(receipt.exit_code, 0);
    assert_eq!(receipt.value["disposition"], "queued");
    assert_eq!(peer.calls.load(Ordering::SeqCst), 3);
    // A mailbox in another project or task is refused before any request.
    let mut foreign = send.clone();
    foreign["recipient"]["project_id"] = json!(Uuid::new_v4());
    assert!(client.message(MessageRoute::Send, foreign).await.is_err());
    let mut other_task = client.inbox_request(false, "0", 32, None);
    other_task["recipient"]["task_id"] = json!(Uuid::new_v4());
    assert!(
        client
            .message(MessageRoute::Inbox, other_task)
            .await
            .is_err()
    );
    assert_eq!(peer.calls.load(Ordering::SeqCst), 3);
    server.abort();
}
const CONVERSATION: Uuid = Uuid::from_u128(0xc0);
fn supervisor_sender() -> Value {
    json!({"kind":"central_supervisor","actor_id":Uuid::from_u128(0xa0),"generation":3,
        "session_id":Uuid::from_u128(0xa1),"conversation_id":CONVERSATION})
}
async fn reply(mode: usize, body: &str) -> (anyhow::Result<Value>, Vec<Value>) {
    let (url, peer, server) = peer(mode).await;
    let root = TempDir::new().unwrap();
    install(root.path(), &url, base()["context"].clone());
    let client = AgentClient::open(root.path()).unwrap();
    let original: Uuid = messaging("mailbox-page")["messages"][0]["message_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let out = client
        .reply(
            false,
            original,
            body.to_owned(),
            Uuid::from_u128(0x0e),
            Uuid::from_u128(0x0f),
        )
        .await
        .map(|o| {
            assert_eq!(o.exit_code, 0);
            o.value
        });
    let sends = peer
        .posts
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_slice(b).unwrap())
        .collect();
    server.abort();
    (out, sends)
}
#[tokio::test]
async fn agent_reply_reaches_supervisor_mailbox() {
    let thread = messaging("mailbox-page")["messages"][0]["thread_id"].clone();
    for mode in [20, 22] {
        let (out, sends) = reply(mode, "Done: café 世界.").await;
        let receipt = out.unwrap();
        assert_eq!(sends.len(), 1, "exactly one send");
        let send = &sends[0];
        assert_eq!(
            send["recipient"],
            json!({"kind":"global_supervisor","conversation_id":CONVERSATION})
        );
        let expected = json!({"thread_id":thread, "body":"Done: café 世界.", "operation_id":Uuid::from_u128(0x0e),"message_id":Uuid::from_u128(0x0f)});
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&send[key], value, "{key}");
        }
        assert_eq!(receipt["recipient"], send["recipient"]);
    }
    // A session sender's reply goes back to that session's mailbox.
    let (out, sends) = reply(0, "ack").await;
    out.unwrap();
    let sender = &messaging("mailbox-page")["messages"][0]["sender"]["binding"];
    assert_eq!(sends[0]["recipient"]["kind"], "session");
    for key in [
        "workspace_id",
        "project_id",
        "task_id",
        "session_id",
        "attempt_id",
        "generation",
    ] {
        assert_eq!(sends[0]["recipient"][key], sender[key]);
    }
    // No owner mailbox exists in agent-access v1, and body bounds hold before any send.
    for (mode, body) in [
        (21, "hi".to_owned()),
        (20, String::new()),
        (20, "x".repeat(16_385)),
    ] {
        let (out, sends) = reply(mode, &body).await;
        assert!(out.is_err());
        assert!(sends.is_empty());
    }
    let (out, _) = reply(20, &"é".repeat(8192)).await;
    out.unwrap();
}
#[tokio::test]
async fn agent_body_follows_chunks_under_one_digest() {
    let id = Uuid::from_u128(0x1f6);
    for (mode, ok) in [(0, true), (23, false)] {
        let (url, _peer, server) = peer(mode).await;
        let root = TempDir::new().unwrap();
        install(root.path(), &url, base()["context"].clone());
        let client = AgentClient::open(root.path()).unwrap();
        let out = client.body(false, id).await;
        if ok {
            let value = out.unwrap().value;
            assert_eq!(value["body"], "é界!");
            assert_eq!(value["payload_digest"], "a".repeat(64));
        } else {
            assert!(out.is_err(), "digest change between chunks is refused");
        }
        server.abort();
    }
}
#[tokio::test]
async fn lost_response_survives_process_reopen_with_exact_id_bytes_and_receipt() {
    let (url, peer, server) = peer(1).await;
    let root = TempDir::new().unwrap();
    install(root.path(), &url, base()["context"].clone());
    let request = base()["command_requests"]["correct_record"].clone();
    let id: Uuid = request["operation_id"].as_str().unwrap().parse().unwrap();
    let mut client = AgentClient::open(root.path()).unwrap();
    let error = client.command(request.clone()).await.err().unwrap();
    assert_unknown_command(&error, id);
    drop(client);
    let bytes = std::fs::read(root.path().join("operations.json")).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("aqa_"));
    let state: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(state["operations"][id.to_string()]["attempts"], 1);
    let mut client = AgentClient::open(root.path()).unwrap();
    let mut changed = request.clone();
    changed["reason"] = json!("changed request");
    assert!(client.command(changed).await.is_err());
    tokio::time::sleep(std::time::Duration::from_millis(260)).await;
    let response = client.command(request.clone()).await.unwrap();
    assert_eq!(response.exit_code, 0);
    assert_eq!(peer.posts.lock().unwrap().len(), 2);
    assert_eq!(peer.posts.lock().unwrap()[0], canonical(&request).unwrap());
    assert_eq!(client.command(request).await.unwrap().exit_code, 0);
    assert_eq!(peer.posts.lock().unwrap().len(), 2);
    server.abort();
}
fn assert_unknown_command(error: &anyhow::Error, id: Uuid) {
    let failure = error.downcast_ref::<Failure>().unwrap();
    assert_eq!(failure.operation_id, Some(id));
    assert_eq!(failure.effect, "unknown");
    assert!(!error.to_string().contains("private-secret-marker"));
}

#[tokio::test]
async fn response_version_binding_and_offline_state_never_become_applied() {
    for mode in [2, 3, 4, 5] {
        let (url, peer, server) = peer(mode).await;
        let root = TempDir::new().unwrap();
        install(root.path(), &url, base()["context"].clone());
        let mut client = AgentClient::open(root.path()).unwrap();
        if matches!(mode, 2..=4) {
            assert!(client.context().await.is_err());
        }
        let error = client
            .command(base()["command_requests"]["correct_record"].clone())
            .await
            .err()
            .unwrap();
        assert_eq!(error.downcast_ref::<Failure>().unwrap().effect, "unknown");
        assert_eq!(peer.posts.lock().unwrap().len(), 1);
        server.abort();
    }
    let root = TempDir::new().unwrap();
    install(root.path(), "http://127.0.0.1:1", base()["context"].clone());
    let mut client = AgentClient::open(root.path()).unwrap();
    let cached = client.cached_context().unwrap();
    assert_eq!(cached["cached"], true);
    assert_eq!(cached["live_authority"], false);
    assert!(
        client
            .command(base()["command_requests"]["correct_record"].clone())
            .await
            .err()
            .unwrap()
            .downcast_ref::<Failure>()
            .is_some()
    );
}
#[test]
fn required_context_and_access_profile_binding_cannot_be_silently_changed() {
    let context = base()["context"].clone();
    let mut bundle = startup(&context).with_graph_context(context).unwrap();
    assert_eq!(
        bundle.startup().unwrap(),
        vec!["Required instructions: café 世界."]
    );
    bundle.contents.clear();
    assert!(bundle.validate().is_err());
    let context = base()["context"].clone();
    let mut bundle = startup(&context).with_graph_context(context).unwrap();
    bundle.contents[0].text.push('!');
    assert!(bundle.validate().is_err());
    let context = base()["context"].clone();
    let mut bundle = startup(&context).with_graph_context(context).unwrap();
    bundle.profiled_offer.binding.graph_access_profile_digest = bundle
        .profiled_offer
        .manifest
        .execution_profile
        .digest
        .clone();
    assert!(bundle.validate().is_err());
}
#[tokio::test]
async fn node_credential_symlink_permissions_and_expiry_are_refused_before_network() {
    for variant in 0..4 {
        let (url, peer, server) = peer(0).await;
        let root = TempDir::new().unwrap();
        install(root.path(), &url, base()["context"].clone());
        let path = root.path().join("credential.json");
        match variant {
            0 => {
                let mut v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                v["token"] = json!("aqw_private_node_credential_must_not_be_sent");
                private_write(root.path(), "credential.json", &v);
            }
            1 => std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap(),
            2 => {
                std::fs::rename(&path, root.path().join("secret")).unwrap();
                std::os::unix::fs::symlink(root.path().join("secret"), &path).unwrap();
            }
            _ => {
                let mut v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                v["context"]["credential"]["expires_at"] = json!("2000-01-01T00:00:00Z");
                private_write(root.path(), "credential.json", &v);
            }
        }
        let client = AgentClient::open(root.path()).unwrap();
        assert!(client.context().await.is_err());
        assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
        server.abort();
    }
}

#[tokio::test]
async fn status_lookup_without_local_intent_still_validates_receipt_scope() {
    let (url, _, server) = peer(5).await;
    let root = TempDir::new().unwrap();
    install(root.path(), &url, base()["context"].clone());
    let mut client = AgentClient::open(root.path()).unwrap();
    let id = base()["command_requests"]["correct_record"]["operation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let error = client.operation(id).await.err().unwrap();
    assert_eq!(
        error.downcast_ref::<Failure>().unwrap().operation_id,
        Some(id)
    );
    server.abort();
}
#[tokio::test]
async fn actual_cli_preserves_operation_states_and_safe_error_output() {
    use std::process::Stdio;
    use tokio::{io::AsyncWriteExt, process::Command};
    for (mode, expected) in [(10, 0), (11, 10), (12, 11), (13, 12), (14, 13), (1, 13)] {
        let (url, _, server) = peer(mode).await;
        let root = TempDir::new().unwrap();
        install(root.path(), &url, base()["context"].clone());
        let request = base()["command_requests"]["correct_record"].clone();
        let mut child = Command::new(env!("CARGO_BIN_EXE_aq-agent"))
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "")
            .arg("--state-dir")
            .arg(root.path())
            .args(["graph", "command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&canonical(&request).unwrap())
            .await
            .unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert_eq!(output.status.code(), Some(expected));
        let bytes = if mode == 1 {
            &output.stderr
        } else {
            &output.stdout
        };
        let result: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(result["operation_id"], request["operation_id"]);
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains("private-secret-marker"));
            assert!(!text.contains("aqa_"));
        }
        if mode == 1 {
            assert_eq!(result["effect"], "unknown");
            assert!(output.stdout.is_empty());
        }
        server.abort();
    }
    let root = TempDir::new().unwrap();
    install(root.path(), "http://127.0.0.1:1", base()["context"].clone());
    let output = Command::new(env!("CARGO_BIN_EXE_aq-agent"))
        .arg("--state-dir")
        .arg(root.path())
        .args(["context", "--cached"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["cached"], true);
    assert_eq!(value["live_authority"], false);
}

#[test]
fn system_sender_contract_is_exact_for_poll_and_inbox() {
    use aq_agent_client::mail;
    // Verbatim deployed server sender literal, relayed by the supervisor in
    // messages 80dd882f/22871c4f: aq-server f80e1f10bf5650eda4e277d17418c3b781548881,
    // crates/aq-server/src/agent_access/messaging.rs:434 (derived line number;
    // verify by function name system_send_in_tx).
    // Main has no SystemMessageSender schema yet. The deadline example is
    // synthetic, following the exact component requested by this task.
    let stall: Value =
        serde_json::from_str(include_str!("fixtures/stall-ladder-sender.json")).unwrap();
    for component in ["execution_deadline", "stall_ladder"] {
        let sender = if component == "stall_ladder" {
            stall.clone()
        } else {
            json!({"kind":"system","component":component})
        };
        assert!(mail::system_sender(&sender));
        assert!(mail::valid("MessageSender", &sender));
        let mut batch = messaging("node-batch");
        batch["deliveries"][0]["sender"] = sender.clone();
        assert!(mail::valid("MessageNodeBatch", &batch));
        let mut page = messaging("mailbox-page");
        page["messages"][0]["sender"] = sender.clone();
        assert!(mail::valid("MessageInboxResponse", &page));
        assert!(mail::reply_recipient(&sender).is_err());
        for bad in [
            json!({"kind":"system","component":"unknown"}),
            json!({"kind":"system","component":"question_answer"}),
            json!({"kind":"system","component":null}),
            json!({"kind":"system"}),
            json!({"kind":"system","component":component,"extra":true}),
        ] {
            assert!(!mail::system_sender(&bad));
            assert!(!mail::valid("MessageSender", &bad));
            batch["deliveries"][0]["sender"] = bad.clone();
            page["messages"][0]["sender"] = bad;
            assert!(!mail::valid("MessageNodeBatch", &batch));
            assert!(!mail::valid("MessageInboxResponse", &page));
        }
    }
}

#[test]
fn merged_server_system_mail_fixture_decodes_for_poll_and_inbox() {
    use aq_agent_client::mail;
    // Taken from aq-server 7fdf769abbb069393016c169b75590a0c6b28169 (task 40cab3fa
    // merged); the file's `source` names each file:line it copies.
    let server: Value =
        serde_json::from_str(include_str!("fixtures/aq-server-system-mail.json")).unwrap();
    let deliveries = server["deliveries"].as_array().unwrap();
    let messages = server["messages"].as_array().unwrap();
    let components: Vec<_> = deliveries
        .iter()
        .map(|d| d["sender"]["component"].as_str().unwrap())
        .collect();
    assert_eq!(components, ["execution_deadline", "stall_ladder"]);
    for (delivery, message) in deliveries.iter().zip(messages) {
        assert!(mail::system_sender(&delivery["sender"]));
        assert!(mail::check_body(delivery["body"].as_str().unwrap()).is_ok());
        assert_eq!(delivery["sender"], message["sender"]);
        assert_eq!(delivery["body"], message["body"]);
    }
    let batch = json!({"api_version":1,
        "attempt":messaging("node-batch")["attempt"],"deliveries":deliveries});
    assert!(mail::valid("MessageNodeBatch", &batch));
    let mut page = messaging("mailbox-page");
    page["recipient"] = deliveries[0]["recipient"].clone();
    page["next_cursor"] = json!("2");
    page["messages"] = json!(messages);
    assert!(mail::valid("MessageInboxResponse", &page));
    // The third server system component (messaging.rs:468, question_answer) is
    // not admitted by this worker and stays refused.
    let mut question = batch.clone();
    question["deliveries"][1]["sender"] = json!({"kind":"system","component":"question_answer"});
    assert!(!mail::valid("MessageNodeBatch", &question));
}

#[tokio::test]
async fn system_notices_are_readable_through_the_agent_inbox() {
    for (mode, component) in [(24, "execution_deadline"), (25, "stall_ladder")] {
        let (url, _peer, server) = peer(mode).await;
        let root = TempDir::new().unwrap();
        install(root.path(), &url, base()["context"].clone());
        let client = AgentClient::open(root.path()).unwrap();
        let request = client.inbox_request(true, "0", 8, None);
        let page = client.message(MessageRoute::Inbox, request).await.unwrap();
        assert_eq!(page.exit_code, 0);
        assert_eq!(
            page.value["messages"][0]["sender"],
            json!({"kind":"system","component":component})
        );
        assert_eq!(
            page.value["messages"][0]["body"],
            messaging("mailbox-page")["messages"][0]["body"]
        );
        server.abort();
    }
}
