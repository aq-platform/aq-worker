use super::*;
use crate::service::{
    recover_checkout::validate_recovery_source, recovery::terminal_retention_hold,
};
use aq_worker::backend::SandboxState;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{Arc, Mutex},
};
use tokio::{net::TcpListener, task::JoinHandle};

mod service_loop;

fn fixture() -> Value {
    serde_json::from_slice(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/terminal-retention-v1.json"
    )))
    .unwrap()
}

fn identity() -> Identity {
    let f = fixture();
    let mut request: Request = serde_json::from_value(f["request"].clone()).unwrap();
    request.operation_id = Uuid::new_v4();
    Identity {
        request,
        task_id: serde_json::from_value(f["confirmed"]["receipt"]["task_id"].clone()).unwrap(),
    }
}

fn node_credential() -> String {
    Uuid::from_u128(47).to_string()
}

fn link(origin: &str) -> ServerLink {
    ServerLink::new(origin, &node_credential(), None).unwrap()
}

enum Mode {
    Confirm,
    Refuse(&'static str),
    StaleGrant,
    Invalid,
    Oversized,
    Status(StatusCode),
}

struct Peer {
    mode: Mode,
    received: Mutex<Vec<Vec<u8>>>,
    confirmation: Mutex<Option<Value>>,
    unexpected: Mutex<Vec<String>>,
}
impl Peer {
    async fn serve(mode: Mode) -> (Arc<Self>, String, JoinHandle<()>) {
        let peer = Arc::new(Self {
            mode,
            received: Mutex::default(),
            confirmation: Mutex::default(),
            unexpected: Mutex::default(),
        });
        let app = Router::new()
            .route("/v1/worker/profiled/terminal-retention", post(reply))
            .fallback(
                |State(peer): State<Arc<Peer>>, uri: axum::http::Uri| async move {
                    peer.unexpected.lock().unwrap().push(uri.to_string());
                    StatusCode::NOT_FOUND
                },
            )
            .with_state(peer.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (peer, origin, task)
    }
}

async fn reply(State(peer): State<Arc<Peer>>, headers: HeaderMap, bytes: Bytes) -> Response {
    assert_eq!(
        headers["authorization"],
        format!("Bearer {}", node_credential())
    );
    assert_eq!(headers["content-type"], "application/json");
    let request: Request = serde_json::from_slice(&bytes).unwrap();
    request.validate().unwrap();
    let f = fixture();
    let mut expected = f["request"].clone();
    expected["operation_id"] = json!(request.operation_id);
    assert_eq!(serde_json::to_value(&request).unwrap(), expected);
    let mut received = peer.received.lock().unwrap();
    if let Some(first) = received.first() {
        assert_eq!(bytes.as_ref(), first);
    }
    received.push(bytes.to_vec());
    let mut confirmation = f["confirmed"].clone();
    confirmation["receipt"]["operation_id"] = json!(request.operation_id);
    confirmation["receipt"]["request_digest"] = json!(Digest::of(&bytes));
    match peer.mode {
        Mode::Confirm => {
            let mut recorded = peer.confirmation.lock().unwrap();
            Json(recorded.get_or_insert(confirmation).clone()).into_response()
        }
        Mode::Refuse(code) => Json(json!({
            "outcome": "refused",
            "refusal": {
                "schema_version": 1,
                "operation_id": request.operation_id,
                "attempt_id": request.binding.attempt_id,
                "code": code,
                "action": "keep the local hold and escalate to the owner"
            }
        }))
        .into_response(),
        Mode::StaleGrant => {
            confirmation["receipt"]["grant_id"] = json!(Uuid::new_v4());
            Json(confirmation).into_response()
        }
        Mode::Invalid => (
            [("content-type", "application/json")],
            r#"{"outcome":"confirmed","receipt":{"schema_version":1}}"#,
        )
            .into_response(),
        Mode::Oversized => {
            let chunks = [
                Ok::<_, std::io::Error>(bytes),
                Ok(Bytes::from(vec![b' '; MAX_BYTES])),
            ];
            (
                [("content-type", "application/json")],
                Body::from_stream(futures_util::stream::iter(chunks)),
            )
                .into_response()
        }
        Mode::Status(status) => status.into_response(),
    }
}

struct Custody {
    _dir: tempfile::TempDir,
    current: PathBuf,
    attempt: Uuid,
}
impl Custody {
    fn new(reason: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("current");
        let attempt = identity().request.binding.attempt_id;
        for (path, bytes) in [
            (
                dir.path().join("held"),
                format!("{reason}: attempt {attempt}").into_bytes(),
            ),
            (
                current.join("retained-checkout/tracked"),
                b"original clean input".to_vec(),
            ),
            (
                current.join("stopped-sandbox/tracked"),
                b"quarantined work".to_vec(),
            ),
            (
                current.join("journal/journal.json"),
                b"existing stopped attempt".to_vec(),
            ),
        ] {
            write_private(&path, &bytes).unwrap();
        }
        Self {
            _dir: dir,
            current,
            attempt,
        }
    }
    fn assert_preserved(&self, reason: &str) {
        let why = format!("{reason}: attempt {}", self.attempt);
        assert_eq!(
            fs::read_to_string(self.current.with_file_name("held")).unwrap(),
            why
        );
        assert_eq!(terminal_retention_hold(&self.current).unwrap(), Some(why));
        assert_eq!(
            fs::read(self.current.join("journal/journal.json")).unwrap(),
            b"existing stopped attempt"
        );
        assert_eq!(
            fs::read(self.current.join("retained-checkout/tracked")).unwrap(),
            b"original clean input"
        );
        assert_eq!(
            fs::read(self.current.join("stopped-sandbox/tracked")).unwrap(),
            b"quarantined work"
        );
        assert!(!self.current.join("owner-recovery-recorded").exists());
    }
}

async fn confirm(root: &Path, held: &File, identity: Identity, link: &ServerLink) -> Result<Uuid> {
    Operation::open(root, held, identity)?
        .acknowledge(link)
        .await
}

fn lock(root: &Path) -> File {
    let held = File::open(root).unwrap();
    fs2::FileExt::try_lock_exclusive(&held).unwrap();
    held
}

#[tokio::test]
async fn terminal_retention_replays_two_retries_after_process_exit_before_local_ack() {
    const EXIT_BEFORE_CONFIRMATION: i32 = 72;
    const EXIT_AFTER_CONFIRMATION: i32 = 73;
    const EXIT_AFTER_LOCAL_ACK: i32 = 74;
    const ROOT: &str = "AQ_TEST_TERMINAL_RETENTION_CRASH_ROOT";
    const ORIGIN: &str = "AQ_TEST_TERMINAL_RETENTION_CRASH_ORIGIN";
    const CUT: &str = "AQ_TEST_TERMINAL_RETENTION_CUT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        let held = lock(&root);
        let operation = Operation::open(&root, &held, identity()).unwrap();
        let cut = std::env::var(CUT).unwrap();
        if cut == "before_post" {
            std::process::exit(EXIT_BEFORE_CONFIRMATION);
        }
        let link = link(&std::env::var(ORIGIN).unwrap());
        if cut == "after_local_ack" {
            operation.acknowledge(&link).await.unwrap();
            std::process::exit(EXIT_AFTER_LOCAL_ACK);
        }
        operation.exchange(&link).await.unwrap();
        // A process cut here leaves the server confirmation and only the local outbox.
        std::process::exit(EXIT_AFTER_CONFIRMATION);
    }

    let (peer, origin, server) = Peer::serve(Mode::Confirm).await;
    let custody = Custody::new("copy_back_refused");
    let rq = path(&custody.current, custody.attempt, "request");
    let ack = path(&custody.current, custody.attempt, "receipt");
    let mut original = None;
    for (cut, exit) in [
        ("before_post", EXIT_BEFORE_CONFIRMATION),
        ("after_confirmation", EXIT_AFTER_CONFIRMATION),
        ("after_confirmation", EXIT_AFTER_CONFIRMATION),
        ("after_local_ack", EXIT_AFTER_LOCAL_ACK),
    ] {
        let test_name = format!(
            "{}::terminal_retention_replays_two_retries_after_process_exit_before_local_ack",
            module_path!().split_once("::").unwrap().1,
        );
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &test_name])
            .env(ROOT, &custody.current)
            .env(ORIGIN, &origin)
            .env(CUT, cut);
        let child = command.output().await.unwrap();
        assert_eq!(child.status.code(), Some(exit), "{child:?}");
        let bytes = fs::read(&rq).unwrap();
        assert_eq!(&bytes, original.get_or_insert(bytes.clone()));
        assert_eq!(ack.exists(), exit == EXIT_AFTER_LOCAL_ACK);
        custody.assert_preserved("copy_back_refused");
        if exit == EXIT_BEFORE_CONFIRMATION {
            assert!(peer.received.lock().unwrap().is_empty());
        }
    }
    let held = lock(&custody.current);
    let operation_id = confirm(&custody.current, &held, identity(), &link(&origin))
        .await
        .unwrap();
    let bytes = original.unwrap();
    let request: Request = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(operation_id, request.operation_id);
    assert_eq!(*peer.received.lock().unwrap(), vec![bytes.clone(); 3]);
    assert!(peer.unexpected.lock().unwrap().is_empty());
    let receipt: Receipt = serde_json::from_slice(&fs::read(&ack).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(receipt).unwrap(),
        peer.confirmation.lock().unwrap().as_ref().unwrap()["receipt"]
    );
    custody.assert_preserved("copy_back_refused");
    server.abort();
    assert_eq!(
        confirm(&custody.current, &held, identity(), &link(&origin))
            .await
            .unwrap(),
        operation_id
    );
}

#[tokio::test]
async fn terminal_retention_refusals_and_transport_failures_keep_quarantine_and_request() {
    let cases = [
        (Mode::Refuse("unknown_attempt"), "unknown_attempt"),
        (
            Mode::Refuse("retention_identity_mismatch"),
            "retention_identity_mismatch",
        ),
        (Mode::Refuse("owner_mismatch"), "owner_mismatch"),
        (Mode::Refuse("stop_not_recorded"), "stop_not_recorded"),
        (
            Mode::Refuse("retention_quarantined"),
            "retention_quarantined",
        ),
        (Mode::StaleGrant, "does not match"),
        (Mode::Invalid, "invalid terminal retention reply"),
        (Mode::Oversized, "native response size"),
        (
            Mode::Status(StatusCode::SERVICE_UNAVAILABLE),
            "retry the stored operation",
        ),
        (
            Mode::Status(StatusCode::NOT_FOUND),
            "server does not support terminal retention",
        ),
        (
            Mode::Status(StatusCode::FORBIDDEN),
            "verify this node's enrollment",
        ),
    ];
    for (mode, expected) in cases {
        let custody = Custody::new("credential_in_workspace");
        let (peer, origin, server) = Peer::serve(mode).await;
        let held = lock(&custody.current);
        for _ in 0..2 {
            let error = confirm(&custody.current, &held, identity(), &link(&origin))
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            custody.assert_preserved("credential_in_workspace");
            assert!(!path(&custody.current, custody.attempt, "receipt").exists());
        }
        let bytes = fs::read(path(&custody.current, custody.attempt, "request")).unwrap();
        assert_eq!(*peer.received.lock().unwrap(), vec![bytes; 2]);
        assert!(peer.confirmation.lock().unwrap().is_none());
        assert!(peer.unexpected.lock().unwrap().is_empty());
        server.abort();
    }
}

#[tokio::test]
async fn terminal_retention_unreachable_server_keeps_custody_and_outbox() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let custody = Custody::new("copy_back_refused");
    let held = lock(&custody.current);
    let error = confirm(&custody.current, &held, identity(), &link(&origin))
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("retry the stored operation"),
        "{error:#}"
    );
    assert!(path(&custody.current, custody.attempt, "request").is_file());
    assert!(!path(&custody.current, custody.attempt, "receipt").exists());
    custody.assert_preserved("copy_back_refused");
}

#[test]
fn terminal_retention_never_journals_the_quarantined_checkpoint() {
    let custody = Custody::new("credential_in_workspace");
    let held = lock(&custody.current);
    let mut identity = identity();
    let admitted = fixture()["request"]["retention"]["checkpoint"]
        .as_str()
        .unwrap()
        .to_owned();
    let checkpoint = "0".repeat(40);
    assert!(
        validate_recovery_source(
            true,
            Some("credential_in_workspace"),
            Some(&admitted),
            &admitted,
            &[SandboxState::Stopped]
        )
        .is_ok()
    );
    assert!(
        validate_recovery_source(
            true,
            Some("credential_in_workspace"),
            Some(&admitted),
            &checkpoint,
            &[SandboxState::Stopped]
        )
        .is_err()
    );
    identity.request.retention = Retention::QuarantinedSandbox { checkpoint };
    assert!(matches!(Operation::open(&custody.current, &held, identity),
            Err(e) if e.to_string().contains("keep the quarantined sandbox")));
    assert!(!started(&custody.current, custody.attempt).unwrap());
}

#[test]
fn terminal_retention_matches_the_published_wire_fixture_and_rejects_changed_fields() {
    let f = fixture();
    let request: Request = serde_json::from_value(f["request"].clone()).unwrap();
    request.validate().unwrap();
    let bytes = encode(&request).unwrap();
    assert_eq!(
        Digest::of(&bytes).as_str(),
        f["confirmed"]["receipt"]["request_digest"]
    );
    let task_id = identity().task_id;
    let receipt = &f["confirmed"]["receipt"];
    let decode = |r| serde_json::from_value::<Receipt>(r);
    decode(receipt.clone())
        .unwrap()
        .validate_for(&request, task_id, &bytes)
        .unwrap();
    for (pointer, changed) in [
        ("/schema_version", json!(2)),
        ("/operation_id", json!(Uuid::new_v4())),
        ("/request_digest", json!(Digest::of(b"another request"))),
        ("/node_id", json!(Uuid::new_v4())),
        ("/attempt_id", json!(Uuid::new_v4())),
        ("/task_id", json!(Uuid::new_v4())),
        ("/disposition", json!("result_recorded")),
        ("/owner/reservation_id", json!(Uuid::new_v4())),
        ("/owner/guardian_id", json!(Uuid::new_v4())),
        ("/owner/launch_id", json!(Uuid::new_v4())),
        ("/grant_id", json!(Uuid::new_v4())),
        (
            "/stopped_receipt/digest",
            json!(Digest::of(b"another stop")),
        ),
        ("/retention_identity/checkpoint", json!("0".repeat(40))),
        (
            "/retention_identity/manifest_digest",
            json!(Digest::of(b"another export")),
        ),
        ("/retention_identity/artifact_id", json!(Uuid::new_v4())),
        ("/retention/id", json!("another export")),
        ("/retention/version", json!("2")),
        ("/retention/digest", json!("malformed")),
        ("/recorded_at_ms", json!(0)),
    ] {
        let mut r = receipt.clone();
        *r.pointer_mut(pointer).unwrap() = changed;
        assert!(
            decode(r)
                .ok()
                .is_none_or(|r| r.validate_for(&request, task_id, &bytes).is_err()),
            "accepted changed {pointer}"
        );
    }
}

#[test]
fn terminal_retention_refuses_to_replace_mismatched_journal_request() {
    let custody = Custody::new("copy_back_refused");
    let held = lock(&custody.current);
    let operation = Operation::open(&custody.current, &held, identity()).unwrap();
    let mut changed = identity();
    changed.request.grant_id = Uuid::new_v4();
    let result = Operation::open(&custody.current, &held, changed);
    assert!(
        matches!(result, Err(e) if e.to_string().contains("differs from the verified attempt"))
    );
    assert_eq!(
        fs::read(path(&custody.current, custody.attempt, "request")).unwrap(),
        operation.request_bytes()
    );
    custody.assert_preserved("copy_back_refused");
}

#[test]
fn terminal_retention_automatic_fence_keeps_the_original_binding_and_generation() {
    use crate::service::recover_checkout::detach;
    let custody = Custody::new("copy_back_refused");
    let held = lock(&custody.current);
    let original = identity().request.binding;
    detach::fence(&custody.current, &held, &original).unwrap();
    let mut changed = original.clone();
    changed.assignment_generation += 1;
    if let SessionIdentity::Remote {
        assignment_generation,
        ..
    } = &mut changed.session
    {
        *assignment_generation += 1;
    }
    assert!(
        detach::fence(&custody.current, &held, &changed)
            .unwrap_err()
            .to_string()
            .contains("binding or generation changed")
    );
    assert_eq!(
        detach::pending(&custody.current).unwrap(),
        Some(original.clone())
    );

    let manual = Custody::new("credential_in_workspace");
    let manual_lock = lock(&manual.current);
    Operation::open(&manual.current, &manual_lock, identity()).unwrap();
    assert!(
        detach::fence(&manual.current, &manual_lock, &original)
            .unwrap_err()
            .to_string()
            .contains("journaled by the operator")
    );
    assert!(detach::pending(&manual.current).unwrap().is_none());
    manual.assert_preserved("credential_in_workspace");
}
