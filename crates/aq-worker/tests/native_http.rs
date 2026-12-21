//! Synthetic HTTP peers exercise exact published request/receipt correlation.
//! Actual owner authorization remains qualified in agent-q's PostgreSQL tests.
use aq_admission::{
    Digest, MaterialLease, RetainedArtifact, result_record, started, stopped,
    transport::{ArtifactFetch, DeliveryClock, MaterialDelivery, MaterialFetch, WorkerIdentity},
};
use aq_worker::{
    config::WorkerConfig,
    native::{
        ArtifactAssembly,
        http::{HttpStatus, NativeClient},
    },
};
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Semaphore;
use uuid::Uuid;

fn started_request() -> started::Request {
    started::decode_request(include_bytes!(
        "../../../vendor/aq-admission-0.1.6/artifacts/started.fixture.json"
    ))
    .unwrap()
}
#[test]
fn started_wire_keeps_pinned_shape_without_service_provisioning() {
    let value = serde_json::to_value(started_request()).unwrap();
    assert!(value.get("service_provisioning").is_none());
    let pinned: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-admission-0.1.6/artifacts/started.fixture.json"
    ))
    .unwrap();
    assert_eq!(value, pinned);
}
fn started_receipt(r: &started::Request) -> started::Receipt {
    started::Receipt {
        schema_version: 1,
        operation_id: r.operation_id,
        binding: r.binding.clone(),
        grant_id: r.grant_id,
        request_digest: r.digest().unwrap(),
        recorded_at_ms: 1500,
        authority_revision_at_record: 3,
    }
}
fn identity() -> WorkerIdentity {
    WorkerIdentity {
        node_id: Uuid::from_u128(11),
        boot_id: Uuid::from_u128(12),
    }
}
fn auth(headers: &HeaderMap) {
    assert_eq!(headers["authorization"], "Bearer synthetic-node-secret");
    assert_eq!(headers["cf-access-client-id"], "synthetic-access-id");
    assert_eq!(
        headers["cf-access-client-secret"],
        "synthetic-access-secret"
    );
}
struct Server {
    config: WorkerConfig,
    task: tokio::task::JoinHandle<()>,
}
impl Server {
    async fn new(router: Router) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            config: WorkerConfig {
                server_url: format!("http://{addr}"),
                node_id: identity().node_id,
                credential: "synthetic-node-secret".into(),
                cf_client_id: Some("synthetic-access-id".into()),
                cf_client_secret: Some("synthetic-access-secret".into()),
            },
            task,
        }
    }
    fn client(&self) -> NativeClient {
        NativeClient::from_config(&self.config).unwrap()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn artifact_fixture() -> (ArtifactFetch, RetainedArtifact, Vec<u8>) {
    let value: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-admission-0.1.6/artifacts/startup.fixture.json"
    ))
    .unwrap();
    let offer = aq_admission::startup::decode_native_offer(
        &serde_json::to_vec(&value["native_offer"]).unwrap(),
    )
    .unwrap();
    let descriptor = offer
        .offered
        .artifacts
        .iter()
        .find(|a| a.artifact == offer.startup.payload)
        .unwrap()
        .clone();
    let request = ArtifactFetch {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: identity(),
        binding: started_request().binding,
        artifact: descriptor.artifact.clone(),
        offset: 0,
        length: 262_144,
    };
    (
        request,
        descriptor,
        value["payload_utf8"].as_str().unwrap().as_bytes().to_vec(),
    )
}
fn octets(name: &str, metadata: &impl serde::Serialize, bytes: Vec<u8>) -> Response {
    let mut response = bytes.into_response();
    response
        .headers_mut()
        .insert("content-type", "application/octet-stream".parse().unwrap());
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    response.headers_mut().insert(
        axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
        URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(metadata).unwrap())
            .parse()
            .unwrap(),
    );
    response
}
/// The pushed ref and head each result request named.
static PUSHED: std::sync::Mutex<Vec<(Option<String>, Option<String>)>> =
    std::sync::Mutex::new(Vec::new());
async fn assert_stopped_and_result_receipts(client: &NativeClient) {
    let stop = stopped::decode_request(include_bytes!(
        "../../../vendor/aq-admission-0.1.6/artifacts/stopped.fixture.json"
    ))
    .unwrap();
    client.stopped(&stop).await.unwrap();
    let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-admission-0.1.6/artifacts/result-record.fixture.json"
    ))
    .unwrap();
    let report = serde_json::from_value(fixture["report"].clone()).unwrap();
    let expected: result_record::Receipt =
        serde_json::from_value(fixture["receipt"].clone()).unwrap();
    assert_eq!(
        client
            .report(
                &report,
                &expected.expected_outcome,
                &expected.stopped_receipt,
                vec![
                    ("AQ-Pushed-Ref", "refs/heads/aq/t".into()),
                    ("AQ-Pushed-Head", "a".repeat(40))
                ]
            )
            .await
            .unwrap()
            .disposition,
        result_record::Disposition::Recorded
    );
    let mut changed = expected.expected_outcome;
    changed.digest = Digest::of(b"different outcome");
    assert!(
        client
            .report(&report, &changed, &expected.stopped_receipt, vec![])
            .await
            .is_err()
    );
    // S6: the result request names the pushed ref and head; without one, neither.
    let seen = PUSHED.lock().unwrap().clone();
    let pushed = (Some("refs/heads/aq/t".to_owned()), Some("a".repeat(40)));
    assert_eq!(seen, [pushed, (None, None)]);
}
#[tokio::test]
async fn exact_native_started_stopped_result_receipts_and_stable_replay() {
    let calls = Arc::new(AtomicUsize::new(0));
    let started_calls = calls.clone();
    let server=Server::new(Router::new()
        .route("/v1/worker/profiled/register",post(|headers:HeaderMap,Json(r):Json<aq_admission::transport::TransportDocument>|async move {auth(&headers);r.validate().unwrap();Json(r)}))
        .route("/v1/worker/profiled/started",post(move|headers:HeaderMap,Json(r):Json<started::Request>| {let calls=started_calls.clone();async move {
            auth(&headers);assert_eq!(r.digest().unwrap(),started_request().digest().unwrap());calls.fetch_add(1,Ordering::SeqCst);Json(started_receipt(&r))}}))
        .route("/v1/worker/profiled/stopped",post(|headers:HeaderMap,Json(r):Json<stopped::Request>|async move {
            auth(&headers);r.validate().unwrap();Json(stopped::Receipt {schema_version:1,operation_id:r.evidence.stop_operation_id,
                binding:r.evidence.binding.clone(),grant_id:r.grant_id().unwrap(),request_digest:r.digest().unwrap(),recorded_at_ms:1500,authority_revision_at_record:4})}))
        .route("/v1/worker/profiled/results",post(|headers:HeaderMap,Json(r):Json<aq_admission::transport::ResultReport>|async move {
            auth(&headers);
            let named = |n: &str| headers.get(n).map(|v| v.to_str().unwrap().to_owned());
            PUSHED.lock().unwrap().push((named("aq-pushed-ref"), named("aq-pushed-head")));
            let fixture:serde_json::Value=serde_json::from_slice(include_bytes!("../../../vendor/aq-admission-0.1.6/artifacts/result-record.fixture.json")).unwrap();
            let receipt:result_record::Receipt=serde_json::from_value(fixture["receipt"].clone()).unwrap();receipt.validate_for(&r).unwrap();Json(receipt)}))).await;
    let client = server.client();
    let request = started_request();
    let registered = aq_admission::transport::Register {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: identity(),
        runtime: request.runtime.clone(),
        capabilities: vec![],
        features: vec![
            aq_admission::transport::Feature::ArtifactTransferV1,
            aq_admission::transport::Feature::ServerMaterialV1,
            aq_admission::transport::Feature::DurableHostJournalV1,
            aq_admission::transport::Feature::HostStopEvidenceV1,
        ],
    };
    client.register(&registered).await.unwrap();
    let a = client.started(&request).await.unwrap();
    let b = client.started(&request).await.unwrap();
    assert_eq!(a.request_digest, b.request_digest);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_stopped_and_result_receipts(&client).await;
}
#[tokio::test]
async fn wrong_node_changed_receipt_unknown_fields_and_redirects_refuse() {
    let calls = Arc::new(AtomicUsize::new(0));
    let handler = calls.clone();
    let server = Server::new(Router::new().route(
        "/v1/worker/profiled/started",
        post(move |Json(r): Json<started::Request>| {
            let calls = handler.clone();
            async move {
                match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        let mut receipt = started_receipt(&r);
                        receipt.request_digest = Digest::of(b"wrong");
                        Json(receipt).into_response()
                    }
                    1 => {
                        let mut value = serde_json::to_value(started_receipt(&r)).unwrap();
                        value["grant_allowed"] = true.into();
                        Json(value).into_response()
                    }
                    2 => vec![b'x'; started::MAX_BYTES + 1].into_response(),
                    _ => (
                        StatusCode::TEMPORARY_REDIRECT,
                        [("location", "/v1/worker/profiled/started")],
                        "synthetic secret body",
                    )
                        .into_response(),
                }
            }
        }),
    ))
    .await;
    let mut wrong = server.config.clone();
    wrong.node_id = Uuid::new_v4();
    assert!(
        NativeClient::from_config(&wrong)
            .unwrap()
            .started(&started_request())
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let client = server.client();
    for _ in 0..4 {
        let error = client.started(&started_request()).await.unwrap_err();
        assert!(!format!("{error:#}").contains("synthetic secret"));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4); // no automatic retries/redirect follow
}
#[tokio::test]
async fn artifact_headers_ranges_and_exact_assembly_are_checked() {
    let (request, descriptor, bytes) = artifact_fixture();
    let expected = bytes.clone();
    let expected_descriptor = descriptor.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let server = Server::new(Router::new().route(
        "/v1/worker/profiled/artifact",
        post(move |headers: HeaderMap, Json(r): Json<ArtifactFetch>| {
            let mut d = descriptor.clone();
            let bytes = bytes.clone();
            let calls = calls.clone();
            async move {
                auth(&headers);
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 3 {
                    d.retention_receipt.digest = Digest::of(b"different retention owner");
                }
                let mut response = octets("aq-artifact-retention", &d, bytes);
                response.headers_mut().insert(
                    "aq-artifact-offset",
                    (r.offset + u64::from(n == 1)).to_string().parse().unwrap(),
                );
                if n == 2 {
                    response.headers_mut().remove("cache-control");
                }
                response
            }
        }),
    ))
    .await;
    let client = server.client();
    let chunk = client
        .artifact(&request, &expected_descriptor)
        .await
        .unwrap();
    let mut assembly = ArtifactAssembly::new(chunk.descriptor).unwrap();
    assembly.append(chunk.offset, &chunk.bytes).unwrap();
    assert_eq!(assembly.finish().unwrap().bytes(), expected);
    // Wrong range, missing no-store, and a substituted retention owner all refuse.
    for _ in 0..3 {
        assert!(
            client
                .artifact(&request, &expected_descriptor)
                .await
                .is_err()
        );
    }
}
/// A synthetic artifact route that answers the scripted refusals (status, `Retry-After`) in
/// order, then the artifact; returns the server and its request count.
async fn scripted_artifact(script: Vec<(u16, Option<&'static str>)>) -> (Server, Arc<AtomicUsize>) {
    let (_, descriptor, bytes) = artifact_fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let server = Server::new(Router::new().route(
        "/v1/worker/profiled/artifact",
        post(move |headers: HeaderMap, Json(r): Json<ArtifactFetch>| {
            let (d, bytes, calls) = (descriptor.clone(), bytes.clone(), calls.clone());
            let script = script.clone();
            async move {
                auth(&headers);
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if let Some(&(status, after)) = script.get(n) {
                    let mut refused =
                        (StatusCode::from_u16(status).unwrap(), "overloaded").into_response();
                    if let Some(after) = after {
                        refused
                            .headers_mut()
                            .insert("retry-after", after.parse().unwrap());
                    }
                    return refused;
                }
                let mut response = octets("aq-artifact-retention", &d, bytes);
                let offset = r.offset.to_string().parse().unwrap();
                response.headers_mut().insert("aq-artifact-offset", offset);
                response
            }
        }),
    ))
    .await;
    (server, seen)
}
/// R1: a transient refusal of an artifact download (the live `503 overloaded`) is retried
/// with the same request until it succeeds; a persistent one fails after `FETCH_TRIES`.
#[tokio::test]
async fn transient_artifact_refusals_are_retried_then_succeed_or_fail_bounded() {
    let (request, descriptor, bytes) = artifact_fixture();
    let (server, calls) = scripted_artifact(vec![(503, None), (503, Some("0"))]).await;
    let chunk = server
        .client()
        .artifact(&request, &descriptor)
        .await
        .unwrap();
    assert_eq!(chunk.bytes, bytes);
    assert_eq!(calls.load(Ordering::SeqCst), 3, "503, 503, then 200");

    // Bounded by the preparation deadline (2 s here; the 10 s span is tested on a paused clock).
    let (server, calls) = scripted_artifact(vec![(503, Some("0")); 99]).await;
    let e = server
        .client()
        .fetch_until(boot_ns() + 2_000_000_000)
        .artifact(&request, &descriptor)
        .await
        .err()
        .unwrap();
    assert_eq!(
        e.downcast_ref::<HttpStatus>().unwrap().0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (calls, tries) = (
        calls.load(Ordering::SeqCst),
        aq_worker::native::http::FETCH_TRIES,
    );
    assert!((2..=tries as usize).contains(&calls), "bounded: {calls}");
}
/// Only 502/503/504, 408 and 429 are retried, a longer `Retry-After` is waited, and one past
/// the backoff cap ends the retries; any other 4xx (or 500) is final at once.
#[tokio::test]
async fn artifact_retry_honors_retry_after_and_never_retries_other_refusals() {
    let (request, descriptor, _) = artifact_fixture();
    for status in [429, 408, 502, 504] {
        let (server, calls) = scripted_artifact(vec![(status, Some("0"))]).await;
        server
            .client()
            .artifact(&request, &descriptor)
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "{status} retried");
    }
    let (server, calls) = scripted_artifact(vec![(429, Some("1"))]).await;
    let started = std::time::Instant::now();
    server
        .client()
        .artifact(&request, &descriptor)
        .await
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "Retry-After waited"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    for (status, after) in [
        (400, None),
        (404, None),
        (409, None),
        (500, None),
        (429, Some("60")),
    ] {
        let (server, calls) = scripted_artifact(vec![(status, after); 2]).await;
        let e = server
            .client()
            .artifact(&request, &descriptor)
            .await
            .err()
            .unwrap();
        assert_eq!(e.downcast_ref::<HttpStatus>().unwrap().0.as_u16(), status);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "{status} {after:?} is final"
        );
    }
}
/// The retry classification: transport failures are transient and back off within
/// [c/2, c] for c = 500 ms * 2^n capped at 8 s (equal jitter); a longer `Retry-After` wins.
#[test]
fn fetch_retry_wait_classifies_and_bounds() {
    use aq_worker::native::http::{TransportFailed, fetch_retry_wait};
    let transport: anyhow::Error = TransportFailed("native request transport failed").into();
    for attempt in 0..8 {
        let cap = Duration::from_millis(500 << attempt).min(Duration::from_secs(8));
        let wait = fetch_retry_wait(&transport, attempt).expect("transient");
        assert!(
            wait <= cap && wait >= cap / 2,
            "{attempt}: {wait:?} vs {cap:?}"
        );
    }
    let wait = |status: StatusCode, after: Option<u64>| {
        let e: anyhow::Error = HttpStatus(status, after.map(Duration::from_secs)).into();
        fetch_retry_wait(&e, 0)
    };
    assert_eq!(
        wait(StatusCode::TOO_MANY_REQUESTS, Some(3)),
        Some(Duration::from_secs(3))
    );
    assert_eq!(
        wait(StatusCode::SERVICE_UNAVAILABLE, Some(9)),
        None,
        "past the cap"
    );
    assert!(wait(StatusCode::BAD_GATEWAY, None).is_some());
    assert_eq!(wait(StatusCode::FORBIDDEN, None), None);
    assert_eq!(wait(StatusCode::INTERNAL_SERVER_ERROR, None), None);
    assert_eq!(
        fetch_retry_wait(&anyhow::anyhow!("artifact response range"), 0),
        None
    );
}
#[tokio::test]
async fn two_stalled_downloads_do_not_consume_started_reporting_lane() {
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let e = entered.clone();
    let r = release.clone();
    let server = Server::new(
        Router::new()
            .route(
                "/v1/worker/profiled/artifact",
                post(move || {
                    let e = e.clone();
                    let r = r.clone();
                    async move {
                        e.add_permits(1);
                        r.acquire().await.unwrap().forget();
                        StatusCode::CONFLICT
                    }
                }),
            )
            .route(
                "/v1/worker/profiled/started",
                post(|Json(r): Json<started::Request>| async move { Json(started_receipt(&r)) }),
            ),
    )
    .await;
    let client = server.client();
    let (request, expected_descriptor, _) = artifact_fixture();
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let c = client.clone();
        let q = request.clone();
        let descriptor = expected_descriptor.clone();
        tasks.push(tokio::spawn(async move {
            c.artifact(&q, &descriptor).await.is_err()
        }));
    }
    tokio::time::timeout(Duration::from_secs(2), entered.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(
        client
            .artifact(&request, &expected_descriptor)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(2), client.started(&started_request()))
        .await
        .unwrap()
        .unwrap();
    release.add_permits(2);
    for task in tasks {
        assert!(task.await.unwrap());
    }
}
fn material_fixture() -> (MaterialLease, Vec<u8>, MaterialFetch) {
    let fixtures: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-admission-0.1.6/artifacts/fixtures.json"
    ))
    .unwrap();
    let mut lease: MaterialLease = serde_json::from_value(
        fixtures
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["kind"] == "material_lease")
            .unwrap()["body"]
            .clone(),
    )
    .unwrap();
    let bytes = b"synthetic provider material".to_vec();
    lease.material_bytes = bytes.len() as u64;
    lease.material_digest = Digest::of(&bytes);
    lease.issued_at_ms = 1000;
    lease.expires_at_ms = 2000;
    let request = MaterialFetch {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: identity(),
        binding: lease.binding.clone(),
        lease_id: lease.lease_id,
    };
    (lease, bytes, request)
}
#[tokio::test]
async fn material_digest_scope_and_full_network_interval_are_checked() {
    let (lease, bytes, request) = material_fixture();
    let server_lease = lease.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let server = Server::new(Router::new().route(
        "/v1/worker/profiled/material",
        post(move |headers: HeaderMap| {
            let lease = server_lease.clone();
            let bytes = bytes.clone();
            let calls = calls.clone();
            async move {
                auth(&headers);
                let n = calls.fetch_add(1, Ordering::SeqCst);
                // R1: 3 and 5 are overloaded (5 asks for a wait past the retrieval deadline).
                if let Some(after) = [(3, "0"), (5, "1")].iter().find(|(i, _)| *i == n) {
                    let mut busy = (StatusCode::SERVICE_UNAVAILABLE, "overloaded").into_response();
                    busy.headers_mut()
                        .insert("retry-after", after.1.parse().unwrap());
                    return busy;
                }
                let server_time = if n == 2 { 1999 } else { 1000 };
                if n == 2 {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                let body = if n == 1 {
                    vec![b'x'; bytes.len()]
                } else {
                    bytes
                };
                octets(
                    "aq-material-delivery",
                    &MaterialDelivery {
                        clock: DeliveryClock::new(server_time, lease.expires_at_ms).unwrap(),
                        lease,
                    },
                    body,
                )
            }
        }),
    ))
    .await;
    let client = server.client();
    let received = client.material(&request, &lease).await.unwrap();
    assert_eq!(received.bytes(), b"synthetic provider material");
    assert!(client.material(&request, &lease).await.is_err());
    assert!(client.material(&request, &lease).await.is_err()); // expired in transit
    // The material route only reads the lease: an overloaded read is retried, and each try
    // is timed from its own send (the 503 took no part of the network interval).
    let retried = client.material(&request, &lease).await.unwrap();
    assert_eq!(retried.bytes(), b"synthetic provider material");
    assert_eq!(seen.load(Ordering::SeqCst), 5, "503 then 200");
    // A retry whose wait would end past the retrieval deadline is not attempted.
    let deadline = client.fetch_until(boot_ns() + 200_000_000);
    let e = deadline.material(&request, &lease).await.err().unwrap();
    assert_eq!(
        e.downcast_ref::<HttpStatus>().unwrap().0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(seen.load(Ordering::SeqCst), 6, "no retry past the deadline");
}
fn boot_ns() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) },
        0
    );
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
#[test]
fn incomplete_machine_auth_and_credential_bearing_urls_refuse_without_echo() {
    let base = WorkerConfig {
        server_url: "https://example.invalid".into(),
        node_id: identity().node_id,
        credential: "private".into(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    for url in [
        "http://example.invalid",
        "http://localhost",
        "http://192.0.2.1",
        "http://[2001:db8::1]",
        "https://private:secret@example.invalid",
        "https://example.invalid?secret=x",
        "https://example.invalid#secret",
    ] {
        let mut config = base.clone();
        config.server_url = url.into();
        let error = NativeClient::from_config(&config).err().unwrap();
        assert!(!error.to_string().contains("secret"));
    }
    for url in [
        "https://example.invalid",
        "http://127.0.0.1:4321",
        "http://[::1]:4321",
    ] {
        let mut config = base.clone();
        config.server_url = url.into();
        assert!(NativeClient::from_config(&config).is_ok());
    }
    let mut config = base;
    config.cf_client_id = Some("id".into());
    assert!(NativeClient::from_config(&config).is_err());
}

/// Each profiled route carries only its own node headers: the slot on a poll, the slot count on
/// a registration, the launch template its daemon resolved on each inventory; a legacy node, none.
#[test]
fn node_headers_go_per_slot_on_poll_and_register_and_the_template_on_each_inventory() {
    use aq_worker::{backend::TemplateDigest, native::http::SANDBOX_TEMPLATE_HEADER};
    let digest = TemplateDigest::parse(format!("sha256:{}", "c".repeat(64))).unwrap();
    let config = WorkerConfig {
        server_url: "https://aq.example".into(),
        node_id: identity().node_id,
        credential: "synthetic".into(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    let legacy = NativeClient::from_config(&config).unwrap();
    let headers = |client: &NativeClient, route: &str| {
        let request = reqwest::Client::new().post("https://aq.example");
        let request = client
            .route_headers()
            .apply(request, route)
            .build()
            .unwrap();
        request.headers().clone()
    };
    let routes = [
        "poll",
        "register",
        "inventory-v2",
        "material-presence",
        "started",
        "stopped",
    ];
    for slot in [1, 2, 1024] {
        let node = legacy.clone().for_node_slot(slot, 3);
        let reporting = node.clone().with_sandbox_template(Some(&digest));
        for route in routes {
            let expected = match route {
                "poll" => vec![("aq-node-slot", slot.to_string())],
                "register" => vec![("aq-node-slots", "3".to_string())],
                _ => vec![],
            };
            let reported = match route {
                "inventory-v2" => vec![(SANDBOX_TEMPLATE_HEADER, digest.as_str().to_string())],
                _ => expected.clone(),
            };
            for (client, expected) in [(&node, expected), (&reporting, reported)] {
                let sent = headers(client, route);
                assert_eq!(sent.len(), expected.len(), "{route}");
                for (name, value) in expected {
                    assert_eq!(sent[name], value, "{route}");
                }
            }
            assert!(headers(&legacy, route).is_empty(), "{route}");
            // A node whose template is not present on its daemon reports none.
            let unresolved = node.clone().with_sandbox_template(None);
            assert_eq!(
                headers(&unresolved, route).len(),
                headers(&node, route).len()
            );
        }
    }
}

/// Inventory preserves legacy and streaming capacity reports and the independent PostgreSQL flag.
#[test]
fn each_inventory_reports_the_sandbox_copy_bound_and_task_postgres_as_measured() {
    use aq_worker::native::http::{
        SANDBOX_COPY_BOUND_HEADER, SandboxCapacity, TASK_POSTGRES_HEADER,
    };
    let config = WorkerConfig {
        server_url: "https://aq.example".into(),
        node_id: identity().node_id,
        credential: "synthetic".into(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    let node = NativeClient::from_config(&config)
        .unwrap()
        .for_node_slot(1, 1);
    let headers = |client: &NativeClient, route: &str| {
        let request = reqwest::Client::new().post("https://aq.example");
        let request = client.route_headers().apply(request, route);
        request.build().unwrap().headers().clone()
    };
    let bound = 256 << 20;
    for (capacity, copy_bound, postgres) in [
        // A single-UID laptop: its bound, and no PostgreSQL whatever images it holds.
        (
            SandboxCapacity {
                copy_bound_bytes: Some(bound),
                postgres: false,
            },
            Some("268435456"),
            "0",
        ),
        (
            SandboxCapacity {
                copy_bound_bytes: Some(bound),
                postgres: true,
            },
            Some("268435456"),
            "1",
        ),
        // Streaming retains the existing capacity header's executor semantics.
        (
            SandboxCapacity {
                copy_bound_bytes: Some(u64::MAX),
                postgres: false,
            },
            Some("18446744073709551615"),
            "0",
        ),
        // No sandbox executor: no bound to report, and no PostgreSQL.
        (SandboxCapacity::default(), None, "0"),
    ] {
        let reporting = node.clone().with_sandbox_capacity(&capacity);
        let sent = headers(&reporting, "inventory-v2");
        assert_eq!(sent[TASK_POSTGRES_HEADER], postgres, "{capacity:?}");
        assert_eq!(
            sent.get(SANDBOX_COPY_BOUND_HEADER)
                .map(|v| v.to_str().unwrap()),
            copy_bound,
            "{capacity:?}"
        );
        // Measured again on the next registration: the later report replaces the earlier one.
        let again = reporting
            .clone()
            .with_sandbox_capacity(&SandboxCapacity::default());
        let resent = headers(&again, "inventory-v2");
        assert_eq!(resent[TASK_POSTGRES_HEADER], "0");
        assert!(resent.get(SANDBOX_COPY_BOUND_HEADER).is_none());
        for route in [
            "poll",
            "register",
            "material-presence",
            "started",
            "stopped",
        ] {
            assert_eq!(headers(&reporting, route), headers(&node, route), "{route}");
        }
    }
}

#[test]
fn native_transport_ignores_ambient_proxy_configuration() {
    // Child process isolates environment changes from parallel HTTP tests.
    // Reuse the actual wire roundtrip instead of merely inspecting a builder.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "exact_native_started_stopped_result_receipts_and_stable_replay",
            "--nocapture",
        ])
        .envs([
            ("HTTP_PROXY", "http://127.0.0.1:9"),
            ("http_proxy", "http://127.0.0.1:9"),
            ("HTTPS_PROXY", "http://127.0.0.1:9"),
            ("https_proxy", "http://127.0.0.1:9"),
            ("ALL_PROXY", "http://127.0.0.1:9"),
            ("all_proxy", "http://127.0.0.1:9"),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}
/// R5: a fetch failing transiently gives up only after both `FETCH_TRIES` tries and
/// `FETCH_SPAN` have passed, every wait at least half its equal-jitter ceiling (paused clock).
#[cfg(feature = "test-support")]
#[tokio::test(start_paused = true)]
async fn fetch_retries_span_five_tries_and_ten_seconds() {
    use aq_worker::native::http::{
        FETCH_SPAN, FETCH_TRIES, TransportFailed, fetch_retried_for_test as fetch_retried,
    };
    let started = tokio::time::Instant::now();
    let tries = std::sync::Mutex::new(vec![]);
    let failing = || async {
        tries.lock().unwrap().push(started.elapsed());
        Err::<(), _>(TransportFailed("native request transport failed").into())
    };
    assert!(fetch_retried(u64::MAX, failing).await.is_err());
    let tries = tries.into_inner().unwrap();
    assert!(
        tries.len() > FETCH_TRIES as usize,
        "five tries span less than 10 s: {tries:?}"
    );
    assert!(*tries.last().unwrap() >= FETCH_SPAN, "{tries:?}");
    // And no more than that: 250 ms + 500 ms + 1 s + 2 s + 4 s + 4 s already passes 10 s.
    assert!(tries.len() <= 8, "{tries:?}");
    // Waits never fall under half their ceiling: 250 ms, 500 ms, 1 s, 2 s, 4 s, then 4 s.
    for (n, pair) in tries.windows(2).enumerate() {
        let floor = Duration::from_millis(250 << n.min(4));
        let wait = pair[1] - pair[0];
        let ceiling = Duration::from_secs(8);
        assert!(wait >= floor && wait <= ceiling, "wait {n}: {wait:?}");
    }
    // A deadline still ends it early: no wait may end past it.
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let failing = || async {
        calls.fetch_add(1, Ordering::SeqCst);
        Err::<(), _>(TransportFailed("native request transport failed").into())
    };
    assert!(
        fetch_retried(boot_ns() + 100_000_000, failing)
            .await
            .is_err()
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the first wait would pass the deadline"
    );
}
/// #121 answers lock timeouts with 503: a registration (replayed by operation id) is resent
/// until acknowledged; a 400 is final.
#[tokio::test]
async fn overloaded_registration_is_resent_and_a_refusal_is_final() {
    for (status, sends) in [(503, 3), (400, 1)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let route = post(
            move |headers: HeaderMap, Json(r): Json<aq_admission::transport::TransportDocument>| {
                let calls = seen.clone();
                async move {
                    auth(&headers);
                    if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                        let mut busy =
                            (StatusCode::from_u16(status).unwrap(), "busy").into_response();
                        busy.headers_mut()
                            .insert("retry-after", "0".parse().unwrap());
                        return busy;
                    }
                    Json(r).into_response()
                }
            },
        );
        let server = Server::new(Router::new().route("/v1/worker/profiled/register", route)).await;
        let registered = aq_admission::transport::Register {
            schema_version: 1,
            operation_id: Uuid::new_v4(),
            identity: identity(),
            runtime: started_request().runtime,
            capabilities: vec![],
            features: vec![aq_admission::transport::Feature::ArtifactTransferV1],
        };
        let result = server.client().register(&registered).await;
        assert_eq!(result.is_ok(), status == 503, "{status}");
        assert_eq!(calls.load(Ordering::SeqCst), sends, "{status}");
    }
}

#[test]
fn late_stopped_receipt_is_refused_for_a_sibling_attempt_of_the_same_boot() {
    let a = stopped::decode_request(include_bytes!(
        "../../../vendor/aq-admission-0.1.6/artifacts/stopped.fixture.json"
    ))
    .unwrap();
    let receipt = stopped::Receipt {
        schema_version: 1,
        operation_id: a.evidence.stop_operation_id,
        binding: a.evidence.binding.clone(),
        grant_id: a.grant_id().unwrap(),
        request_digest: a.digest().unwrap(),
        recorded_at_ms: 1500,
        authority_revision_at_record: 4,
    };
    let mut b = a.clone();
    let id = Uuid::new_v4();
    b.evidence.binding.attempt_id = id;
    if let aq_session_protocol::SessionIdentity::Remote { attempt_id, .. } =
        &mut b.evidence.binding.session
    {
        *attempt_id = id;
    }
    b.proof.observation.guardian.intent.session = b.evidence.binding.session.clone();
    b.evidence.stop_operation_id = Uuid::new_v4();
    let digest = b.proof.digest().unwrap();
    if let aq_admission::transport::StopDisposition::Stopped {
        stop_receipt_digest,
        ..
    } = &mut b.evidence.disposition
    {
        *stop_receipt_digest = digest;
    }
    b.validate().unwrap();
    let bytes = serde_json::to_vec(&receipt).unwrap();
    assert!(stopped::decode_receipt(&bytes, &a).is_ok());
    assert!(stopped::decode_receipt(&bytes, &b).is_err());
    // Even a misleading operation id cannot turn A's terminal receipt into B's.
    let mut replay = receipt;
    replay.operation_id = b.evidence.stop_operation_id;
    assert!(replay.validate_for(&b).is_err());
}

#[cfg(feature = "test-support")]
#[path = "support/service_decisions.rs"]
mod service_decisions;
#[cfg(feature = "test-support")]
#[allow(dead_code)]
#[path = "support/service_launch.rs"]
mod service_launch;

use aq_worker::{config, native, source};

#[tokio::test]
async fn service_provisioning_is_top_level_on_both_started_and_closure_profiles() {
    use aq_node_git::workspaces::{Service, Workspaces};
    use aq_worker::native::launch::services::{Backend, Provisioning};
    let evidence = Provisioning::decide_for_test(
        true,
        Workspaces {
            services: vec![Service::Postgres],
            ..Default::default()
        },
        Backend::DockerLocal,
        true,
    )
    .evidence(None)
    .unwrap();
    let golden: serde_json::Value =
        serde_json::from_slice(include_bytes!("fixtures/service-provisioning.json")).unwrap();
    let frozen: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-phase-terminal-protocol-0.1.3/artifacts/fixtures.json"
    ))
    .unwrap();
    let refresh: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-phase-terminal-protocol-0.1.3/artifacts/refresh-v1/fixtures.json"
    ))
    .unwrap();
    let replies = [frozen.clone(), refresh.clone()]
        .into_iter()
        .flat_map(|f| {
            [
                (f["started_request"].clone(), f["started_receipt"].clone()),
                (f["stopped_request"].clone(), f["stopped_receipt"].clone()),
                (
                    f["closure_requests"][0].clone(),
                    f["closure_receipts"][0].clone(),
                ),
            ]
        })
        .collect::<Vec<_>>();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = seen.clone();
    let router = Router::new().route(
        "/v1/worker/profiled-v2/{kind}",
        post(
            move |axum::extract::Path(kind): axum::extract::Path<String>,
                  Json(mut body): Json<serde_json::Value>| {
                let capture = capture.clone();
                let golden = golden.clone();
                let replies = replies.clone();
                async move {
                    let evidence = body.as_object_mut().unwrap().remove("service_provisioning");
                    let no_service = capture.lock().unwrap().len() >= 6;
                    if kind == "stopped" || no_service {
                        assert!(evidence.is_none(), "unexpected evidence on {kind}");
                    } else {
                        assert_eq!(evidence.unwrap(), golden["service_provisioning"]);
                    }
                    assert!(body["original"].get("service_provisioning").is_none());
                    let receipt = replies.iter().find(|(q, _)| *q == body).unwrap().1.clone();
                    capture.lock().unwrap().push((kind, body));
                    ([("aq-phase-terminal-api-version", "1")], Json(receipt))
                }
            },
        ),
    );
    let server = Server::new(router).await;
    // The published fixtures use node 1.
    let mut config = server.config.clone();
    config.node_id = Uuid::from_u128(1);
    let client = NativeClient::from_config(&config)
        .unwrap()
        .with_service_provisioning(Some(evidence));
    let none =
        Provisioning::decide_for_test(false, Workspaces::default(), Backend::DockerLocal, true);
    for client in [
        client.clone(),
        client.with_service_provisioning(none.evidence(None)),
    ] {
        let q: aq_phase_terminal_protocol::StartedRequest =
            serde_json::from_value(frozen["started_request"].clone()).unwrap();
        let digest = q.digest().unwrap();
        assert!(client.phase_terminal_started(&q).await.is_ok());
        assert_eq!(q.digest().unwrap(), digest);
        let q: aq_phase_terminal_protocol::StoppedRequest =
            serde_json::from_value(frozen["stopped_request"].clone()).unwrap();
        assert!(client.phase_terminal_stopped(&q).await.is_ok());
        let q: aq_phase_terminal_protocol::ClosureRequest =
            serde_json::from_value(frozen["closure_requests"][0].clone()).unwrap();
        assert!(client.phase_terminal_closure(&q).await.is_ok());
        let q: aq_phase_terminal_protocol::refresh_v1::StartedRequest =
            serde_json::from_value(refresh["started_request"].clone()).unwrap();
        assert!(client.refresh_terminal_started(&q).await.is_ok());
        let q: aq_phase_terminal_protocol::refresh_v1::StoppedRequest =
            serde_json::from_value(refresh["stopped_request"].clone()).unwrap();
        assert!(client.refresh_terminal_stopped(&q).await.is_ok());
        let q: aq_phase_terminal_protocol::refresh_v1::ClosureRequest =
            serde_json::from_value(refresh["closure_requests"][0].clone()).unwrap();
        assert!(client.refresh_terminal_closure(&q).await.is_ok());
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 12);
    for batch in seen.chunks_exact(6) {
        assert_eq!(batch[0].1, frozen["started_request"]);
        assert_eq!(batch[1].1, frozen["stopped_request"]);
        assert_eq!(batch[2].1, frozen["closure_requests"][0]);
        assert_eq!(batch[3].1, refresh["started_request"]);
        assert_eq!(batch[4].1, refresh["stopped_request"]);
        assert_eq!(batch[5].1, refresh["closure_requests"][0]);
    }
}

#[tokio::test]
async fn service_provisioning_on_profiled_started_and_no_service_omission() {
    use aq_node_git::workspaces::{Service, Workspaces};
    use aq_worker::native::launch::services::{Backend, Provisioning};
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = seen.clone();
    let server = Server::new(Router::new().route(
        "/v1/worker/profiled/started",
        post(move |Json(mut body): Json<serde_json::Value>| {
            let capture = capture.clone();
            async move {
                capture
                    .lock()
                    .unwrap()
                    .push(body.as_object_mut().unwrap().remove("service_provisioning"));
                let q: started::Request = serde_json::from_value(body).unwrap();
                Json(started_receipt(&q))
            }
        }),
    ))
    .await;
    let client = server.client();
    let decision = Provisioning::decide_for_test(
        true,
        Workspaces {
            services: vec![Service::Postgres],
            ..Default::default()
        },
        Backend::DockerLocal,
        true,
    );
    let gate =
        aq_sandbox_archive::task_postgres::GateOutcome::observed(b"0\n", b"PostgreSQL 17.7\n");
    let request = started_request();
    let digest = request.digest().unwrap();
    client
        .with_service_provisioning(decision.evidence(Some(&gate)))
        .started(&request)
        .await
        .unwrap();
    let none =
        Provisioning::decide_for_test(false, Workspaces::default(), Backend::DockerLocal, true);
    client
        .with_service_provisioning(none.evidence(None))
        .started(&request)
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0].as_ref().unwrap()["services"][0]["status"],
        "provided"
    );
    assert_eq!(
        seen[0].as_ref().unwrap()["services"][0]["version"],
        "PostgreSQL 17.7"
    );
    assert!(seen[1].is_none());
    assert_eq!(request.digest().unwrap(), digest);
}

#[path = "support/dropping_front.rs"]
mod dropping_front;

/// P19: a result the restarting server never answered is resent with the same operation
/// until it is acknowledged, and the server records it once.
#[tokio::test]
async fn a_result_outlasts_two_dropped_connections_and_is_recorded_once() {
    let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../vendor/aq-admission-0.1.6/artifacts/result-record.fixture.json"
    ))
    .unwrap();
    let report: aq_admission::transport::ResultReport =
        serde_json::from_value(fixture["report"].clone()).unwrap();
    let expected: result_record::Receipt =
        serde_json::from_value(fixture["receipt"].clone()).unwrap();
    let operations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = operations.clone();
    let receipt = expected.clone();
    let server = Server::new(Router::new().route(
        "/v1/worker/profiled/results",
        post(
            move |headers: HeaderMap, Json(r): Json<aq_admission::transport::ResultReport>| {
                let (seen, receipt) = (seen.clone(), receipt.clone());
                async move {
                    auth(&headers);
                    receipt.validate_for(&r).unwrap();
                    seen.lock().unwrap().push(r.operation_id);
                    Json(receipt)
                }
            },
        ),
    ))
    .await;
    let target = server.config.server_url.trim_start_matches("http://");
    let front = dropping_front::DroppingFront::new(target.parse().unwrap(), 2).await;
    let mut config = server.config.clone();
    config.server_url = front.url();
    let client = NativeClient::from_config(&config).unwrap();
    let got = client
        .report(
            &report,
            &expected.expected_outcome,
            &expected.stopped_receipt,
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(got.disposition, result_record::Disposition::Recorded);
    assert_eq!(front.connections.load(Ordering::SeqCst), 3);
    assert_eq!(*operations.lock().unwrap(), [report.operation_id]);
}
