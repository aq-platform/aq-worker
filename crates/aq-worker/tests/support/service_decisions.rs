use anyhow::Result;
use aq_node_git::workspaces::{Service, Workspaces};
use aq_worker::native::launch::services::*;
use uuid::Uuid;
fn plan() -> Workspaces {
    Workspaces {
        services: vec![Service::Postgres],
        ..Workspaces::default()
    }
}
#[test]
fn required_postgres_refuses_host_synthetic_and_featureless_docker_before_harness() {
    for (backend, environments) in [
        (Backend::NativeHost, true),
        (Backend::Synthetic, true),
        (Backend::DockerLocal, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        std::fs::write(
            workspace.with_extension("workspaces.json"),
            serde_json::to_vec(&plan()).unwrap(),
        )
        .unwrap();
        let frozen = aq_node_git::workspaces::load(&workspace).unwrap();
        let decision = Provisioning::decide_for_test(true, frozen, backend, environments);
        let marker = dir.path().join("harness-ran");
        let launch = || -> Result<()> {
            decision.require_available_for_test()?;
            std::fs::write(&marker, "ran")?;
            Ok(())
        };
        let error = launch().unwrap_err();
        assert_eq!(
            error.downcast_ref::<ServiceRefusal>(),
            Some(&ServiceRefusal::RequiredServiceUnavailable {
                service: Service::Postgres,
                backend
            })
        );
        assert!(!marker.exists());
        assert!(!decision.postgres_gate);
        let evidence = serde_json::to_value(&decision).unwrap();
        assert_eq!(evidence["workspace_required"], true);
        assert_eq!(
            evidence["services"],
            serde_json::json!([{"service":"postgres"}])
        );
        assert_eq!(
            evidence["postgres"]["refusal"]["reason"],
            "required_service_unavailable"
        );
    }
}
#[test]
fn launch_logs_structured_service_attribution() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for (required, plan, backend, expected) in [
        (
            true,
            plan(),
            Backend::NativeHost,
            vec![
                "workspace_required=true",
                "read_only_git=false",
                "services=[{\"service\":\"postgres\"}]",
                "backend=\"native_host\"",
                "postgres_gate=false",
                "postgres=\"refused\"",
                "required_service_unavailable: service=postgres backend=native_host",
            ],
        ),
        (
            true,
            Workspaces {
                read_only_git: true,
                ..plan()
            },
            Backend::DockerLocal,
            vec![
                "workspace_required=true",
                "read_only_git=true",
                "services=[{\"service\":\"postgres\"}]",
                "backend=\"docker_local\"",
                "postgres_gate=true",
                "postgres=\"pending_gate\"",
                "refusal=\"\"",
            ],
        ),
        (
            false,
            Workspaces::default(),
            Backend::DockerLocal,
            vec![
                "workspace_required=false",
                "read_only_git=false",
                "services=[]",
                "backend=\"docker_local\"",
                "postgres_gate=false",
                "postgres=\"not_required\"",
                "refusal=\"\"",
            ],
        ),
    ] {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let sink = bytes.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || Capture(sink.clone()))
            .finish();
        let id = Uuid::new_v4();
        tracing::subscriber::with_default(subscriber, || {
            Provisioning::decide_for_test(required, plan, backend, true).log_for_test(id);
        });
        let log = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains(&id.to_string()));
        assert!(log.contains("workspace service provisioning"));
        for expected in expected {
            assert!(log.contains(expected), "missing {expected} in {log}");
        }
    }
}

#[test]
fn docker_postgres_gate_and_absent_service_evidence() {
    let decision = Provisioning::decide_for_test(true, plan(), Backend::DockerLocal, true);
    decision.require_available_for_test().unwrap();
    assert!(decision.postgres_gate);
    assert_eq!(decision.postgres, PostgresProvisioning::PendingGate);
    for required in [true, false] {
        let decision = Provisioning::decide_for_test(
            required,
            Workspaces::default(),
            Backend::DockerLocal,
            true,
        );
        assert_eq!(decision.workspace_required, required);
        assert!(decision.services.is_empty());
        assert!(!decision.postgres_gate);
        assert_eq!(decision.postgres, PostgresProvisioning::NotRequired);
    }
}

// Server schema example pinned by supervisor comment 09669046 at deployed
// ee480b65 (bd9a1c5e, PR #679); the frozen local protocol schemas stay intact.
#[test]
fn provisioning_matches_deployed_server_golden_and_final_gate_outcome() {
    let plan = Provisioning::decide_for_test(true, plan(), Backend::DockerLocal, true);
    let golden: serde_json::Value =
        serde_json::from_slice(include_bytes!("../fixtures/service-provisioning.json")).unwrap();
    assert_eq!(
        serde_json::json!({"service_provisioning":plan.evidence(None)}),
        golden
    );
    use aq_sandbox_archive::task_postgres::GateOutcome;
    for (status, version, provided) in [
        (b"0\n".as_slice(), b"PostgreSQL 17.7\n".as_slice(), true),
        (b"95\n".as_slice(), b"".as_slice(), false),
    ] {
        let gate = GateOutcome::observed(status, version);
        let evidence = serde_json::to_value(plan.evidence(Some(&gate))).unwrap();
        let service = &evidence["services"][0];
        assert_eq!(
            service["status"],
            if provided { "provided" } else { "unavailable" }
        );
        if provided {
            assert_eq!(service["version"], "PostgreSQL 17.7");
            assert!(service.get("reason").is_none());
        } else {
            assert_eq!(service["reason"], "required_service_unavailable");
        }
    }
    for version in [b"".as_slice(), b"invalid\x01version".as_slice()] {
        let gate = GateOutcome::observed(b"0\n", version);
        assert!(gate.provided);
        assert!(gate.version.is_none());
    }
}

#[test]
fn provisioning_no_service_omission_follows_deployed_absent_none_rule() {
    for required in [false, true] {
        let plan = Provisioning::decide_for_test(
            required,
            Workspaces::default(),
            Backend::DockerLocal,
            true,
        );
        let evidence = plan.evidence(None);
        if required {
            assert!(evidence.unwrap().services.is_empty());
        } else {
            assert!(evidence.is_none());
        }
    }
}
