//! Pure tail and synthetic HTTP exchange tests. No live host/authority is forged.
//! Actual host attachment and daemon composition are qualified separately.
use super::*;
use aq_session_protocol::{SessionIdentity, TerminalHost};
use aq_terminal_bridge::http::NodeCredential;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use std::sync::atomic::AtomicU8;
fn terminal() -> TerminalIdentity {
    TerminalIdentity {
        session: SessionIdentity::Remote {
            node_id: Uuid::from_u128(1),
            boot_id: Uuid::from_u128(2),
            attempt_id: Uuid::from_u128(3),
            assignment_generation: 1,
            session_id: Uuid::from_u128(4),
        },
        terminal_id: Uuid::from_u128(5),
        epoch: 1,
    }
}
fn policy(frame: u32, replay: u32) -> TerminalPolicy {
    TerminalPolicy {
        host: TerminalHost::Tmux,
        input_enabled: false,
        max_input_bytes: 1,
        max_pending_input_bytes: 1,
        max_frame_bytes: frame,
        replay_bytes: replay,
    }
}
fn peer() -> Peer {
    Peer::Remote {
        node_id: Uuid::from_u128(1),
        boot_id: Uuid::from_u128(2),
    }
}
#[test]
fn bounded_tail_packet_preserves_literal_sequences_and_explicit_eviction_gap() {
    let mut tail = TerminalOutput::tail_only(terminal(), &policy(4, 8)).unwrap();
    tail.accept(&ControlEvent::Bytes(b"abcdefghijklmnopqrst".to_vec()))
        .unwrap();
    let p = prepare(&tail, &peer(), 0, false).unwrap().unwrap();
    assert_eq!(p.through, 5);
    check_evicted_frames(&p.request);
    assert!(prepare(&tail, &peer(), 5, false).unwrap().is_none());
}
fn check_evicted_frames(packet: &PeerUpload) {
    let gap = &packet.gaps[0];
    assert_eq!((gap.first_missing, gap.last_missing), (1, 3));
    let sequences: Vec<_> = packet.frames.iter().map(|f| f.sequence).collect();
    assert_eq!(
        (sequences.as_slice(), packet.frames[0].bytes.as_slice()),
        (&[4, 5][..], b"mnop".as_slice())
    );
    assert!(
        packet.snapshots.is_empty() && packet.receipts.is_empty() && packet.fence_acks.is_empty()
    );
}
#[test]
fn worst_case_json_bytes_are_bounded_and_prefix_never_skips_unselected_frames() {
    let negotiated = policy(65536, 1048576);
    let framing = local_framing(&negotiated);
    assert!(framing.max_frame_bytes < negotiated.max_frame_bytes);
    let mut tail = TerminalOutput::tail_only(terminal(), &framing).unwrap();
    for _ in 0..16 {
        tail.accept(&ControlEvent::Bytes(vec![255; 65536])).unwrap()
    }
    let mut through = 0;
    let mut seen = vec![];
    while let Some(p) = prepare(&tail, &peer(), through, false).unwrap() {
        assert!(serde_json::to_vec(&p.request).unwrap().len() <= MAX_UPLOAD);
        assert_eq!(p.request.frames[0].sequence, through + 1);
        seen.extend(p.request.frames.iter().map(|f| f.sequence));
        through = p.through;
    }
    check_frame_coverage(&tail, &seen);
}
fn check_frame_coverage(tail: &TerminalOutput, seen: &[u64]) {
    assert_eq!(seen, (1..tail.next_sequence()).collect::<Vec<_>>());
    let bytes: usize = tail.frames().map(|f| f.bytes.len()).sum();
    assert_eq!((tail.next_sequence(), bytes), (33, 16 * 65536));
    assert_eq!(
        MAX_UPLOAD,
        256 * 1024,
        "must fit the actual RelayHttp transport ceiling"
    );
}
/// P59: a tmux pause (`pause-after=1`) or a lost read lease used to end terminal
/// output for the rest of the attempt, so the server's last-output time froze
/// while the agent kept working. The drain now accepts the re-attached client.
#[test]
fn output_after_a_lost_observer_re_attaches_is_uploaded_after_one_gap() {
    let blank = || {
        let renderer = aq_session_protocol::ArtifactRef {
            id: Text::new("aq-terminal-renderer").unwrap(),
            version: Text::new("0.1.0").unwrap(),
            digest: Digest::of(b"pinned-test-renderer"),
        };
        TerminalOutput::from_blank(terminal(), &policy(64, 1024), renderer, (40, 4)).unwrap()
    };
    let tail_only = || TerminalOutput::tail_only(terminal(), &policy(64, 1024)).unwrap();
    for (output, renderer) in [(tail_only as fn() -> TerminalOutput, false), (blank, true)] {
        let paused = || Ok(vec![ControlEvent::Paused]);
        let lost = || Err(anyhow::anyhow!("reader lease lost"));
        for failure in [&paused as &dyn Fn() -> Result<Vec<ControlEvent>>, &lost] {
            let mut tail = output();
            let attached = |bytes: &[u8]| {
                Ok(vec![
                    ControlEvent::Attached,
                    ControlEvent::Bytes(bytes.to_vec()),
                ])
            };
            assert!(!append_available_output(
                &mut tail,
                attached(b"before"),
                false
            ));
            let first = prepare(&tail, &peer(), 0, false).unwrap().unwrap().through;
            assert!(!append_available_output(&mut tail, failure(), false));
            assert_eq!(tail.state(), TailState::Discontinuous);
            assert!(!append_available_output(
                &mut tail,
                attached(b"after"),
                false
            ));
            let next = prepare(&tail, &peer(), first, false)
                .unwrap()
                .expect("output after the re-attach is uploaded");
            assert_eq!(next.through, first + 2);
            assert_eq!(next.request.gaps[0].first_missing, first + 1);
            if !renderer {
                assert_eq!(next.request.gaps[0].last_missing, first + 1);
                assert_eq!(next.request.frames[0].sequence, first + 2);
                assert_eq!(next.request.frames[0].bytes, b"after");
            }
        }
    }
}
#[derive(Default)]
struct PeerState {
    policy: Option<TerminalPolicy>,
    mode: AtomicU8,
    registrations: Mutex<Vec<Vec<u8>>>,
    uploads: Mutex<Vec<Vec<u8>>>,
    accepted: Mutex<Vec<PeerUpload>>,
    polls: Mutex<Vec<Vec<u8>>>,
    poll_mode: AtomicU8,
    upload_started: tokio::sync::Notify,
    release_upload: tokio::sync::Notify,
}
async fn register_peer(
    State(s): State<Arc<PeerState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer synthetic-node-credential");
    let q: Register = serde_json::from_slice(&body).unwrap();
    q.validate().unwrap();
    s.registrations.lock().unwrap().push(body.to_vec());
    let info = aq_terminal_relay::api::TerminalInfo {
        terminal: q.terminal.clone(),
        session_revision: q.expected_authority_revision,
        input_mode: q.input_mode,
        terminal_policy: s.policy.clone().unwrap_or_else(|| policy(4, 8)),
        control: aq_terminal_relay::draft::ControlStatus {
            terminal: q.terminal,
            session_revision: q.expected_authority_revision,
            generation: 0,
            lease: None,
            fence_acknowledged: false,
            input_paused: false,
        },
        last_peer_observed_at_ms: 1,
        last_output_observed_at_ms: 0,
        disconnected: false,
    };
    Json(aq_terminal_relay::api::MutationReply::Registered {
        operation_id: q.operation_id,
        info,
    })
    .into_response()
}
fn accept_peer_upload(peer: &PeerState, upload: PeerUpload) {
    let mut accepted = peer.accepted.lock().unwrap();
    if !accepted
        .iter()
        .any(|old| old.exchange_id == upload.exchange_id)
    {
        accepted.push(upload);
    }
}
async fn upload_peer(State(s): State<Arc<PeerState>>, body: axum::body::Bytes) -> Response {
    let q: PeerUpload = serde_json::from_slice(&body).unwrap();
    q.validate().unwrap();
    assert!(
        q.snapshots.is_empty()
            && q.receipts.is_empty()
            && q.epoch_receipts.is_empty()
            && q.resize_receipts.is_empty()
            && q.fence_acks.is_empty()
    );
    s.uploads.lock().unwrap().push(body.to_vec());
    if s.mode.load(Ordering::SeqCst) == 3 {
        s.upload_started.notify_one();
        s.release_upload.notified().await;
    }
    let mode = s.mode.load(Ordering::SeqCst);
    if (4..=7).contains(&mode) {
        let reason = [
            "deadline",
            "handler_deadline",
            "database_busy",
            "queue_timeout",
        ][(mode - 4) as usize];
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"reason": reason})),
        )
            .into_response();
    }
    if mode == 8 {
        // The peer commits the upload, then resets the response stream. The
        // retry must keep the exchange ID, so the peer applies it only once.
        accept_peer_upload(&s, q);
        let stream = futures_util::stream::once(async {
            Err::<axum::body::Bytes, _>(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
        });
        return Response::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
    }
    if mode == 1 || mode == 3 {
        accept_peer_upload(&s, q.clone());
    }
    match mode {
        0 => (StatusCode::CONFLICT, "no current watch").into_response(),
        2 => ([("content-type", "application/json")], "{").into_response(),
        _ => Json(UploadAck {
            version: wire::VERSION,
            capability: q.capability,
            peer: q.peer,
            exchange_id: q.exchange_id,
            cursor: q.cursor,
            retirements: vec![],
            dropped_output: vec![],
        })
        .into_response(),
    }
}
async fn poll_peer(
    State(s): State<Arc<PeerState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer synthetic-node-credential");
    let q: wire::RelayPoll = serde_json::from_slice(&body).unwrap();
    q.validate().unwrap();
    assert_eq!(q.hold_ms, 0);
    assert_eq!(q.active_controllers, 0);
    s.polls.lock().unwrap().push(body.to_vec());
    let effect = if s.poll_mode.load(Ordering::SeqCst) == 1 {
        wire::Effect::Fence(wire::Fence {
            terminal: terminal(),
            fence_id: Uuid::new_v4(),
            generation: 1,
            controller: None,
        })
    } else {
        wire::Effect::Watch(aq_session_protocol::WatchSubscription {
            subscription_id: Uuid::from_u128(88),
            terminal: terminal(),
            principal_id: Text::new("synthetic-viewer").unwrap(),
            expires_at_ms: u64::MAX,
        })
    };
    Json(wire::Envelope {
        version: wire::VERSION,
        capability: q.capability,
        peer: q.peer,
        exchange_id: Uuid::new_v4(),
        cursor: if s.poll_mode.load(Ordering::SeqCst) == 2 {
            0
        } else {
            7
        },
        effects: vec![effect],
    })
    .into_response()
}
fn fixture_relay(http: RelayHttp, negotiated: &TerminalPolicy) -> Arc<Relay> {
    let q = Register {
        version: wire::VERSION,
        capability: Text::new(wire::CAPABILITY).unwrap(),
        operation_id: Uuid::from_u128(9),
        peer: peer(),
        terminal: terminal(),
        expected_authority_revision: 77,
        input_mode: wire::InputMode::FiniteV1,
        advertised_capabilities: vec![aq_session_protocol::Capability {
            id: Text::new(wire::CAPABILITY).unwrap(),
            version: wire::VERSION,
        }],
    };
    let f: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../../../vendor/aq-phase-terminal-protocol-0.1.0/artifacts/fixtures.json"
    ))
    .unwrap();
    Arc::new(Relay {
        terminal: terminal(),
        attempt: Uuid::from_u128(3),
        journal: Weak::new(),
        peer: peer(),
        started: RetainedStarted::Frozen(
            serde_json::from_value(f["started_request"].clone()).unwrap(),
        ),
        policy: negotiated.clone(),
        polling: tokio::sync::Mutex::new(OutputPoll {
            http: http.clone(),
            cursor: 0,
            watches: BTreeMap::new(),
        }),
        network: tokio::sync::Mutex::new(Network {
            http,
            registration: Some(q),
            info: None,
            through: 0,
            pending: None,
            rate: OutputRate::default(),
        }),
        draining: AtomicBool::new(false),
        snapshot_requested: AtomicBool::new(false),
        task: Mutex::new(None),
    })
}
// White-box retained transport state only: no LocalPhaseHost or launch token.
type TransportFixture = (
    PhaseOutputRelay,
    Arc<Mutex<Outputs>>,
    Arc<PeerState>,
    tokio::task::JoinHandle<()>,
);
async fn transport_fixture() -> TransportFixture {
    transport_fixture_policy(policy(4, 8)).await
}
async fn transport_fixture_policy(negotiated: TerminalPolicy) -> TransportFixture {
    let s = Arc::new(PeerState {
        policy: Some(negotiated.clone()),
        ..PeerState::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/terminal-relay/register", post(register_peer))
        .route("/v1/terminal-relay/upload", post(upload_peer))
        .route("/v1/terminal-relay/output-poll", post(poll_peer))
        .with_state(s.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = RelayHttp::development_loopback(
        &url,
        &NodeCredential::new("synthetic-node-credential".into()).unwrap(),
    )
    .unwrap();
    let relay = fixture_relay(http, &negotiated);
    let outputs = Arc::new(Mutex::new(Outputs::default()));
    {
        let mut o = outputs.lock().unwrap();
        o.tails
            .attach(terminal(), &local_framing(&negotiated))
            .unwrap();
        o.tails
            .tail_mut(&terminal())
            .unwrap()
            .accept(&ControlEvent::Bytes(b"abcdefgh".to_vec()))
            .unwrap();
        o.owners.insert(Uuid::from_u128(3), relay.clone());
    }
    (
        PhaseOutputRelay {
            owner: relay,
            outputs: Arc::downgrade(&outputs),
        },
        outputs,
        s,
        server,
    )
}
#[tokio::test]
async fn no_watch_and_ambiguous_reply_keep_exact_pending_bytes_while_tail_continues() {
    let (handle, outputs, peer, server) = transport_fixture().await;
    let info = handle.register().await.unwrap();
    assert_eq!((info.session_revision, info.terminal), (77, terminal()));
    assert_eq!(peer.registrations.lock().unwrap().len(), 1);
    assert!(handle.upload_once().await.is_err());
    outputs
        .lock()
        .unwrap()
        .tails
        .tail_mut(&terminal())
        .unwrap()
        .accept(&ControlEvent::Bytes(b"ijklmnopqrst".to_vec()))
        .unwrap();
    assert_eq!(handle.status().unwrap().next_sequence, 6);
    peer.mode.store(2, Ordering::SeqCst);
    assert!(handle.upload_once().await.is_err());
    peer.mode.store(1, Ordering::SeqCst);
    handle.upload_once().await.unwrap().unwrap();
    {
        let uploads = peer.uploads.lock().unwrap();
        assert_eq!(uploads.len(), 3);
        assert!(uploads.windows(2).all(|pair| pair[0] == pair[1]));
    }
    handle.upload_once().await.unwrap().unwrap();
    let uploads = peer.uploads.lock().unwrap();
    let next: PeerUpload = serde_json::from_slice(&uploads[3]).unwrap();
    let gap = &next.gaps[0];
    assert_eq!(
        (gap.first_missing, gap.last_missing, next.frames[0].sequence),
        (3, 3, 4)
    );
    drop(uploads);
    assert_eq!(peer.registrations.lock().unwrap().len(), 1);
    assert_eq!(handle.status().unwrap().next_sequence, 6);
    server.abort();
}
#[tokio::test]
async fn dropped_pipeline_tail_owner_cannot_be_reconstructed_from_transport_history() {
    let (handle, outputs, _peer, server) = transport_fixture().await;
    drop(outputs);
    assert!(handle.register().await.is_err());
    assert!(handle.upload_once().await.is_err());
    assert!(handle.status().is_err());
    server.abort();
}

fn decoded_coverage(uploads: &[Vec<u8>]) -> (usize, Vec<u64>) {
    let mut bytes = 0;
    let mut sequences = vec![];
    for encoded in uploads {
        assert!(encoded.len() <= 256 * 1024);
        let request: PeerUpload = serde_json::from_slice(encoded).unwrap();
        for frame in request.frames {
            bytes += frame.bytes.len();
            sequences.push(frame.sequence);
        }
    }
    (bytes, sequences)
}
#[tokio::test]
async fn high_byte_frames_fit_actual_http_transport_without_losing_sequences() {
    let (relay, outputs, peer, server) = transport_fixture_policy(policy(65536, 1048576)).await;
    peer.mode.store(1, Ordering::SeqCst);
    {
        let mut outputs = outputs.lock().unwrap();
        let tail = outputs.tails.tail_mut(&terminal()).unwrap();
        for _ in 0..4 {
            tail.accept(&ControlEvent::Bytes(vec![255; 65536])).unwrap();
        }
    }
    for _ in 0..16 {
        if relay.upload_once().await.unwrap().is_none() {
            break;
        }
    }
    let (bytes, sequences) = decoded_coverage(&peer.uploads.lock().unwrap());
    // The transport fixture already has one eight-byte literal prefix.
    assert_eq!(bytes, 4 * 65536 + 8);
    assert_eq!(sequences, (1..=9).collect::<Vec<_>>());
    server.abort();
}

async fn check_pending_upload(relay: &PhaseOutputRelay, before: &[u8]) {
    {
        let network = relay.owner.network.lock().await;
        assert_eq!(network.through, 0);
        assert_eq!(
            serde_json::to_vec(&network.pending.as_ref().unwrap().request).unwrap(),
            before
        );
        assert_eq!(network.pending.as_ref().unwrap().request.cursor, 0);
    }
    assert_eq!(relay.owner.polling.lock().await.cursor, 7);
}
async fn cursors(relay: &PhaseOutputRelay) -> (u64, u64) {
    let uploaded = relay.owner.network.lock().await.through;
    (uploaded, relay.owner.polling.lock().await.cursor)
}
#[tokio::test]
async fn watch_poll_keeps_pending_upload_bytes_and_independent_cursors_after_409() {
    let (relay, _outputs, peer, server) = transport_fixture().await;
    assert!(relay.upload_once().await.is_err());
    let before = peer.uploads.lock().unwrap()[0].clone();
    assert_eq!(relay.poll_watch_once().await.unwrap(), 1);
    check_pending_upload(&relay, &before).await;
    peer.mode.store(1, Ordering::SeqCst);
    relay.upload_once().await.unwrap().unwrap();
    assert_eq!(peer.uploads.lock().unwrap()[1], before);
    assert_eq!(cursors(&relay).await, (2, 7));
    assert_eq!(relay.poll_watch_once().await.unwrap(), 1);
    let polls = peer.polls.lock().unwrap();
    let next: wire::RelayPoll = serde_json::from_slice(&polls[1]).unwrap();
    assert_eq!((next.cursor, next.active_subscriptions), (7, 1));
    server.abort();
}
#[tokio::test]
async fn output_poll_never_consumes_control_or_regressing_cursor() {
    let (relay, _outputs, peer, server) = transport_fixture().await;
    peer.poll_mode.store(1, Ordering::SeqCst);
    assert!(relay.poll_watch_once().await.is_err());
    {
        let poll = relay.owner.polling.lock().await;
        assert_eq!((poll.cursor, poll.watches.len()), (0, 0));
    }
    peer.poll_mode.store(0, Ordering::SeqCst);
    relay.poll_watch_once().await.unwrap();
    peer.poll_mode.store(2, Ordering::SeqCst);
    assert!(relay.poll_watch_once().await.is_err());
    assert_eq!(cursors(&relay).await, (0, 7));
    assert!(
        peer.uploads.lock().unwrap().is_empty(),
        "poll must never ACK an effect"
    );
    server.abort();
}
#[tokio::test]
async fn ordinary_publisher_polls_while_upload_is_blocked_and_drop_aborts_both_tasks() {
    let (relay, _outputs, peer, server) = transport_fixture().await;
    peer.mode.store(3, Ordering::SeqCst);
    let publisher = crate::native::runner::publish_output::OutputPublisher::start(relay.clone());
    tokio::time::timeout(Duration::from_secs(2), peer.upload_started.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if !peer.polls.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(peer.uploads.lock().unwrap().len(), 1);
    assert_eq!(relay.owner.polling.lock().await.cursor, 7);
    drop(publisher);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let count = peer.polls.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        peer.polls.lock().unwrap().len(),
        count,
        "dropped publisher must not keep polling"
    );
    peer.release_upload.notify_one();
    server.abort();
}
#[tokio::test]
async fn watch_metadata_is_bounded_expiring_and_never_advances_on_unsupported_effect() {
    let (relay, _outputs, _peer, server) = transport_fixture().await;
    let mut state = relay.owner.polling.lock().await;
    let watch = |id, expires| {
        wire::Effect::Watch(aq_session_protocol::WatchSubscription {
            subscription_id: Uuid::from_u128(id),
            terminal: terminal(),
            principal_id: Text::new("synthetic-viewer").unwrap(),
            expires_at_ms: expires,
        })
    };
    let mut envelope = wire::Envelope {
        version: wire::VERSION,
        capability: Text::new(wire::CAPABILITY).unwrap(),
        peer: peer(),
        exchange_id: Uuid::new_v4(),
        cursor: 1,
        effects: (1..=4).map(|id| watch(id, 100)).collect(),
    };
    assert_eq!(state.accept(&envelope, &terminal(), 1).unwrap(), 4);
    envelope.cursor = 2;
    envelope.effects = vec![watch(33, 100)];
    assert!(state.accept(&envelope, &terminal(), 1).is_err());
    assert_eq!(state.cursor, 1);
    assert_eq!(state.watches.len(), 4);
    envelope.effects = vec![watch(33, 200)];
    assert_eq!(state.accept(&envelope, &terminal(), 100).unwrap(), 1);
    assert_eq!(state.cursor, 2);
    // Watches for this node's other terminals also consume its 32 slots.
    envelope.cursor = 3;
    envelope.effects = (100..131)
        .map(|id| {
            let wire::Effect::Watch(mut w) = watch(id, 200) else {
                unreachable!()
            };
            w.terminal.terminal_id = Uuid::from_u128(1000 + id / 4);
            wire::Effect::Watch(w)
        })
        .collect();
    assert_eq!(state.accept(&envelope, &terminal(), 100).unwrap(), 1);
    assert_eq!(state.watches.len(), 32);
    envelope.cursor = 4;
    let wire::Effect::Watch(mut extra) = watch(999, 200) else {
        unreachable!()
    };
    extra.terminal.terminal_id = Uuid::from_u128(9999);
    envelope.effects = vec![wire::Effect::Watch(extra)];
    assert!(state.accept(&envelope, &terminal(), 100).is_err());
    assert_eq!(state.cursor, 3);
    envelope.cursor = 4;
    envelope.effects = vec![wire::Effect::Fence(wire::Fence {
        terminal: terminal(),
        fence_id: Uuid::new_v4(),
        generation: 1,
        controller: None,
    })];
    assert!(state.accept(&envelope, &terminal(), 100).is_err());
    assert_eq!(state.cursor, 3);
    server.abort();
}

async fn wait_for_uploads(peer: &PeerState, count: usize) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while peer.uploads.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn publisher_recovers_each_load_shed_reason_and_reset_from_acknowledged_sequence() {
    use crate::native::runner::publish_output::OutputPublisher;
    for refusal in 4..=8 {
        let (relay, outputs, peer, server) = transport_fixture_policy(policy(4, 1024)).await;
        peer.mode.store(1, Ordering::SeqCst);
        relay.upload_once().await.unwrap().unwrap();
        assert_eq!(cursors(&relay).await.0, 2);
        let append = |bytes: &[u8]| {
            outputs
                .lock()
                .unwrap()
                .tails
                .tail_mut(&terminal())
                .unwrap()
                .accept(&ControlEvent::Bytes(bytes.to_vec()))
                .unwrap()
        };
        append(b"ijklmnop");
        peer.mode.store(refusal, Ordering::SeqCst);
        let publisher = OutputPublisher::start(relay.clone());
        wait_for_uploads(&peer, 2).await;
        append(b"qrstuvwx");
        peer.mode.store(1, Ordering::SeqCst);
        wait_for_uploads(&peer, 4).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while cursors(&relay).await.0 != 6 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        publisher.check().unwrap();
        let uploads = peer.uploads.lock().unwrap();
        assert_eq!(uploads[1], uploads[2], "exact retry for refusal {refusal}");
        let accepted: Vec<_> = peer
            .accepted
            .lock()
            .unwrap()
            .iter()
            .flat_map(|q| {
                assert!(q.gaps.is_empty());
                q.frames.iter().map(|f| f.sequence).collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(
            accepted,
            vec![1, 2, 3, 4, 5, 6],
            "gapless, duplicate-free delivery for refusal {refusal}"
        );
        drop(uploads);
        drop(publisher);
        server.abort();
    }
}

#[derive(Clone)]
struct AlarmLog(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for AlarmLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn refused_upload_alarms_and_reports_reason_while_terminal_keeps_flowing() {
    use crate::native::runner::publish_output::OutputPublisher;
    let (relay, outputs, peer, server) = transport_fixture_policy(policy(4, 65536)).await;
    peer.mode.store(5, Ordering::SeqCst);
    let log = AlarmLog(Arc::default());
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let publisher = tracing::subscriber::with_default(subscriber, || {
        OutputPublisher::start_with_window(relay.clone(), Duration::from_millis(100))
    });
    wait_for_uploads(&peer, 1).await;
    let initial = relay.status().unwrap().next_sequence;
    tokio::time::timeout(Duration::from_secs(2), async {
        while publisher.check().is_ok() {
            outputs
                .lock()
                .unwrap()
                .tails
                .tail_mut(&terminal())
                .unwrap()
                .accept(&ControlEvent::Bytes(b"flow".to_vec()))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(relay.status().unwrap().next_sequence > initial);
    assert!(
        publisher
            .check()
            .unwrap_err()
            .to_string()
            .contains("observation_refusal")
    );
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("output_upload_stalled"), "{logged}");
    assert!(logged.contains("observation_refusal"), "{logged}");
    assert_eq!(cursors(&relay).await.0, 0);
    drop(publisher);
    server.abort();
}

#[tokio::test]
async fn publisher_does_not_treat_absent_human_watch_as_observation_loss() {
    use crate::native::runner::publish_output::OutputPublisher;
    let (relay, _outputs, peer, server) = transport_fixture().await;
    let publisher = OutputPublisher::start_with_window(relay, Duration::from_millis(20));
    wait_for_uploads(&peer, 1).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    publisher.check().unwrap();
    drop(publisher);
    server.abort();
}
