//! Exercise provisioning on the existing native recovery path and its private journal fixtures.
use super::*;
use crate::native::launch::services::{Backend, Provisioning, ServiceRefusal, evidence};
use aq_node_git::workspaces::{Service, Workspaces};
use aq_sandbox_archive::task_postgres::GateOutcome;

fn postgres(backend: Backend) -> Provisioning {
    Provisioning::decide_for_test(
        true,
        Workspaces {
            services: vec![Service::Postgres],
            ..Default::default()
        },
        backend,
        true,
    )
}

#[tokio::test]
async fn refused_postgres_closure_sends_unavailable_for_both_profiles() {
    for refresh in [false, true] {
        let (dir, config) = super::super::super::tests::config();
        let mut attempt = terminal_attempt(refresh, false);
        let host = attempt.native_host.as_mut().unwrap();
        let id = host.intent.binding.attempt_id;
        host.running = None;
        host.terminal = None;
        host.refresh_terminal = None;
        host.start_intended = false;
        host.intent.host_root = dir.path().into();
        host.intent.provisioning = Some(postgres(Backend::NativeHost));
        let marker = dir.path().join("harness-ran");
        let launch = || -> Result<()> {
            host.intent
                .provisioning
                .as_ref()
                .unwrap()
                .require_available()?;
            std::fs::write(&marker, "ran")?;
            Ok(())
        };
        assert!(launch().unwrap_err().is::<ServiceRefusal>());
        assert!(!marker.exists());

        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = Router::new().route(
            "/v1/worker/profiled-v2/launch-closure",
            post(move |Json(body): Json<Value>| {
                seen.lock().unwrap().push(body);
                // Leave the outbox unacknowledged so the next recovery must replay it.
                async { StatusCode::CONFLICT }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let worker = worker(&url, Uuid::from_u128(1));
        let root = config.state_dir.join("journal");
        let mut journal = Journal::create(&root, worker.node_id, config.capacity.clone()).unwrap();
        journal.insert_synthetic(7, vec![(id, attempt)]).unwrap();
        drop(journal);
        for _ in 0..2 {
            assert!(reconcile_native(&worker, &config, id).await.is_err());
        }
        server.abort();
        assert!(!marker.exists());
        let journal = Journal::open(&root, worker.node_id, config.capacity.clone()).unwrap();
        let host = journal.state().attempts[&id].native_host.as_ref().unwrap();
        let request = &host.closure.as_ref().unwrap().request;
        request.validate().unwrap();
        let mut calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], calls[1]);
        let mut body = calls.pop().unwrap();
        let evidence = body
            .as_object_mut()
            .unwrap()
            .remove("service_provisioning")
            .unwrap();
        assert_eq!(body, serde_json::to_value(request).unwrap()["envelope"]);
        assert_eq!(evidence["backend"], "native");
        assert_eq!(evidence["workspace_required"], true);
        assert_eq!(evidence["services"][0]["service"], "postgres");
        assert_eq!(evidence["services"][0]["status"], "unavailable");
        assert_eq!(
            evidence["services"][0]["reason"],
            "required_service_unavailable"
        );
    }
}

#[tokio::test]
async fn provisioning_recovery_uses_retained_gate_success_and_never_assumes_running_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    let mut attempt = terminal_attempt(false, false);
    let host = attempt.native_host.as_mut().unwrap();
    host.intent.host_root = dir.path().into();
    host.intent.provisioning = Some(postgres(Backend::DockerLocal));
    let pending = evidence(host, false).await.unwrap().unwrap();
    assert_eq!(pending.services[0].status, "unavailable");
    let driver = crate::native::launch::claude_driver_dir(dir.path(), host.intent.launch_id);
    std::fs::create_dir(&driver).unwrap();
    GateOutcome::observed(b"0\n", b"PostgreSQL 17.7\n")
        .retain(&driver)
        .unwrap();
    // Round-trip the journal and read its evidence after restart, with no live backend.
    let attempt: Attempt = serde_json::from_slice(&serde_json::to_vec(&attempt).unwrap()).unwrap();
    let observed = evidence(attempt.native_host.as_ref().unwrap(), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.services[0].status, "provided");
    assert_eq!(
        observed.services[0].version.as_deref(),
        Some("PostgreSQL 17.7")
    );
}

#[tokio::test]
async fn postgres_started_is_prompt_and_stop_never_requires_a_marker() {
    use std::os::unix::fs::DirBuilderExt;
    for refresh in [false, true] {
        for marker in [None, Some(b"0\n"), Some(b"1\n")] {
            let (dir, config) = super::super::super::tests::config();
            let mut attempt = terminal_attempt(refresh, false);
            let host = attempt.native_host.as_mut().unwrap();
            let id = host.intent.binding.attempt_id;
            host.intent.host_root = dir.path().into();
            host.intent.provisioning = Some(postgres(Backend::DockerLocal));
            let driver =
                crate::native::launch::claude_driver_dir(dir.path(), host.intent.launch_id);
            std::fs::create_dir(&driver).unwrap();
            let f = fixture(refresh);
            let replies = f.clone();
            let calls = Arc::new(Mutex::new(Vec::new()));
            let seen = calls.clone();
            let app = Router::new().route(
                "/v1/worker/profiled-v2/{path}",
                post(move |Path(path): Path<String>, Json(body): Json<Value>| {
                    seen.lock().unwrap().push(body);
                    let reply = replies[format!("{path}_receipt")].clone();
                    async move { ([("aq-phase-terminal-api-version", "1")], Json(reply)) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let aq_session_protocol::SessionIdentity::Remote { node_id, .. } = attempt
                .reservation
                .offer
                .offered
                .offer
                .binding
                .session
                .clone()
            else {
                panic!()
            };
            let client = NativeClient::from_config(&worker(&url, node_id)).unwrap();
            let mut journal = Journal::create(
                &config.state_dir.join("journal"),
                node_id,
                config.capacity.clone(),
            )
            .unwrap();
            let materials = dir.path().join("materials");
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&materials)
                .unwrap();
            let store =
                MaterialStore::open(&materials, journal.state().identity.clone(), 32).unwrap();
            let profile = TerminalProfile::for_attempt(&attempt).unwrap();
            journal.insert_synthetic(7, vec![(id, attempt)]).unwrap();
            let pipeline = InputPipeline::new(journal, store, client.clone());
            profile.report_started(&pipeline, id).await.unwrap();
            assert_eq!(
                calls.lock().unwrap().as_slice(),
                &[f["started_request"].clone()]
            );

            // Simulate a crash after Started ACK with and without a live replay.
            let mut attempt = pipeline
                .snapshot()
                .await
                .unwrap()
                .attempts
                .remove(&id)
                .unwrap();
            let history = attempt.native_host.as_mut().unwrap();
            history.intent.deadline_ns = u64::MAX;
            history.intent.hard_deadline_ns = u64::MAX;
            if marker == Some(b"0\n") {
                GateOutcome::observed(b"0\n", b"PostgreSQL 17.7\n")
                    .retain(&driver)
                    .unwrap();
                pipeline.report_gate(history).await.unwrap();
            }
            let stopped = stopped_attempt(refresh).native_host.unwrap();
            history.stopped = stopped.stopped;
            if refresh {
                history.refresh_terminal.as_mut().unwrap().stopped =
                    stopped.refresh_terminal.unwrap().stopped;
            } else {
                history.terminal.as_mut().unwrap().stopped = stopped.terminal.unwrap().stopped;
            }
            if marker == Some(b"1\n") {
                GateOutcome::observed(b"1\n", b"PostgreSQL 17.7\n")
                    .retain(&driver)
                    .unwrap();
            }
            let disposition = replay(&client, &attempt, |_| Ok(())).await.unwrap();
            assert_eq!(disposition, ReconcileDisposition::StopReported);
            server.abort();
            let mut calls = calls.lock().unwrap();
            assert_eq!(calls.pop().unwrap(), f["stopped_request"]);
            let mut repeated = calls.pop().unwrap();
            if marker == Some(b"0\n") {
                assert_eq!(calls.pop().unwrap(), repeated);
            }
            let evidence = repeated
                .as_object_mut()
                .unwrap()
                .remove("service_provisioning")
                .unwrap();
            let expected = if marker == Some(b"0\n") {
                "provided"
            } else {
                "unavailable"
            };
            assert_eq!(evidence["services"][0]["status"], expected);
            assert_eq!(repeated, f["started_request"]);
            assert_eq!(calls.len(), 1);
        }
    }
}
