//! Recovery with an actual imported aq-git retention and an unacknowledged result file.
use super::*;
use std::os::unix::fs::MetadataExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned AQ_GIT_TEST_BINARY/SHA256 and freshly built AQ_WORKER_TEST_BINARY"]
async fn recovery_refusals_preserve_durable_retention_and_pending_result_identity() {
    let _clock = crate::native::http::test_clock::TestClock::new();
    let (exe, pin) = pinned_hydration_git();
    let worker = PathBuf::from(std::env::var_os("AQ_WORKER_TEST_BINARY").expect("built worker"));
    let repository = tempfile::tempdir().unwrap();
    let repo = repository.path().join("repository");
    let oid = committed_fixture(&repo);
    let central = repository.path().join("central");
    let export = CentralRepository {
        exe: &exe,
        root: &central,
        id: Uuid::new_v4(),
    }
    .export(&repo, oid.clone());
    let healthy_export = Export {
        manifest: export.manifest.clone(),
        manifest_bytes: export.manifest_bytes.clone(),
        bundle: export.bundle.clone(),
    };
    let mut h = Inputs::new_result(export).await;
    fs::set_permissions(h._dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let service = crate::source::GitService::start_with_git(
        &exe,
        &pin,
        &h._dir.path().join("git"),
        Path::new(aq_node_git::test_support::git_executable()),
    )
    .unwrap();
    let grant = collect_result_fixture(&h, &service.client).await;
    let channel = h
        .pipeline()
        .create_result_channel_in_namespace(
            &grant,
            h._dir.path().join("results"),
            h.result_pins.clone().unwrap(),
        )
        .await
        .unwrap();
    let submission = aq_agent_result_local::Submission::new(
        channel.binding().clone(),
        aq_agent_result_local::SubmissionInput {
            schema_version: 1,
            conclusion: aq_agent_result_local::Conclusion::new(
                "Retained unacknowledged recovery fixture",
            )
            .unwrap(),
        },
    )
    .unwrap();
    let pending = channel.submissions().join("submission.json");
    let pending_bytes = aq_agent_result_local::encode(&submission).unwrap();
    fs::write(&pending, &pending_bytes).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600)).unwrap();
    let initial = h.pipeline().snapshot().await.unwrap();
    let history = initial.attempts[&h.id].result.as_ref().unwrap();
    let checkout = history.scope.workspace.path.clone();
    let source = initial.attempts[&h.id].source.as_ref().unwrap();
    let handle = source.operations["import"].result.as_ref().unwrap()["retention_handle"].clone();
    assert!(!Uuid::parse_str(handle.as_str().unwrap()).unwrap().is_nil());
    let inspect = || {
        service
            .client
            .query(
                source.binding().unwrap(),
                "retention.inspect",
                json!({"handle_id":handle,"limit":1}),
            )
            .unwrap()
    };
    let retention = inspect();
    assert_eq!(retention["state"], "active");
    assert_eq!(retention["id"], handle);
    let journal_bytes = fs::read(h.root.join("journal.json")).unwrap();
    let source_bytes = fs::read(checkout.join("native-input.txt")).unwrap();
    let metadata = fs::metadata(&checkout).unwrap();
    let checkout_identity = (metadata.dev(), metadata.ino());
    let head = aq_node_git::test_support::git(&checkout, &["rev-parse", "HEAD"]);
    assert_eq!(head, oid["hex"].as_str().unwrap());
    assert_eq!(
        crate::native::result::retained_submission(&history.scope).unwrap(),
        Some(submission.clone())
    );
    assert!(!channel.root().join("ack.json").exists());
    // Release live custody, then use the same journal entry points as a restarted service.
    drop(grant);
    drop(h.pipeline.take());
    let (layout, enrollment) = recovery_profile(&h, &worker, &exe);
    let assert_unchanged = || {
        let metadata = fs::metadata(&checkout).unwrap();
        assert_eq!((metadata.dev(), metadata.ino()), checkout_identity);
        assert_eq!(
            aq_node_git::test_support::git(&checkout, &["rev-parse", "HEAD"]),
            head
        );
        assert!(aq_node_git::test_support::git(&checkout, &["status", "--porcelain"]).is_empty());
        assert_eq!(
            fs::read(h.root.join("journal.json")).unwrap(),
            journal_bytes
        );
        assert_eq!(fs::read(&pending).unwrap(), pending_bytes);
        assert!(!channel.root().join("ack.json").exists());
        assert_eq!(
            fs::read(checkout.join("native-input.txt")).unwrap(),
            source_bytes
        );
        assert_eq!(inspect(), retention);
        let reopened = Journal::open(&h.root, identity().node_id, recovery_limits()).unwrap();
        let current = &reopened.state().attempts[&h.id];
        assert_eq!(
            current.source.as_ref().unwrap().operations["import"]
                .result
                .as_ref()
                .unwrap()["retention_handle"],
            handle
        );
        let result = current.result.as_ref().unwrap();
        assert_eq!(
            crate::native::result::retained_submission(&result.scope).unwrap(),
            Some(submission.clone())
        );
        assert!(
            result.claim.is_none()
                && result.report.is_none()
                && result.receipt.is_none()
                && result.salvaged.is_none()
        );
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            serde_json::to_value(history).unwrap()
        );
        assert!(!layout.recovery_recorded(1).exists());
    };
    let invoke = || {
        std::process::Command::new(&worker)
            .env("XDG_CONFIG_HOME", h._dir.path().join("config"))
            .env("XDG_STATE_HOME", h._dir.path().join("state"))
            .args([
                "service",
                "recover-checkout",
                "--profile",
                "recovery",
                "--node",
                "1",
                "--slot",
                "1",
                "--attempt-id",
            ])
            .arg(h.id.to_string())
            .arg("--expected-head")
            .arg(oid["hex"].as_str().unwrap())
            .arg("--original-checkpoint")
            .output()
            .unwrap()
    };
    aq_node_service::write_private(
        &layout.slot_held(1),
        format!("copy_back_refused: attempt {}", h.id).as_bytes(),
    )
    .unwrap();
    let hold_bytes = fs::read(layout.slot_held(1)).unwrap();
    let mut foreign = enrollment.clone();
    foreign.node_id = Uuid::new_v4();
    foreign.save(&layout.slot_enrollment(1)).unwrap();
    let refused = invoke();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("native journal belongs to another node"),
        "{refused:?}"
    );
    assert_unchanged();
    assert_eq!(fs::read(layout.slot_held(1)).unwrap(), hold_bytes);
    enrollment.save(&layout.slot_enrollment(1)).unwrap();
    let wrong_hold = format!("copy_back_refused: attempt {}", Uuid::new_v4());
    aq_node_service::write_private(&layout.slot_held(1), wrong_hold.as_bytes()).unwrap();
    let refused = invoke();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("the slot is held for another attempt"),
        "{refused:?}"
    );
    assert_unchanged();
    assert_eq!(
        fs::read(layout.slot_held(1)).unwrap(),
        wrong_hold.as_bytes()
    );
    aq_node_service::write_private(&layout.slot_held(1), &hold_bytes).unwrap();
    let mut stopped = crate::native::runner::TestStoppedArchive::new(history).await;
    for bad in ["../escape.txt", "/abs.txt"].into_iter().cycle().take(4) {
        let reopened = Journal::open(&h.root, identity().node_id, recovery_limits()).unwrap();
        let history = reopened.state().attempts[&h.id].result.as_ref().unwrap();
        let entries = vec![
            crate::backend::docker_local::tar::TreeEntry::File {
                path: "native-input.txt".into(),
                mode: 0o644,
                data: b"unsafe replacement".to_vec(),
            },
            crate::backend::docker_local::tar::TreeEntry::File {
                path: bad.into(),
                mode: 0o644,
                data: b"refused".to_vec(),
            },
        ];
        let refused = stopped.claim(history, async |_| Ok(entries)).await.unwrap();
        assert_eq!(
            refused.err(),
            Some(("copy_back_refused", Some(bad.to_owned())))
        );
        drop(reopened);
        assert_unchanged();
        assert_eq!(fs::read(layout.slot_held(1)).unwrap(), hold_bytes);
        assert!(!checkout.parent().unwrap().join("escape.txt").exists());
    }
    // A separate safe slot still accepts an offered assignment and records its real grant.
    let healthy = Inputs::new_result(healthy_export).await;
    fs::set_permissions(healthy._dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let healthy_git = crate::source::GitService::start_with_git(
        &exe,
        &pin,
        &healthy._dir.path().join("git"),
        Path::new(aq_node_git::test_support::git_executable()),
    )
    .unwrap();
    let healthy_grant = collect_result_fixture(&healthy, &healthy_git.client).await;
    healthy
        .pipeline()
        .check_phase_execution(&healthy_grant)
        .await
        .unwrap();
    assert!(
        healthy.pipeline().snapshot().await.unwrap().attempts[&healthy.id]
            .phase_execution
            .is_some()
    );
    assert_unchanged();
    assert_eq!(fs::read(layout.slot_held(1)).unwrap(), hold_bytes);
}

fn recovery_limits() -> Limits {
    let mut cap = limits();
    cap.disk_bytes = 64 << 30;
    cap
}

fn recovery_profile(
    h: &Inputs,
    worker: &Path,
    git: &Path,
) -> (aq_node_service::Layout, aq_node_service::EnrollmentFile) {
    assert!(worker.is_file());
    let root = h._dir.path();
    let machine = aq_node_service::Layout {
        node: None,
        config_dir: root.join("config/agent-q/service/recovery"),
        state_root: root.join("state"),
        runtime_root: root.join("run"),
    };
    let layout = machine.for_node(1);
    fs::create_dir_all(layout.current(1).parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(root, layout.current(1)).unwrap();
    let enrollment = aq_node_service::EnrollmentFile {
        server_url: "http://127.0.0.1:9".into(),
        node_id: identity().node_id,
        credential: "synthetic-node-secret".into(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    enrollment.save(&layout.slot_enrollment(1)).unwrap();
    let template = root.join("native.json");
    let (_pins, c) = crate::native::runner::tests::config();
    let reference = |name: &str| aq_session_protocol::ArtifactRef {
        id: aq_session_protocol::Text::new(name).unwrap(),
        version: aq_session_protocol::Text::new("1").unwrap(),
        digest: Digest::of(name.as_bytes()),
    };
    let host = json!({"artifact":reference("host"),"path":"/unused-host"});
    let digest = format!("sha256:{}", "1".repeat(64));
    let executor = json!({"kind":"claude-2.1.318-docker-local-result-local-v1","composite_definition":"/unused-definition",
    "settings":{"environment":reference("environment"),"host":{
        "root":root.join("host"),"claude_executable":"/unused-claude","columns":120,"rows":40,
        "helper":host,"tmux":host,"renderer":c.renderer,"template":digest,"max_workspace_bytes":268435456,
        "docker_local":{"shared_root_fs":true,"socket":root.join("absent.sock"),
            "templates":[{"digest":digest,"image":format!("registry.invalid/template@{digest}")}]}
    }}});
    let mut config = json!({
        "schema_version":1,"state_dir":root,"git_root":root.join("git"),"git_socket":root.join("git.sock"),
        "capacity":recovery_limits(),"runtime":c.runtime,"adapter":c.adapter,"renderer":c.renderer,
        "adapter_manifest":c.adapter_manifest,"adapter_manifest_digest":c.adapter_manifest_digest,
        "capabilities":c.capabilities,"features":c.features,"negotiation":c.negotiation,
        "source_profile":c.source_profile,"maximum_preparation_ms":c.maximum_preparation_ms
    });
    let remaining = json!({
        "inventory_definition":c.inventory_definition,"inventory_reference":c.inventory_reference,
        "inventory_adapter":c.inventory_adapter,"inventory_evidence":c.inventory_evidence,
        "harness_qualifications":c.harness_qualifications,"inventory_ttl_ms":c.inventory_ttl_ms,
        "executor":executor
    });
    config
        .as_object_mut()
        .unwrap()
        .extend(remaining.as_object().unwrap().clone());
    aq_node_service::write_private(&template, &serde_json::to_vec(&config).unwrap()).unwrap();
    let service = aq_node_service::ServiceConfig::parse(&format!(
        "schema_version=1\nprofile=\"recovery\"\nmachine_key=\"recovery\"\nnodes=1\nnative_template={:?}\nstate_root={:?}\nruntime_root={:?}\n[aq_git]\nbinary={:?}\ngit_executable={:?}\n",
        template, machine.state_root, machine.runtime_root, git, aq_node_git::test_support::git_executable())).unwrap();
    service.save(&machine.service_toml()).unwrap();
    (layout, enrollment)
}
