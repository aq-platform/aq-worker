use super::*;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

pub(super) struct Peer {
    expected_query: Value,
    reply: Mutex<Value>,
    status: StatusCode,
    outboxes: Vec<Outbox>,
    replayed: Mutex<Vec<Kind>>,
    stopped_evidence: Option<Value>,
    lose_stopped_reply: bool,
    reads: AtomicUsize,
    probes: AtomicUsize,
}

fn server_digest(value: &impl Serialize) -> String {
    Digest::of(&serde_json::to_vec(value).unwrap())
        .as_str()
        .to_owned()
}

impl Peer {
    pub(super) fn new(plan: &Plan, missing: &[Kind]) -> Self {
        let binding = &plan.binding;
        let stopped = &plan.outboxes[0];
        let result = &plan.outboxes[1];
        let report = aq_admission::result_record::decode_report(&result.bytes).unwrap();
        // The server reconstructs the original field order from retained typed JSON.
        use aq_phase_terminal_protocol::{self as frozen, refresh_v1 as refresh};
        let (started_digest, stopped_digest) =
            match frozen::decode_started_request(&plan.started_request) {
                Ok(request) => (
                    server_digest(&request),
                    server_digest(&frozen::decode_stopped_request(&stopped.bytes).unwrap()),
                ),
                Err(_) => (
                    server_digest(&refresh::decode_started_request(&plan.started_request).unwrap()),
                    server_digest(&refresh::decode_stopped_request(&stopped.bytes).unwrap()),
                ),
            };
        let result_digest = server_digest(&report);
        Self {
            expected_query: json!({
                "contract": "receipt-inventory-v2",
                "machine_id": binding.machine_key,
                "node_id": binding.node_id,
                "boot_id": binding.boot_id,
                "items": [{
                    "attempt_id": binding.attempt_id,
                    "generation": binding.generation,
                    "slot": binding.slot,
                    "stopped_digest": stopped_digest,
                    "result": {
                        "report_id": report.report_id,
                        "body_digest": result_digest,
                        "pushed_ref": result.headers[0].1,
                        "pushed_head": result.headers[1].1,
                    },
                    "outbox": [
                        {"local_seq": plan.started_sequence, "kind": "started", "digest": started_digest},
                        {"local_seq": stopped.sequence, "kind": "stopped", "digest": stopped_digest},
                        {"local_seq": result.sequence, "kind": "result", "digest": result_digest},
                    ],
                }],
            }),
            reply: Mutex::new(json!({
                "contract": "receipt-inventory-v2",
                "items": [{
                    "attempt_id": binding.attempt_id,
                    "generation": binding.generation,
                    "status": if missing.is_empty() { "complete" } else { "missing" },
                    "missing": {
                        "stopped": missing.contains(&Kind::Stopped),
                        "result": missing.contains(&Kind::Result),
                        "outbox_local_seqs": plan.outboxes.iter().filter(|o| missing.contains(&o.kind)).map(|o| o.sequence).collect::<Vec<_>>(),
                    },
                    "refusal": null,
                    "started": {
                        "request_digest": started_digest,
                        "ack_digest": Digest::of(&plan.started_receipt),
                        "ack_body_b64": STANDARD.encode(&plan.started_receipt),
                    },
                    "release": if missing.contains(&Kind::Stopped) {
                        json!({"state": "held", "at_ms": null})
                    } else {
                        json!({"state": "released", "at_ms": null})
                    },
                    "handoff": if missing.contains(&Kind::Result) {
                        json!({"state": "none", "report_id": null})
                    } else {
                        json!({"state": "delivered", "report_id": report.report_id})
                    },
                }],
            })),
            status: StatusCode::OK,
            outboxes: plan.outboxes.clone(),
            replayed: Mutex::new(vec![]),
            stopped_evidence: None,
            lose_stopped_reply: false,
            reads: AtomicUsize::new(0),
            probes: AtomicUsize::new(0),
        }
    }

    fn accept(&self, index: usize, body: Bytes) -> Vec<u8> {
        let outbox = &self.outboxes[index];
        assert_eq!(&body[..], outbox.bytes);
        self.replayed.lock().unwrap().push(outbox.kind);
        let item = &mut self.reply.lock().unwrap()["items"][0];
        let missing = &mut item["missing"];
        let seqs = missing["outbox_local_seqs"].as_array_mut().unwrap();
        assert!(
            seqs.contains(&json!(outbox.sequence)),
            "only missing outboxes are replayed"
        );
        seqs.retain(|seq| *seq != json!(outbox.sequence));
        let complete = seqs.is_empty();
        match outbox.kind {
            Kind::Stopped => {
                missing["stopped"] = json!(false);
                if let Some(evidence) = &self.stopped_evidence {
                    item["stopped"] = evidence.clone();
                }
                item["release"] = json!({"state": "released", "at_ms": 531});
            }
            Kind::Result => {
                assert_eq!(missing["stopped"], false);
                missing["result"] = json!(false);
                item["handoff"] = json!({
                    "state": "delivered",
                    "report_id": self.expected_query["items"][0]["result"]["report_id"],
                });
            }
        }
        if complete {
            item["status"] = json!("complete");
        }
        outbox.receipt.clone()
    }
}

mod restored;

struct EnrolledPeer {
    peer: Arc<Peer>,
    bearer: String,
    access_id: String,
    access_secret: String,
    advertise_v2: bool,
}

impl EnrolledPeer {
    fn check_auth(&self, headers: &HeaderMap) {
        assert!(headers["authorization"] == self.bearer);
        assert!(headers["cf-access-client-id"] == self.access_id);
        assert!(headers["cf-access-client-secret"] == self.access_secret);
    }
}

pub(super) struct Server {
    worker: WorkerConfig,
    peer: Arc<Peer>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    pub(super) async fn start(plan: &Plan, peer: Peer, advertise_v2: bool) -> Self {
        let peer = Arc::new(peer);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let worker = WorkerConfig {
            server_url: format!("http://{}", listener.local_addr().unwrap()),
            node_id: plan.binding.node_id,
            credential: Uuid::new_v4().to_string(),
            cf_client_id: Some(Uuid::new_v4().to_string()),
            cf_client_secret: Some(Uuid::new_v4().to_string()),
        };
        let app = Router::new()
            .route("/v1/worker/probe", post(probe))
            .route("/v1/worker/profiled-v2/receipt-inventory", post(inventory))
            .route("/v1/worker/profiled-v2/stopped", post(stopped))
            .route("/v1/worker/profiled/results", post(result))
            .with_state(Arc::new(EnrolledPeer {
                peer: peer.clone(),
                bearer: format!("Bearer {}", worker.credential),
                access_id: worker.cf_client_id.clone().unwrap(),
                access_secret: worker.cf_client_secret.clone().unwrap(),
                advertise_v2,
            }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { worker, peer, task }
    }

    pub(super) fn client(&self) -> client::EnrolledClient {
        client::EnrolledClient::new(&self.worker).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn probe(
    State(state): State<Arc<EnrolledPeer>>,
    headers: HeaderMap,
    Json(request): Json<aq_protocol::ProbeRequest>,
) -> Json<Value> {
    state.check_auth(&headers);
    state.peer.probes.fetch_add(1, Ordering::Relaxed);
    let mut reply = json!({"nonce": request.nonce, "server_time": "2026-12-08T00:00:00Z"});
    if state.advertise_v2 {
        reply["capabilities"] = json!(["receipt_inventory_v2"]);
    }
    Json(reply)
}

async fn inventory(
    State(state): State<Arc<EnrolledPeer>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    state.check_auth(&headers);
    assert_eq!(request, state.peer.expected_query);
    assert!(state.peer.probes.load(Ordering::Relaxed) > 0);
    state.peer.reads.fetch_add(1, Ordering::Relaxed);
    (
        state.peer.status,
        Json(state.peer.reply.lock().unwrap().clone()),
    )
}

async fn stopped(
    State(state): State<Arc<EnrolledPeer>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    state.check_auth(&headers);
    assert_eq!(headers["aq-phase-terminal-api-version"], "1");
    let receipt = state.peer.accept(0, body);
    let body = if state.peer.lose_stopped_reply {
        axum::body::Body::from_stream(futures_util::stream::iter([Err::<Bytes, _>(
            std::io::Error::other("simulated lost Stopped reply"),
        )]))
    } else {
        axum::body::Body::from(receipt)
    };
    (
        [
            ("aq-phase-terminal-api-version", "1"),
            ("content-type", "application/json"),
        ],
        body,
    )
        .into_response()
}

async fn result(
    State(state): State<Arc<EnrolledPeer>>,
    headers: HeaderMap,
    body: Bytes,
) -> Vec<u8> {
    state.check_auth(&headers);
    for (name, value) in &state.peer.outboxes[1].headers {
        assert_eq!(&headers[*name], value);
    }
    state.peer.accept(1, body)
}

#[tokio::test]
async fn enrolled_inventory_replays_only_missing_receipts_and_rechecks_settlement() {
    for refresh in [false, true] {
        for missing in [&[Kind::Result][..], &[Kind::Stopped, Kind::Result]] {
            let plan = plan_fixture(refresh);
            let server = Server::start(&plan, Peer::new(&plan, missing), true).await;
            let report = recover(&server.client(), &plan, || Ok(())).await.unwrap();
            assert_eq!(report.replayed, missing);
            assert_eq!(report.journal_digest, Some(plan.journal_digest.clone()));
            assert!(report.receipts_verified && report.compute_released && report.delivery_handoff);
            let exported = serde_json::to_value(&report).unwrap();
            assert_eq!(
                exported["handoff"]["report_id"],
                server.peer.expected_query["items"][0]["result"]["report_id"]
            );
            if missing.contains(&Kind::Stopped) {
                assert_eq!(exported["release"]["at_ms"], 531);
            }
            let reads = 2 + 2 * missing.len();
            assert_eq!(server.peer.reads.load(Ordering::Relaxed), reads);
            assert_eq!(server.peer.probes.load(Ordering::Relaxed), 1);
            // A fresh enrolled client finds the receipts already present.
            let report = recover(&server.client(), &plan, || Ok(())).await.unwrap();
            assert!(report.replayed.is_empty());
            assert!(report.receipts_verified && report.compute_released && report.delivery_handoff);
            assert_eq!(server.peer.reads.load(Ordering::Relaxed), reads + 2);
            assert_eq!(server.peer.probes.load(Ordering::Relaxed), 2);
            assert_eq!(*server.peer.replayed.lock().unwrap(), missing);
        }
    }
}

#[tokio::test]
async fn enrolled_inventory_retry_skips_stopped_retained_after_a_lost_reply() {
    let plan = plan_fixture(false);
    let mut peer = Peer::new(&plan, &[Kind::Stopped, Kind::Result]);
    peer.lose_stopped_reply = true;
    let server = Server::start(&plan, peer, true).await;
    let failure = recover(&server.client(), &plan, || Ok(()))
        .await
        .unwrap_err();
    assert_eq!(reason(&failure), "recovery_transport_unknown");
    assert_eq!(*server.peer.replayed.lock().unwrap(), [Kind::Stopped]);

    let report = recover(&server.client(), &plan, || Ok(())).await.unwrap();
    assert_eq!(report.replayed, [Kind::Result]);
    assert!(report.compute_released && report.delivery_handoff);
    assert_eq!(
        *server.peer.replayed.lock().unwrap(),
        [Kind::Stopped, Kind::Result]
    );
}

#[tokio::test]
async fn enrolled_inventory_is_gated_by_probe_and_http_status() {
    let plan = plan_fixture(false);
    for (advertise, status, expected) in [
        (false, StatusCode::OK, "receipt_inventory_unsupported"),
        (true, StatusCode::NOT_FOUND, "receipt_inventory_unsupported"),
        (
            true,
            StatusCode::BAD_REQUEST,
            "receipt_inventory_invalid_request",
        ),
        (true, StatusCode::UNAUTHORIZED, "receipt_inventory_auth"),
        (true, StatusCode::FORBIDDEN, "receipt_inventory_auth"),
        (
            true,
            StatusCode::SERVICE_UNAVAILABLE,
            "receipt_inventory_backoff",
        ),
    ] {
        let mut peer = Peer::new(&plan, &[Kind::Result]);
        peer.status = status;
        let server = Server::start(&plan, peer, advertise).await;
        let failure = recover(&server.client(), &plan, || Ok(()))
            .await
            .err()
            .unwrap();
        assert_eq!(reason(&failure), expected);
        assert_eq!(
            server.peer.reads.load(Ordering::Relaxed),
            usize::from(advertise)
        );
        assert!(server.peer.replayed.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn enrolled_inventory_connection_failure_is_not_missing_evidence() {
    let plan = plan_fixture(false);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker = WorkerConfig {
        server_url: format!("http://{}", listener.local_addr().unwrap()),
        node_id: plan.binding.node_id,
        credential: Uuid::new_v4().to_string(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    // Close the probe connection before sending a response.
    let close = tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
    let failure = recover(
        &client::EnrolledClient::new(&worker).unwrap(),
        &plan,
        || Ok(()),
    )
    .await
    .err()
    .unwrap();
    close.await.unwrap();
    let report = &failure.downcast_ref::<RecoveryFailure>().unwrap().0;
    assert_eq!(report.reason, "receipt_inventory_transport");
    assert!(report.replayed.is_empty());
}

#[tokio::test]
async fn enrolled_inventory_refusals_stop_recovery() {
    let plan = plan_fixture(false);
    for (wire, expected) in [
        ("unknown_attempt", "server_evidence_missing"),
        ("generation_mismatch", "server_identity_conflict"),
        ("boot_mismatch", "server_identity_conflict"),
        ("slot_reassigned", "server_slot_reassigned"),
        ("node_scope_mismatch", "server_identity_conflict"),
        ("digest_mismatch", "server_receipt_conflict"),
        ("outbox_entry_unknown", "server_outbox_entry_unknown"),
        ("ambiguous_match", "server_evidence_ambiguous"),
    ] {
        let mut peer = Peer::new(&plan, &[Kind::Result]);
        peer.reply.get_mut().unwrap()["items"][0] = json!({
            "attempt_id": plan.binding.attempt_id,
            "generation": plan.binding.generation,
            "status": "refused",
            "refusal": wire,
            "missing": {"stopped": false, "result": false, "outbox_local_seqs": []},
            "started": null,
            "release": {"state": "none", "at_ms": null},
            "handoff": {"state": "none", "report_id": null},
        });
        let server = Server::start(&plan, peer, true).await;
        let failure = recover(&server.client(), &plan, || Ok(()))
            .await
            .err()
            .unwrap();
        assert_eq!(reason(&failure), expected);
        assert_eq!(server.peer.reads.load(Ordering::Relaxed), 1);
        assert!(server.peer.replayed.lock().unwrap().is_empty());
        let report = &failure.downcast_ref::<RecoveryFailure>().unwrap().0;
        assert_eq!(serde_json::to_value(report).unwrap()["refusal"], wire);
    }
}

#[tokio::test]
async fn enrolled_inventory_refuses_delivered_handoff_for_another_report() {
    let plan = plan_fixture(false);
    let mut peer = Peer::new(&plan, &[]);
    let item = &mut peer.reply.get_mut().unwrap()["items"][0];
    // A digest refusal from the server takes precedence over its settlement fields.
    item["status"] = json!("refused");
    item["refusal"] = json!("digest_mismatch");
    item["handoff"]["report_id"] = json!(Uuid::new_v4());
    let server = Server::start(&plan, peer, true).await;
    let failure = recover(&server.client(), &plan, || Ok(()))
        .await
        .err()
        .unwrap();
    assert_eq!(reason(&failure), "server_receipt_conflict");
    assert!(server.peer.replayed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn enrolled_inventory_rejects_uncorrelated_missing_records_and_started_evidence() {
    let plan = plan_fixture(false);
    for (path, changed, expected) in [
        (
            "/contract",
            json!("future-contract"),
            "receipt_inventory_unsupported",
        ),
        ("/items", json!([]), "server_evidence_missing"),
        (
            "/items/0/attempt_id",
            json!(Uuid::new_v4()),
            "server_identity_conflict",
        ),
        (
            "/items/0/generation",
            json!(plan.binding.generation + 1),
            "server_identity_conflict",
        ),
        (
            "/items/0/missing/outbox_local_seqs",
            json!([999]),
            "receipt_inventory_invalid_response",
        ),
        (
            "/items/0/missing/outbox_local_seqs",
            json!([12, 12]),
            "receipt_inventory_invalid_response",
        ),
        (
            "/items/0/missing/outbox_local_seqs",
            json!([7, 12]),
            "started_lineage_unverified",
        ),
        (
            "/items/0/started",
            Value::Null,
            "started_lineage_unverified",
        ),
        (
            "/items/0/started/ack_body_b64",
            Value::Null,
            "started_lineage_unverified",
        ),
        (
            "/items/0/started",
            json!({
                "request_digest": Digest::of(&plan.started_request),
                "ack_digest": null,
                "ack_body_b64": null,
            }),
            "started_lineage_unverified",
        ),
        (
            "/items/0/started/request_digest",
            json!(Digest::of(b"another Started")),
            "started_lineage_mismatch",
        ),
        (
            "/items/0/started/ack_digest",
            json!(Digest::of(b"another ack")),
            "started_lineage_mismatch",
        ),
        (
            "/items/0/started/ack_body_b64",
            json!(STANDARD.encode(b"another ack")),
            "started_lineage_mismatch",
        ),
        (
            "/items/0/handoff/report_id",
            json!(Uuid::new_v4()),
            "handoff_report_conflict",
        ),
    ] {
        let mut peer = Peer::new(&plan, &[Kind::Result]);
        *peer.reply.get_mut().unwrap().pointer_mut(path).unwrap() = changed;
        let server = Server::start(&plan, peer, true).await;
        let failure = recover(&server.client(), &plan, || Ok(()))
            .await
            .err()
            .unwrap();
        assert_eq!(reason(&failure), expected, "{path}");
        assert!(server.peer.replayed.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn enrolled_inventory_complete_still_requires_release_and_delivered_handoff() {
    let plan = plan_fixture(false);
    for (state_path, state, expected, compute_released) in [
        ("release", "held", "compute_release_held", false),
        ("handoff", "pending", "handoff_pending", true),
    ] {
        let mut peer = Peer::new(&plan, &[]);
        let item = &mut peer.reply.get_mut().unwrap()["items"][0];
        item[state_path]["state"] = json!(state);
        let server = Server::start(&plan, peer, true).await;
        let failure = recover(&server.client(), &plan, || Ok(()))
            .await
            .err()
            .unwrap();
        let report = &failure.downcast_ref::<RecoveryFailure>().unwrap().0;
        assert_eq!(report.reason, expected);
        assert!(report.receipts_verified);
        assert_eq!(report.compute_released, compute_released);
        assert!(server.peer.replayed.lock().unwrap().is_empty());
    }
}
