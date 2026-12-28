//! Host Codex executor at the native successor launch boundary
//! (`hibernation::successor`): a synthetic grant and a loopback
//! worker-lifecycle/v1 peer. No host is installed or started.
use super::native_host_scenarios::{HOST_OBSERVATION_WINDOW_MS, ready};
use super::*;
use crate::config::WorkerConfig;
use crate::hibernation::successor::ContinuationUnsupported;
use crate::native::runner::{CodexExecutor, NativeExecutor};
use tokio::sync::watch;

#[derive(Default)]
struct Lifecycle {
    lookups: Vec<Value>,
    attaches: usize,
}

/// A loopback lifecycle peer answering every lookup with `continuation`.
async fn lifecycle_peer(continuation: Option<Uuid>) -> (WorkerConfig, Arc<Mutex<Lifecycle>>) {
    let seen = Arc::new(Mutex::new(Lifecycle::default()));
    let (lookup, attach) = (seen.clone(), seen.clone());
    let app = Router::new()
        .route(
            "/v1/worker/lifecycle/continuation/lookup",
            post(move |Json(body): Json<Value>| async move {
                lookup.lock().unwrap().lookups.push(body);
                Json(json!({ "continuation_id": continuation }))
            }),
        )
        .route(
            "/v1/worker/lifecycle/continuation",
            post(move || async move {
                attach.lock().unwrap().attaches += 1;
                axum::http::StatusCode::CONFLICT
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let worker = WorkerConfig {
        server_url,
        node_id: Uuid::new_v4(),
        credential: "fixture-node-credential".into(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    (worker, seen)
}

/// An installed host Codex executor (not preflighted: nothing can launch).
fn host_codex() -> CodexExecutor {
    CodexExecutor::new(&WorkerConfig {
        server_url: "https://aq.example.invalid".into(),
        node_id: Uuid::new_v4(),
        credential: "fixture-node-credential".into(),
        cf_client_id: None,
        cf_client_secret: None,
    })
    .unwrap()
}

/// The lookup body AQ expects for this attempt's offered successor.
async fn expected_lookup(h: &Inputs) -> Value {
    let state = h.pipeline().snapshot().await.unwrap();
    let offered = &state.attempts[&h.id].reservation.offer.offered;
    json!({
        "successor": offered.lifecycle_binding,
        "fresh_offer_digest": aq_lifecycle_protocol::canonical_digest(&offered.offer).unwrap(),
    })
}

async fn no_host_started(h: &Inputs) {
    let state = h.pipeline().snapshot().await.unwrap();
    assert!(state.attempts[&h.id].native_host.is_none());
    // No launch was begun: the host registry has no entry for the attempt.
    let history = h.pipeline().phase_host_history(h.id);
    assert!(
        history
            .as_ref()
            .is_err_and(|e| e.to_string() == "native host attempt absent"),
        "{:?}",
        history.map(|h| h.is_some())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_codex_refuses_a_successor_continuation_before_attachment_and_launch() {
    let (h, _git, grant) = ready(HOST_OBSERVATION_WINDOW_MS).await;
    let continuation = Uuid::new_v4();
    let (worker, seen) = lifecycle_peer(Some(continuation)).await;
    let mut executor = host_codex().with_lifecycle(&worker).unwrap();
    let (_tx, rx) = watch::channel(false);
    let error = executor
        .execute(h.pipeline().clone(), grant, rx)
        .await
        .unwrap_err();
    let refused = error
        .downcast_ref::<ContinuationUnsupported>()
        .unwrap_or_else(|| panic!("typed refusal expected: {error:#}"));
    assert_eq!(refused.continuation_id, continuation);
    assert_eq!(refused.successor_attempt_id, {
        let state = h.pipeline().snapshot().await.unwrap();
        state.attempts[&h.id]
            .reservation
            .offer
            .offered
            .lifecycle_binding
            .attempt_id
    });
    assert!(format!("{error:#}").contains("launch refused before attachment"));
    let expected = expected_lookup(&h).await;
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.lookups, [expected], "one lookup precedes the launch");
        assert_eq!(seen.attaches, 0, "the continuation stays unattached");
    }
    no_host_started(&h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_codex_without_continuation_or_lifecycle_proceeds_to_its_launch_path() {
    // A null lookup: execution goes on to the unchanged launch path, which here
    // stops at the absent preflight (no installed host in this fixture).
    let (h, _git, grant) = ready(HOST_OBSERVATION_WINDOW_MS).await;
    let (worker, seen) = lifecycle_peer(None).await;
    let mut executor = host_codex().with_lifecycle(&worker).unwrap();
    let (_tx, rx) = watch::channel(false);
    let error = executor
        .execute(h.pipeline().clone(), grant, rx)
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<ContinuationUnsupported>().is_none());
    assert_eq!(format!("{error:#}"), "Codex executor not preflighted");
    let expected = expected_lookup(&h).await;
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.lookups, [expected]);
        assert_eq!(seen.attaches, 0);
    }
    no_host_started(&h).await;

    // No lifecycle connection: no lookup at all, the same launch path.
    let (h, _git, grant) = ready(HOST_OBSERVATION_WINDOW_MS).await;
    let mut executor = host_codex();
    let (_tx, rx) = watch::channel(false);
    let error = executor
        .execute(h.pipeline().clone(), grant, rx)
        .await
        .unwrap_err();
    assert_eq!(format!("{error:#}"), "Codex executor not preflighted");
    no_host_started(&h).await;
}
