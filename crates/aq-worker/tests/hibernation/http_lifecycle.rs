/// Writer stop stand-in; the guardian receipt mapping is unit-tested.
struct StoppedGuardian(WriterStop);
impl WriterGuardian for StoppedGuardian {
    fn stop_writers(&mut self) -> Result<WriterStop> {
        Ok(self.0.clone())
    }
}
/// Agent surface stand-in (no AQ or harness route exists yet).
struct FakeAgent(FakeNode);
impl AgentLifecycle for FakeAgent {
    fn request_checkpoint(
        &mut self,
        request: &CheckpointRequest,
    ) -> Result<Option<RetentionReceipt>> {
        self.0.request_checkpoint(request)
    }
    fn close_input(&mut self) -> Result<InputFence> {
        self.0.close_input()
    }
    fn reconcile_effects(
        &mut self,
        fence: &InputFence,
        pending: &[Uuid],
    ) -> Result<EffectsObservation> {
        self.0.reconcile_effects(fence, pending)
    }
}

#[test]
fn suspend_wake_through_http_lifecycle_adapter() {
    let mut lifecycle = HttpLifecycle::new();
    let a = node();
    dirty_workspace(&a.layout);
    let old_secrets = plant_credentials(&a.layout);
    let parked = lifecycle.park_and_release(&a);
    drop(a);
    lifecycle.wake_successor(&parked, &old_secrets);
}

use aq_worker::backend::{self as be, PlacementBackend};
use routes::Attempt;
struct HttpLifecycle {
    shared: routes::Shared,
    base: String,
    rt: tokio::runtime::Runtime,
    sandbox: be::SandboxIdentity,
    ports: NodePorts<be::FakeBackend, StoppedGuardian, FakeAgent>,
    retention: FakeRetention,
}
impl HttpLifecycle {
    fn new() -> Self {
        let caps = caps();
        let shared: routes::Shared = Default::default();
        shared.lock().unwrap().insert(
            "predecessor-permit".into(),
            Attempt {
                binding: predecessor(),
                peer: ConformancePeer::new(predecessor(), caps.clone()).unwrap(),
                directives: Directives {
                    suspend: Some(suspend_directive()),
                    disk_release: None,
                    continuation: None,
                },
                posts: 0,
                polls: 0,
            },
        );
        let base = routes::serve(shared.clone());

        // Node A: a real placement sandbox behind the node ports.
        let mut backend = be::FakeBackend::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let request = be::CreateRequest::new(
            be::Ownership {
                node_id: Uuid::from_u128(1),
                boot_id: Uuid::from_u128(2),
                attempt_id: predecessor().attempt_id,
            },
            be::TemplateDigest::parse(format!("sha256:{}", "a".repeat(64))).unwrap(),
            100,
            vec![be::Capability::PersistentDiskDuringAttempt],
        );
        let sandbox = rt.block_on(backend.create(&request)).unwrap();
        let mut retention = FakeRetention::default();
        let agent = FakeNode::new(&mut retention);
        let ports = NodePorts::new(
            backend,
            sandbox.clone(),
            StoppedGuardian(agent.stop.clone()),
            FakeAgent(agent),
        )
        .unwrap();
        Self {
            shared,
            base,
            rt,
            sandbox,
            ports,
            retention,
        }
    }

    fn park_and_release(&mut self, a: &Node) -> Suspended {
        let mut aq_a = HttpLifecycleApi::new(&self.base, "predecessor-permit").unwrap();

        // Suspend: the directive arrives over GET, every packet goes over POST.
        let pending = aq_a.directives(predecessor().attempt_id).unwrap();
        let directive = pending.suspend.expect("suspend directive pending");
        assert_eq!(directive, suspend_directive());
        let crash = Suspender::new(&a.journal, predecessor(), a.layout.clone())
            .with_chunk_bytes(4096)
            .with_boundaries(Boundaries::crash_after("parking_report_journaled"))
            .suspend(&directive, &mut self.ports, &mut aq_a, &mut self.retention)
            .unwrap_err();
        assert!(crash.downcast_ref::<Crashed>().is_some());
        assert_eq!(self.retention.commits, 3);
        assert_eq!(self.shared.lock().unwrap()["predecessor-permit"].posts, 1);
        drop(aq_a);
        let mut aq_a = HttpLifecycleApi::new(&self.base, "predecessor-permit").unwrap();
        let parked = Suspender::new(&a.journal, predecessor(), a.layout.clone())
            .with_chunk_bytes(4096)
            .suspend(&directive, &mut self.ports, &mut aq_a, &mut self.retention)
            .unwrap();
        assert_eq!(self.retention.commits, 3);
        assert_eq!(
            parked.report.disposition,
            SuspensionDisposition::RetainedSuspended
        );
        assert_eq!(
            parked.receipt.disposition,
            ReceiptDisposition::ParkingRecorded
        );
        let inventory = self
            .rt
            .block_on(self.ports.backend_mut().inspect(&self.sandbox))
            .unwrap();
        assert_eq!(inventory.state, be::SandboxState::Stopped);
        assert!(inventory.disk_present, "compute release preserves disk");
        assert_eq!(self.shared.lock().unwrap()["predecessor-permit"].posts, 2);

        // A replayed directive returns the same parking receipt; AQ dedups.
        let again = Suspender::new(&a.journal, predecessor(), a.layout.clone())
            .suspend(&directive, &mut self.ports, &mut aq_a, &mut self.retention)
            .unwrap();
        assert_eq!(again.receipt, parked.receipt);

        // AQ directs disk release; the node destroys the sandbox under it.
        let release = artifact("aq-disk-release-directive");
        self.shared
            .lock()
            .unwrap()
            .get_mut("predecessor-permit")
            .unwrap()
            .directives
            .disk_release = Some(release.clone());
        let release = aq_a
            .directives(predecessor().attempt_id)
            .unwrap()
            .disk_release
            .unwrap();
        let released = Suspender::new(&a.journal, predecessor(), a.layout.clone())
            .release_disk(&release, &mut self.ports, &mut aq_a)
            .unwrap();
        assert!(released.report.protected_disk_released);
        let inventory = self
            .rt
            .block_on(self.ports.backend_mut().inspect(&self.sandbox))
            .unwrap();
        assert_eq!(inventory.state, be::SandboxState::Destroyed);
        parked
    }

    fn wake_successor(&self, parked: &Suspended, old_secrets: &[String]) {
        // Wake: AQ grants the successor a continuation attachment.
        let wake = continuation_packet(parked);
        let attachment = attachment_of(&wake);
        let mut peer_b = ConformancePeer::new(successor(), caps()).unwrap();
        peer_b.receive(&wake).unwrap();
        self.shared.lock().unwrap().insert(
            "successor-permit".into(),
            Attempt {
                binding: successor(),
                peer: peer_b,
                directives: Directives {
                    suspend: None,
                    disk_release: None,
                    continuation: Some(wake.clone()),
                },
                posts: 0,
                polls: 0,
            },
        );
        let mut aq_b = HttpLifecycleApi::new(&self.base, "successor-permit").unwrap();
        let wake = aq_b
            .directives(successor().attempt_id)
            .unwrap()
            .continuation
            .expect("continuation pending");

        let b = node();
        let mut launcher = FakeLauncher::default();
        let mut boot = ContinuationBootstrap::new(&b.journal, successor(), b.layout.clone());
        let woken = boot.wake(&wake, &self.retention, &mut launcher).unwrap();
        assert_eq!(
            std::fs::read_to_string(b.layout.workspace().join("untracked.txt")).unwrap(),
            "new work\n"
        );
        assert_eq!(launcher.launches.len(), 1);
        for path in b.layout.paths() {
            assert!(!old_secrets.contains(&std::fs::read_to_string(&path).unwrap()));
        }
        assert_eq!(woken.gate, OperationsGate::AwaitingBootstrapAck);
        let gate = boot
            .acknowledge(&ack_for(&woken, &attachment), &mut aq_b)
            .unwrap();
        assert_eq!(gate, OperationsGate::Open);
        assert!(
            self.shared.lock().unwrap()["successor-permit"]
                .peer
                .bootstrap_acknowledged()
        );
        let reused = conflicting_checkpoint(&woken, &attachment);
        self.assert_rejected_routes(&mut aq_b, &wake, &reused);
    }

    fn assert_rejected_routes(&self, aq_b: &mut HttpLifecycleApi, wake: &Packet, reused: &Packet) {
        // Route errors surface as typed statuses, never as receipts.
        let err = aq_b.send(reused).unwrap_err();
        assert_eq!(
            err.downcast_ref::<LifecycleStatus>().map(|s| s.0.as_u16()),
            Some(409)
        );
        let mut stranger = HttpLifecycleApi::new(&self.base, "unknown-permit").unwrap();
        let err = stranger.send(wake).unwrap_err();
        assert_eq!(
            err.downcast_ref::<LifecycleStatus>().map(|s| s.0.as_u16()),
            Some(401)
        );
    }
}

fn conflicting_checkpoint(woken: &Woken, attachment: &ContinuationAttachment) -> Packet {
    Packet::seal(
        woken.ack_message_id,
        Message::Checkpoint(Checkpoint {
            binding: successor(),
            continuation: attachment.continuation.clone(),
            claim: CheckpointClaim::Missing {
                reason: Text::new("conflicting body").unwrap(),
            },
        }),
    )
    .unwrap()
}

#[tokio::test]
async fn lifecycle_transport_matches_server_fixtures_and_receipt_ranges() {
    use aq_worker::hibernation::http::LifecycleClient;
    use axum::{
        Json, Router,
        extract::{Path, Query, State},
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use std::sync::Arc;

    // Frozen vectors from aq-server protocol/worker-lifecycle/v1/fixtures.json.
    let fixtures: Arc<Value> =
        Arc::new(serde_json::from_str(include_str!("server_lifecycle_fixtures.json")).unwrap());
    let checkpoint = match serde_json::from_value::<Packet>(fixtures["checkpoint"].clone())
        .unwrap()
        .body
        .message
    {
        Message::Checkpoint(checkpoint) => checkpoint,
        _ => unreachable!(),
    };
    let wake: Packet = serde_json::from_value(fixtures["continuation_packet"].clone()).unwrap();
    let attachment = attachment_of(&wake);
    let reader = attachment.successor.clone();

    fn authenticated(headers: &HeaderMap) -> bool {
        [
            ("authorization", "Bearer fixture-node"),
            ("x-aq-request", "1"),
            ("cf-access-client-id", "fixture-id"),
            ("cf-access-client-secret", "fixture-access"),
        ]
        .into_iter()
        .all(|(key, value)| headers.get(key).is_some_and(|v| v == value))
    }

    let bytes = Arc::new(vec![b'a'; 256 * 1024 + 17]);
    let mut receipt = attachment.retained[0].clone();
    receipt.artifact.digest = Digest::of(&bytes);
    receipt.bytes = bytes.len() as u64;
    let receipt_id = receipt.receipt_id;
    let reader_id = reader.attempt_id;
    let expected = bytes.clone();
    // The first read is before the agent's acknowledgment: null.
    let acknowledged = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app =
        Router::new()
            .route(
                "/v1/worker/lifecycle/continuation/acknowledgment",
                post(
                    move |State(fixture): State<Arc<Value>>,
                          headers: HeaderMap,
                          Json(body): Json<Value>| async move {
                        assert!(authenticated(&headers));
                        let query = &fixture["acknowledgment_query"];
                        if body["successor"] != query["successor"] {
                            return Err(StatusCode::FORBIDDEN);
                        }
                        if body != *query {
                            return Err(StatusCode::CONFLICT);
                        }
                        Ok(Json(
                            if acknowledged.swap(true, std::sync::atomic::Ordering::SeqCst) {
                                fixture["continuation_acknowledgment"].clone()
                            } else {
                                fixture["continuation_acknowledgment_pending"].clone()
                            },
                        ))
                    },
                ),
            )
            .route(
                "/v1/worker/lifecycle/effects",
                post(
                    |State(fixture): State<Arc<Value>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert!(authenticated(&headers));
                        if body != fixture["effects_request"] {
                            return Err(StatusCode::CONFLICT);
                        }
                        Ok(Json(fixture["effects_reconciled"].clone()))
                    },
                ),
            )
            .route(
                "/v1/worker/lifecycle/continuation/lookup",
                post(
                    |State(fixture): State<Arc<Value>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert!(authenticated(&headers));
                        if body != fixture["continuation_lookup"] {
                            return Err(StatusCode::CONFLICT);
                        }
                        Ok(Json(fixture["continuation_identity"].clone()))
                    },
                ),
            )
            .route(
                "/v1/worker/lifecycle/continuation",
                post(
                    |State(fixture): State<Arc<Value>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert!(authenticated(&headers));
                        if body != fixture["continuation_request"] {
                            return Err(StatusCode::CONFLICT);
                        }
                        Ok(Json(fixture["continuation_packet"].clone()))
                    },
                ),
            )
            .route(
                "/v1/execution/artifacts/retained/{receipt_id}",
                get(
                    move |Path(id): Path<Uuid>,
                          headers: HeaderMap,
                          Query(range): Query<BTreeMap<String, String>>| {
                        let bytes = bytes.clone();
                        async move {
                            assert!(authenticated(&headers));
                            assert_eq!(id, receipt_id);
                            if range["attempt_id"] != reader_id.to_string() {
                                return Err(StatusCode::FORBIDDEN);
                            }
                            let offset = range["offset"].parse::<usize>().unwrap();
                            let limit = range["limit"].parse::<usize>().unwrap();
                            assert!(limit <= 256 * 1024);
                            Ok((
                                [
                                    ("content-type", "application/octet-stream".into()),
                                    ("cache-control", "no-store".into()),
                                    ("x-aq-artifact-bytes", bytes.len().to_string()),
                                    ("x-aq-artifact-offset", offset.to_string()),
                                ],
                                bytes[offset..offset + limit].to_vec(),
                            ))
                        }
                    },
                ),
            )
            .with_state(fixtures.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = LifecycleClient::new(
        &base,
        "fixture-node",
        Some(("fixture-id", "fixture-access")),
    )
    .unwrap();

    assert!(matches!(
        client.effects(&checkpoint).await.unwrap(),
        EffectsObservation::Reconciled { .. }
    ));
    let continuation_id = attachment.continuation.continuation_id;
    let offer = &attachment.fresh_offer_digest;
    assert_eq!(
        client.lookup(&reader, offer).await.unwrap(),
        Some(continuation_id)
    );
    let refused = client
        .lookup(&reader, &Digest::of(b"changed offer"))
        .await
        .unwrap_err();
    assert_eq!(
        refused.downcast_ref::<LifecycleStatus>().unwrap().0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        client
            .attach(continuation_id, &reader, offer)
            .await
            .unwrap(),
        wake
    );
    let refused = client
        .attach(continuation_id, &reader, &Digest::of(b"changed offer"))
        .await
        .unwrap_err();
    assert_eq!(
        refused.downcast_ref::<LifecycleStatus>().unwrap().0,
        StatusCode::CONFLICT
    );
    // "Read the agent acknowledgment receipt": the exact attachment
    // continuation and successor; null until the agent acknowledged, then
    // AQ's recorded receipt, which the BootstrapAck carries unchanged.
    let continuation = &attachment.continuation;
    assert_eq!(
        serde_json::json!({ "continuation": continuation, "successor": reader }),
        fixtures["acknowledgment_query"]
    );
    assert_eq!(
        client.acknowledgment(continuation, &reader).await.unwrap(),
        None
    );
    let recorded: ArtifactRef = serde_json::from_value(
        fixtures["continuation_acknowledgment"]["acknowledgment_receipt"].clone(),
    )
    .unwrap();
    assert_eq!(
        client.acknowledgment(continuation, &reader).await.unwrap(),
        Some(recorded)
    );
    let refused = client
        .acknowledgment(continuation, &attachment.predecessor)
        .await
        .unwrap_err();
    assert_eq!(
        refused.downcast_ref::<LifecycleStatus>().unwrap().0,
        StatusCode::FORBIDDEN
    );
    let mut stale = continuation.clone();
    stale.generation += 1;
    let refused = client.acknowledgment(&stale, &reader).await.unwrap_err();
    assert_eq!(
        refused.downcast_ref::<LifecycleStatus>().unwrap().0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        client
            .fetch_retained(&reader, &receipt, receipt.bytes)
            .await
            .unwrap(),
        *expected
    );
    let Err(foreign) = client
        .fetch_retained(&attachment.predecessor, &receipt, receipt.bytes)
        .await
    else {
        panic!("the receipt is scoped to the successor fixture");
    };
    assert_eq!(
        foreign.downcast_ref::<LifecycleStatus>().unwrap().0,
        StatusCode::FORBIDDEN
    );
    receipt.artifact.digest = Digest::of(b"changed bytes");
    assert!(
        client
            .fetch_retained(&reader, &receipt, receipt.bytes)
            .await
            .unwrap_err()
            .to_string()
            .contains("digest mismatch")
    );
    server.abort();
}
