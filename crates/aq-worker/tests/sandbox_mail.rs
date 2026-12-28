#[path = "support/sandbox_runner.rs"]
#[allow(dead_code)]
mod support;
use aq_worker::native::runner::sandbox::{
    auth::RunnerHttp,
    mail::{AttemptInput, Delivery, Injection, MailLoop, SafeBoundary},
    private,
};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

// The server deadline body is not published yet (supervisor relay 80dd882f).
// This synthetic body exercises transparent delivery of the requested notice.
const SYNTHETIC_DEADLINE_NOTICE: &str =
    "Execution deadline in 900 seconds. Commit, push and send your result report now.";

fn stall_sender() -> Value {
    serde_json::from_str(include_str!(
        "../../aq-agent-client/tests/fixtures/stall-ladder-sender.json"
    ))
    .unwrap()
}

#[derive(Default)]
struct Mail {
    batch: Mutex<Vec<Value>>,
    acks: Mutex<Vec<Value>>,
    refuse_ack: AtomicBool,
    authorization: Mutex<String>,
    refuse_poll: AtomicBool,
    polls: Mutex<Vec<std::time::Instant>>,
    acked: tokio::sync::Notify,
    hold_poll: AtomicBool,
    poll_entered: tokio::sync::Notify,
    release_poll: tokio::sync::Notify,
}
fn fixture(name: &str) -> Value {
    let all: Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-agent-api-0.1.0/artifacts/fixtures/messaging.json"
    ))
    .unwrap();
    all.as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == name)
        .unwrap()["value"]
        .clone()
}
fn delivery(n: u128, digest: char) -> Value {
    let mut d = fixture("node-batch")["deliveries"][0].clone();
    d["delivery_id"] = json!(Uuid::from_u128(0xd00 + n));
    d["message_id"] = json!(Uuid::from_u128(0x500 + n));
    d["cursor"] = json!(n.to_string());
    d["payload_digest"] = json!(digest.to_string().repeat(64));
    d
}
fn id(n: u128) -> Uuid {
    Uuid::from_u128(0xd00 + n)
}
fn authorized(m: &Mail, headers: &HeaderMap) {
    assert!(
        headers
            .get("authorization")
            .is_some_and(|value| value.as_bytes() == m.authorization.lock().unwrap().as_bytes()),
        "mail bearer differs from this attempt's transport"
    );
}
async fn poll(
    State(m): State<Arc<Mail>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> axum::response::Response {
    authorized(&m, &headers);
    m.polls.lock().unwrap().push(std::time::Instant::now());
    if m.refuse_poll.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if m.hold_poll.load(Ordering::SeqCst) {
        m.poll_entered.notify_one();
        m.release_poll.notified().await;
    }
    assert!(aq_agent_client::mail::valid("MessageNodePoll", &request));
    Json(json!({"api_version":1,"attempt":request["attempt"],
        "deliveries":*m.batch.lock().unwrap()}))
    .into_response()
}
async fn ack(
    State(m): State<Arc<Mail>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> axum::response::Response {
    authorized(&m, &headers);
    assert!(aq_agent_client::mail::valid("MessageNodeAck", &request));
    m.acks.lock().unwrap().push(request.clone());
    if m.refuse_ack.load(Ordering::SeqCst) && request["disposition"] != "received_by_node" {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    m.acked.notify_one();
    Json(
        json!({"api_version":1,"operation_id":request["operation_id"],
        "delivery_id":request["delivery_id"],"attempt":request["attempt"],
        "disposition":request["disposition"]}),
    )
    .into_response()
}
async fn inbox(State(m): State<Arc<Mail>>, Json(request): Json<Value>) -> Json<Value> {
    assert!(aq_agent_client::mail::valid("MessageInbox", &request));
    let mut page = fixture("mailbox-page");
    page["recipient"] = request["recipient"].clone();
    page["messages"] = json!(
        m.batch
            .lock()
            .unwrap()
            .iter()
            .filter(|delivery| delivery["recipient"] == request["recipient"])
            .map(|delivery| {
                let mut message = fixture("mailbox-page")["messages"][0].clone();
                for key in ["message_id", "recipient", "body", "payload_digest", "sender"] {
                    message[key] = delivery[key].clone();
                }
                if let Some(ack) = m.acks.lock().unwrap().iter().rev().find(|ack| ack["delivery_id"] == delivery["delivery_id"]) {
                    message["delivery"] = json!({"attempt_id":ack["attempt"]["attempt_id"], "disposition":ack["disposition"]});
                }
                message
            })
            .collect::<Vec<_>>()
    );
    assert!(aq_agent_client::mail::valid("MessageInboxResponse", &page));
    Json(page)
}
struct Rig {
    f: support::Fixture,
    http: RunnerHttp,
    mail: Arc<Mail>,
    server: tokio::task::JoinHandle<()>,
}
impl Rig {
    async fn new() -> Self {
        let mut f = support::Fixture::new(false, 15_000);
        let files = private::RunnerFiles::create(&f.dir.path().join("private")).unwrap();
        files
            .write_secret("permit.json", &serde_json::to_vec(&f.permit).unwrap())
            .unwrap();
        let mail = Arc::new(Mail {
            authorization: Mutex::new(format!("Bearer {}", f.permit.credential.expose())),
            ..Mail::default()
        });
        let router = Router::new()
            .route("/v2/worker/messages/poll", post(poll))
            .route("/v2/worker/messages/ack", post(ack))
            .route("/v1/agent/messages/inbox", post(inbox))
            .with_state(mail.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        f.worker.server_url = origin.clone();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let http = RunnerHttp::for_execution(&origin, &files.root().join("permit.json"), &f.frozen)
            .unwrap();
        Self {
            f,
            http,
            mail,
            server,
        }
    }
    fn open(&self) -> MailLoop {
        MailLoop::open(self.http.clone(), &self.f.dir.path().join("mail")).unwrap()
    }
    fn serve(&self, batch: Vec<Value>) {
        *self.mail.batch.lock().unwrap() = batch;
    }
    fn acks(&self) -> Vec<(Value, Value)> {
        let acks = self.mail.acks.lock().unwrap();
        acks.iter()
            .map(|a| (a["delivery_id"].clone(), a["disposition"].clone()))
            .collect()
    }
}
/// A qualified boundary stand-in recording every injection it is handed.
struct Sink {
    ready: bool,
    outcome: Injection,
    seen: Vec<Value>,
    journal: Option<std::path::PathBuf>,
}
impl Sink {
    fn new() -> Self {
        Self {
            ready: true,
            outcome: Injection::Handed,
            seen: vec![],
            journal: None,
        }
    }
    async fn poll(&mut self, mail: &mut MailLoop) -> anyhow::Result<Vec<(Uuid, &'static str)>> {
        mail.poll_once(AttemptInput::Accepting, Delivery::Native(self))
            .await
    }
    fn ids(&self) -> Vec<Value> {
        self.seen.iter().map(|d| d["delivery_id"].clone()).collect()
    }
}
impl SafeBoundary for Sink {
    fn ready(&mut self) -> bool {
        self.ready
    }
    fn inject(&mut self, delivery: &Value) -> Injection {
        if let Some(journal) = &self.journal {
            let id = delivery["delivery_id"].as_str().unwrap();
            for stage in ["received", "receipt-acked", "intent"] {
                assert!(
                    journal.join(format!("{id}.{stage}.json")).is_file(),
                    "{stage} must precede injection"
                );
            }
        }
        self.seen.push(delivery.clone());
        self.outcome
    }
}

#[tokio::test]
async fn message_delivered_once_across_runner_restart() {
    let rig = Rig::new().await;
    let mut sink = Sink::new();
    sink.journal = Some(rig.f.dir.path().join("mail"));
    // Loop A hands D1 to the qualified boundary exactly once.
    let mut a = rig.open();
    rig.serve(vec![delivery(1, 'a')]);
    let acked = sink.poll(&mut a).await.unwrap();
    assert_eq!(acked, vec![(id(1), "handed_to_harness")]);
    assert_eq!(sink.ids(), vec![json!(id(1))]);
    assert_eq!(sink.seen[0]["body"], "Review é界🙂 safely.");
    drop(a);

    // Runner restart: the server replays D1 (received_by_node) alongside D2.
    let mut b = rig.open();
    let mut replayed = delivery(1, 'a');
    replayed["disposition"] = json!("received_by_node");
    rig.serve(vec![replayed.clone(), delivery(2, 'a')]);
    let acked = sink.poll(&mut b).await.unwrap();
    assert_eq!(acked, vec![(id(2), "handed_to_harness")]);
    assert_eq!(sink.ids(), vec![json!(id(1)), json!(id(2))]);

    // A crash after the injection intent and before its outcome is never
    // retried: it is acked delivery_unknown without touching the boundary.
    b.record_intent(id(3), Uuid::from_u128(0x503), &"a".repeat(64))
        .unwrap();
    drop(b);
    let mut b = rig.open();
    rig.serve(vec![replayed.clone(), delivery(2, 'a'), delivery(3, 'a')]);
    let acked = sink.poll(&mut b).await.unwrap();
    assert_eq!(acked, vec![(id(3), "delivery_unknown")]);
    assert_eq!(sink.seen.len(), 2);

    // A full replay of journaled, acked deliveries delivers and acks nothing.
    let acked = sink.poll(&mut b).await.unwrap();
    assert!(acked.is_empty());
    assert_eq!(sink.seen.len(), 2);
    assert_eq!(rig.acks().len(), 6);

    // A lost ack response: the outcome is journaled, so the restarted loop
    // re-acks the same operation and disposition instead of re-delivering.
    rig.mail.refuse_ack.store(true, Ordering::SeqCst);
    rig.serve(vec![delivery(4, 'a')]);
    assert!(sink.poll(&mut b).await.is_err());
    assert_eq!(sink.seen.len(), 3);
    rig.mail.refuse_ack.store(false, Ordering::SeqCst);
    drop(b);
    let mut c = rig.open();
    let acked = sink.poll(&mut c).await.unwrap();
    assert_eq!(acked, vec![(id(4), "handed_to_harness")]);
    assert_eq!(sink.seen.len(), 3);
    let acks = rig.mail.acks.lock().unwrap().clone();
    assert_eq!(acks[7]["operation_id"], acks[8]["operation_id"]);
    assert_eq!(acks[8]["disposition"], "handed_to_harness");

    // The same delivery_id replayed with a different digest is refused and
    // nothing in that batch is delivered or acked.
    rig.serve(vec![delivery(5, 'a'), delivery(1, 'b')]);
    assert!(sink.poll(&mut c).await.is_err());
    assert_eq!(sink.seen.len(), 3);
    assert_eq!(rig.acks().len(), 9);
    rig.server.abort();
}

#[tokio::test]
async fn mail_inbox_mode_and_rejecting_attempt() {
    let rig = Rig::new().await;
    let mut mail = rig.open();
    // Inbox mode: the agent reads it with `aq-agent message inbox`.
    rig.serve(vec![delivery(1, 'a')]);
    let acked = mail
        .poll_once(AttemptInput::Accepting, Delivery::Inbox)
        .await
        .unwrap();
    assert_eq!(acked, vec![(id(1), "received_by_node")]);
    // A stopped or suspending attempt never injects new mail.
    let mut sink = Sink::new();
    rig.serve(vec![delivery(2, 'a')]);
    let acked = mail
        .poll_once(AttemptInput::Rejecting, Delivery::Native(&mut sink))
        .await
        .unwrap();
    assert_eq!(acked, vec![(id(2), "stale")]);
    // A boundary that is not ready defers: receipt only, no intent, and the
    // next replay at a ready boundary hands it over once.
    sink.ready = false;
    rig.serve(vec![delivery(3, 'a')]);
    let acked = sink.poll(&mut mail).await.unwrap();
    assert_eq!(acked, vec![(id(3), "received_by_node")]);
    let acked = sink.poll(&mut mail).await.unwrap();
    assert!(acked.is_empty(), "receipt is acked once while deferred");
    sink.ready = true;
    let acked = sink.poll(&mut mail).await.unwrap();
    assert_eq!(acked, vec![(id(3), "handed_to_harness")]);
    // An uncertain injection is reported once and never retried.
    sink.outcome = Injection::Unknown;
    rig.serve(vec![delivery(3, 'a'), delivery(4, 'a')]);
    let acked = sink.poll(&mut mail).await.unwrap();
    assert_eq!(acked, vec![(id(4), "delivery_unknown")]);
    assert_eq!(sink.ids(), vec![json!(id(3)), json!(id(4))]);
    assert!(sink.seen.iter().all(|d| d["delivery_id"] != json!(id(1))));
    rig.server.abort();
}

// This transport keeps the real execution owner alive while its delegated HTTP
// client serves mail. Renewal is held to prove mail cannot queue behind it.
struct Running {
    http: RunnerHttp,
    central: support::Central,
    renewing: Arc<tokio::sync::Notify>,
}
impl aq_worker::native::runner::sandbox::RunnerTransport for Running {
    fn authority_client(&self) -> Option<RunnerHttp> {
        Some(self.http.clone())
    }
    fn preflight(&mut self, worker: &aq_worker::config::WorkerConfig) -> anyhow::Result<()> {
        self.central.preflight(worker)
    }
    fn renew<'a>(
        &'a mut self,
        worker: &'a aq_worker::config::WorkerConfig,
        request: &'a aq_admission_sandbox::sandbox::RunnerRenewalRequest,
        nonce: Uuid,
    ) -> aq_worker::native::runner::sandbox::TransportFuture<
        'a,
        aq_worker::native::runner::sandbox::RenewalOutcome,
    > {
        self.renewing.notify_one();
        self.central.renew(worker, request, nonce)
    }
    fn retain<'a>(
        &'a mut self,
        worker: &'a aq_worker::config::WorkerConfig,
        stopped: &'a aq_worker::native::runner::sandbox::StoppedAttempt,
    ) -> aq_worker::native::runner::sandbox::TransportFuture<
        'a,
        aq_worker::native::runner::sandbox::RetentionReceipts,
    > {
        self.central.retain(worker, stopped)
    }
    fn finished<'a>(
        &'a mut self,
        worker: &'a aq_worker::config::WorkerConfig,
        retained: &'a aq_worker::native::runner::sandbox::RetainedAttempt,
    ) -> aq_worker::native::runner::sandbox::TransportFuture<
        'a,
        aq_worker::native::runner::sandbox::FinishedReceipt,
    > {
        self.central.finished(worker, retained)
    }
}

#[tokio::test]
async fn running_attempt_polls_mail_while_renewal_is_held_and_rejects_on_stop() {
    use aq_worker::native::runner::sandbox::{RunOptions, RunOutcome, run};
    let mut rig = Rig::new().await;
    rig.f.adapter.hold = true;
    let renewing = Arc::new(tokio::sync::Notify::new());
    let mut transport = Running {
        http: rig.http.clone(),
        central: support::Central::new(support::Mode::Stall),
        renewing: renewing.clone(),
    };
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let mut recipient = fixture("immutable-session-send")["recipient"].clone();
    let aq_session_protocol::SessionIdentity::Remote {
        attempt_id,
        session_id,
        assignment_generation,
        ..
    } = rig.f.frozen.authority.grant.binding.session
    else {
        panic!("remote attempt")
    };
    recipient["attempt_id"] = json!(attempt_id);
    recipient["session_id"] = json!(session_id);
    recipient["generation"] = json!(assignment_generation);
    let session = async {
        let started = rig.f.dir.path().join("sandbox-run/started.json");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !started.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            renewing.notified().await;
            // Send after Running with the renewal request held.
            let mut message = delivery(1, 'a');
            message["recipient"] = recipient.clone();
            message["sender"] = json!({"kind":"system","component":"execution_deadline"});
            message["body"] = json!(SYNTHETIC_DEADLINE_NOTICE);
            rig.serve(vec![message]);
            rig.mail.acked.notified().await;
        })
        .await
        .expect("running attempt never acknowledged mail");
        assert_eq!(rig.acks(), vec![(json!(id(1)), json!("received_by_node"))]);
        let journal = rig.f.dir.path().join("sandbox-run/mail");
        assert!(journal.join(format!("{}.received.json", id(1))).is_file());
        // Inbox delivery acknowledges receipt without consuming the stored body.
        let page: Value = reqwest::Client::new()
            .post(format!(
                "{}/v1/agent/messages/inbox",
                rig.f.worker.server_url
            ))
            .json(&{
                let mut request = fixture("exclusive-thread-cursor");
                request["recipient"] = recipient.clone();
                request
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            page["messages"][0]["message_id"],
            json!(Uuid::from_u128(0x501))
        );
        assert_eq!(
            page["messages"][0]["sender"],
            json!({"kind":"system","component":"execution_deadline"})
        );
        assert_eq!(page["messages"][0]["body"], SYNTHETIC_DEADLINE_NOTICE);
        assert_eq!(
            page["messages"][0]["delivery"]["disposition"],
            "received_by_node"
        );
        rig.serve(vec![delivery(2, 'a')]);
        stop.send(true).unwrap();
    };
    let (outcome, ()) = tokio::join!(
        run(
            &rig.f.worker,
            &rig.f.frozen,
            rig.f.permit.clone(),
            rig.f.dir.path(),
            &rig.f.local,
            &rig.f.adapter,
            &mut transport,
            shutdown,
            RunOptions {
                renewal_interval: std::time::Duration::from_millis(50)
            },
        ),
        session
    );
    assert!(matches!(
        outcome.unwrap(),
        RunOutcome::Preserved {
            reason: "cancelled",
            stop_proven: true
        }
    ));
    assert!(rig.acks().contains(&(json!(id(2)), json!("stale"))));
    assert!(transport.central.renewals > 0);
    rig.server.abort();
}

#[tokio::test]
async fn node_mail_recovers_after_poll_error_with_backoff() {
    let rig = Rig::new().await;
    *rig.mail.authorization.lock().unwrap() = format!("Bearer {}", rig.f.worker.credential);
    let client = aq_worker::native::http::NativeClient::from_config(&rig.f.worker).unwrap();
    let mut mail = MailLoop::for_node(
        client,
        rig.f.frozen.authority.grant.binding.session.clone(),
        &rig.f.dir.path().join("node-mail"),
    )
    .unwrap();
    rig.mail.refuse_poll.store(true, Ordering::SeqCst);
    rig.serve(vec![delivery(1, 'a')]);
    let driving = mail.run_inbox(|| AttemptInput::Accepting);
    let recovery = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !rig.mail.polls.lock().unwrap().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            rig.mail.refuse_poll.store(false, Ordering::SeqCst);
            rig.mail.acked.notified().await;
        })
        .await
        .expect("mail did not recover");
        let polls = rig.mail.polls.lock().unwrap();
        assert!(polls.len() >= 2);
        assert!(polls[1].duration_since(polls[0]) >= std::time::Duration::from_secs(2));
        assert_eq!(rig.acks(), vec![(json!(id(1)), json!("received_by_node"))]);
    };
    tokio::select! { () = driving => unreachable!(), () = recovery => {} }
    // Re-adoption changes the node boot, but keeps this host's journal. A
    // pre-crash intent is reported as unknown under the new boot, never injected.
    mail.record_intent(id(2), Uuid::from_u128(0x502), &"a".repeat(64))
        .unwrap();
    drop(mail);
    let mut session = rig.f.frozen.authority.grant.binding.session.clone();
    let boot = Uuid::new_v4();
    if let aq_session_protocol::SessionIdentity::Remote { boot_id, .. } = &mut session {
        *boot_id = boot;
    }
    let client = aq_worker::native::http::NativeClient::from_config(&rig.f.worker).unwrap();
    let mut resumed =
        MailLoop::for_node(client, session, &rig.f.dir.path().join("node-mail")).unwrap();
    rig.serve(vec![delivery(2, 'a')]);
    let mut sink = Sink::new();
    assert_eq!(
        sink.poll(&mut resumed).await.unwrap(),
        vec![(id(2), "delivery_unknown")]
    );
    assert!(sink.seen.is_empty());
    assert_eq!(
        rig.mail.acks.lock().unwrap().last().unwrap()["identity"]["boot_id"],
        json!(boot)
    );
    rig.server.abort();
}

#[test]
fn production_attempt_paths_drive_mail_without_test_feature_gates() {
    let contract: Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-agent-api-0.1.0/artifacts/openapi.json"
    ))
    .unwrap();
    for path in ["/v2/worker/messages/poll", "/v2/worker/messages/ack"] {
        assert_eq!(
            contract["paths"][path]["post"]["security"],
            json!([{"NodeRecoveryBearer":[]}])
        );
    }
    // Guard the original regression: a tested MailLoop that no runtime calls.
    for source in [
        include_str!("../src/native/runner/codex/running.rs"),
        include_str!("../src/native/runner/sandbox/execution.rs"),
        include_str!("../src/native/runner/readoption.rs"),
    ] {
        assert!(source.contains("mail.run_inbox("));
        assert!(source.contains("mail.reject_pending().await"));
    }
}

#[tokio::test]
async fn suspension_during_a_held_poll_rejects_the_returned_delivery() {
    let rig = Rig::new().await;
    let gate =
        aq_node_service::agent_checkpoint::InputGate::new(rig.f.dir.path().join("suspension"))
            .unwrap();
    assert!(!gate.quiescing().unwrap());
    rig.serve(vec![delivery(1, 'a')]);
    rig.mail.hold_poll.store(true, Ordering::SeqCst);
    let mut mail = rig.open();
    let driving = mail.run_inbox(|| {
        if gate.quiescing().unwrap() {
            AttemptInput::Rejecting
        } else {
            AttemptInput::Accepting
        }
    });
    let suspend = async {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            rig.mail.poll_entered.notified().await;
            gate.close().unwrap();
            rig.mail.release_poll.notify_one();
            rig.mail.acked.notified().await;
        })
        .await
        .unwrap();
        assert_eq!(rig.acks(), vec![(json!(id(1)), json!("stale"))]);
    };
    tokio::select! { () = driving => unreachable!(), () = suspend => {} }
    rig.server.abort();
}

#[tokio::test]
async fn system_notices_share_the_mail_boundary_and_restart_fence() {
    let rig = Rig::new().await;
    let mut deadline = delivery(1, 'a');
    deadline["sender"] = json!({"kind":"system","component":"execution_deadline"});
    deadline["body"] = json!(SYNTHETIC_DEADLINE_NOTICE);
    let mut stall = delivery(2, 'b');
    stall["sender"] = stall_sender();
    stall["body"] = json!("Please report progress now.");
    let mut owner = delivery(3, 'c');
    owner["sender"] = json!({"kind":"owner","user_id":Uuid::from_u128(1)});
    let session = delivery(4, 'd');
    let mut supervisor = delivery(5, 'e');
    supervisor["sender"] = json!({"kind":"central_supervisor","actor_id":Uuid::from_u128(1),
        "generation":1,"session_id":Uuid::from_u128(2),"conversation_id":Uuid::from_u128(3)});
    let expected = vec![deadline, stall, owner, session, supervisor];
    rig.serve(expected.clone());
    let mut sink = Sink::new();
    sink.journal = Some(rig.f.dir.path().join("mail"));
    sink.ready = false;
    let mut mail = rig.open();
    assert_eq!(sink.poll(&mut mail).await.unwrap().len(), 5);
    assert!(sink.seen.is_empty());
    drop(mail);
    let mut mail = rig.open();
    sink.ready = true;
    assert_eq!(
        sink.poll(&mut mail).await.unwrap(),
        (1..=5)
            .map(|n| (id(n), "handed_to_harness"))
            .collect::<Vec<_>>()
    );
    // The boundary receives the original envelopes, including bodies and
    // owner/session/supervisor sender bytes, without substitution or rewording.
    assert_eq!(sink.seen, expected);
    drop(mail);
    let mut mail = rig.open();
    assert!(sink.poll(&mut mail).await.unwrap().is_empty());
    assert_eq!(sink.seen, expected);

    // An interrupted system injection has the same durable no-retry fence.
    let mut interrupted = delivery(6, 'a');
    interrupted["sender"] = json!({"kind":"system","component":"execution_deadline"});
    mail.record_intent(id(6), Uuid::from_u128(0x506), &"a".repeat(64))
        .unwrap();
    drop(mail);
    let mut mail = rig.open();
    rig.serve(vec![interrupted]);
    assert_eq!(
        sink.poll(&mut mail).await.unwrap(),
        vec![(id(6), "delivery_unknown")]
    );
    assert_eq!(sink.seen, expected);
    rig.server.abort();
}

/// node_poll deliveries copied from aq-server 7fdf769a (task 40cab3fa merged);
/// see the fixture's `source` for each file:line.
fn server_system_deliveries() -> Vec<Value> {
    let server: Value = serde_json::from_str(include_str!(
        "../../aq-agent-client/tests/fixtures/aq-server-system-mail.json"
    ))
    .unwrap();
    server["deliveries"].as_array().unwrap().clone()
}

#[tokio::test]
async fn merged_server_system_notices_are_injected_verbatim_and_unknown_refused_per_item() {
    let rig = Rig::new().await;
    let server = server_system_deliveries();
    let mut question = delivery(3, 'c');
    question["sender"] = json!({"kind":"system","component":"question_answer"});
    let mut owner = delivery(4, 'd');
    owner["sender"] = json!({"kind":"owner","user_id":Uuid::from_u128(1)});
    let mut batch = server.clone();
    batch.extend([question, owner.clone()]);
    rig.serve(batch);
    let mut sink = Sink::new();
    sink.journal = Some(rig.f.dir.path().join("mail"));
    let mut mail = rig.open();
    let acked = sink.poll(&mut mail).await.unwrap();
    assert_eq!(acked.len(), 4);
    for d in &server {
        let id: Uuid = d["delivery_id"].as_str().unwrap().parse().unwrap();
        assert!(acked.contains(&(id, "handed_to_harness")), "{acked:?}");
    }
    assert!(acked.contains(&(id(3), "stale")));
    assert!(acked.contains(&(id(4), "handed_to_harness")));
    let mut expected = server;
    expected.push(owner);
    // The boundary gets the server envelopes byte for byte.
    assert_eq!(sink.seen, expected);
    let outcome: Value = serde_json::from_slice(
        &std::fs::read(
            rig.f
                .dir
                .path()
                .join(format!("mail/{}.outcome.json", id(3))),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(outcome["refusal"], "unknown_system_component");
    rig.server.abort();
}

#[tokio::test]
async fn invalid_senders_are_journaled_and_refused_individually() {
    let rig = Rig::new().await;
    let invalid = [
        json!({"kind":"system","component":"future_component"}),
        json!({"kind":"system"}),
        json!({"kind":"system","component":42}),
        json!({"kind":"system","component":"execution_deadline","extra":true}),
        Value::Null,
        json!({"kind":"owner"}),
        json!({"kind":"session","binding":{}}),
        json!({"kind":"central_supervisor","generation":0}),
    ];
    let mut batch = vec![delivery(1, 'a')];
    for (index, sender) in invalid.into_iter().enumerate() {
        let mut item = delivery(index as u128 + 2, 'b');
        item["sender"] = sender;
        batch.push(item);
    }
    let mut missing = delivery(10, 'c');
    missing.as_object_mut().unwrap().remove("sender");
    batch.push(missing);
    let mut owner = delivery(11, 'd');
    owner["sender"] = json!({"kind":"owner","user_id":Uuid::from_u128(1)});
    batch.push(owner);
    rig.serve(batch);
    let mut sink = Sink::new();
    let mut mail = rig.open();
    let acked = sink.poll(&mut mail).await.unwrap();
    assert_eq!(acked.len(), 11);
    assert_eq!(sink.ids(), vec![json!(id(1)), json!(id(11))]);
    for n in 2..=10 {
        // `stale` is the server's existing terminal rejection receipt.
        assert!(acked.contains(&(id(n), "stale")));
        let dir = rig.f.dir.path().join("mail");
        let outcome: Value = serde_json::from_slice(
            &std::fs::read(dir.join(format!("{}.outcome.json", id(n)))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            outcome["refusal"],
            if n == 2 {
                "unknown_system_component"
            } else {
                "malformed_sender"
            }
        );
        assert!(dir.join(format!("{}.acked.json", id(n))).is_file());
        assert!(!dir.join(format!("{}.intent.json", id(n))).exists());
    }
    drop(mail);
    let mut mail = rig.open();
    assert!(sink.poll(&mut mail).await.unwrap().is_empty());
    assert_eq!(sink.seen.len(), 2);
    rig.server.abort();
}

#[tokio::test]
async fn invalid_system_sender_does_not_relax_other_envelope_validation() {
    let rig = Rig::new().await;
    let mut item = delivery(2, 'b');
    item["sender"] = json!({"kind":"system","component":"future_component"});
    item["body"] = json!(42);
    rig.serve(vec![delivery(1, 'a'), item]);
    let mut sink = Sink::new();
    assert!(sink.poll(&mut rig.open()).await.is_err());
    assert!(sink.seen.is_empty());
    assert!(rig.acks().is_empty());
    rig.server.abort();
}

#[tokio::test]
async fn system_notices_use_the_production_inbox_path_once() {
    let rig = Rig::new().await;
    let mut expected = vec![
        delivery(1, 'a'),
        delivery(2, 'b'),
        delivery(3, 'c'),
        delivery(4, 'd'),
    ];
    expected[0]["sender"] = json!({"kind":"system","component":"execution_deadline"});
    expected[0]["body"] = json!(SYNTHETIC_DEADLINE_NOTICE);
    expected[1]["sender"] = stall_sender();
    expected[2]["sender"] = json!({"kind":"owner","user_id":Uuid::from_u128(1)});
    rig.serve(expected.clone());
    let mut mail = rig.open();
    assert_eq!(
        mail.poll_once(AttemptInput::Accepting, Delivery::Inbox)
            .await
            .unwrap(),
        (1..=4)
            .map(|n| (id(n), "received_by_node"))
            .collect::<Vec<_>>()
    );
    // Production keeps the complete stored message available over the agent
    // channel; receipt does not consume or rewrite the server's notice body.
    let page: Value = reqwest::Client::new()
        .post(format!(
            "{}/v1/agent/messages/inbox",
            rig.f.worker.server_url
        ))
        .json(&fixture("exclusive-thread-cursor"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(aq_agent_client::mail::valid("MessageInboxResponse", &page));
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    for (message, original) in messages.iter().zip(&expected) {
        for key in ["message_id", "sender", "body", "payload_digest"] {
            assert_eq!(message[key], original[key]);
        }
        assert_eq!(message["delivery"]["disposition"], "received_by_node");
    }
    drop(mail);
    let mut mail = rig.open();
    assert!(
        mail.poll_once(AttemptInput::Accepting, Delivery::Inbox)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(rig.acks().len(), 4);
    for n in 1..=4 {
        let dir = rig.f.dir.path().join("mail");
        assert!(dir.join(format!("{}.acked.json", id(n))).is_file());
        assert!(!dir.join(format!("{}.intent.json", id(n))).exists());
    }
    rig.server.abort();
}
