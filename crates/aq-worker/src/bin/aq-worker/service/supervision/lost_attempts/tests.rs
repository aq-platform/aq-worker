use super::*;
use aq_admission::{startup::NativeOffer, transport::WorkerIdentity};
use aq_worker::{
    backend::docker_local::DockerLocalConfig,
    native::journal::{Limits, RuntimeIdentity},
};
use axum::{
    Json, Router,
    extract::Query,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::fs;

const NODE: Uuid = Uuid::from_u128(11);

fn candidate() -> Candidate {
    let fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/aq-admission-0.1.13/artifacts/started.fixture.json"
    )))
    .unwrap();
    let reply: Reply = serde_json::from_value(json!({
        "schema_version":1, "candidate":{
            "attempt_id":Uuid::from_u128(13), "boot_id":Uuid::from_u128(12), "slot":1,
            "assignment_generation":1, "guardian":fixture["observation"]["guardian"]
        }
    }))
    .unwrap();
    reply.candidate.unwrap()
}

fn view(dir: &Path) -> Layout {
    Layout {
        node: Some(1),
        config_dir: dir.join("config"),
        state_root: dir.to_owned(),
        runtime_root: dir.join("run"),
    }
}
fn limits() -> Limits {
    Limits {
        slots: 1,
        memory_bytes: u64::MAX,
        cpu_millis: u64::MAX,
        disk_bytes: 4096,
    }
}

#[test]
fn original_started_identity_must_match_the_old_assignment() {
    let boot = Uuid::new_v4();
    let mut c = candidate();
    c.validate(NODE, boot).unwrap();
    assert!(c.validate(Uuid::new_v4(), boot).is_err());
    assert!(c.validate(NODE, c.boot_id).is_err());
    c.assignment_generation += 1;
    assert!(c.validate(NODE, boot).is_err());
    c = candidate();
    c.attempt_id = Uuid::new_v4();
    assert!(c.validate(NODE, boot).is_err());
    c = candidate();
    c.boot_id = Uuid::new_v4();
    assert!(c.validate(NODE, boot).is_err());
}

#[test]
fn held_unsealed_or_retained_state_blocks_release_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let view = view(dir.path());
    let boot = Uuid::new_v4();
    let c = candidate();
    let check = || custody::check(&view, NODE, boot, &c, limits());
    check().unwrap();
    fs::create_dir_all(view.slot_state(1)).unwrap();
    for path in [
        view.slot_held(1),
        view.terminal_custody(1, c.attempt_id, 2),
        view.slot_state(1).join(".terminal-moving"),
    ] {
        fs::write(&path, "held").unwrap();
        assert!(check().is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "held");
        fs::remove_file(path).unwrap();
    }
    let current = view.fresh_current(1).unwrap();
    assert!(check().is_err());
    let journal = current.join("journal");
    let _owner = Journal::create_identity(
        &journal,
        WorkerIdentity {
            node_id: NODE,
            boot_id: boot,
        },
        limits(),
    )
    .unwrap();
    assert!(
        Journal::inspect(&journal, NODE, limits()).is_err(),
        "the polling writer retains its lock"
    );
    check().unwrap();
    assert!(custody::check(&view, NODE, Uuid::new_v4(), &c, limits()).is_err());
    assert!(custody::check(&view, Uuid::new_v4(), boot, &c, limits()).is_err());
    let sealed = journal.join("journal.json");
    let raw = fs::read(&sealed).unwrap();
    let mut changed: Value = serde_json::from_slice(&raw).unwrap();
    changed["state"]["revision"] = json!(2);
    fs::write(&sealed, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert_eq!(check().unwrap_err().to_string(), "current: journal seal");
    fs::write(&sealed, &raw).unwrap();
    let alias = current.join("hardlink");
    fs::hard_link(&sealed, &alias).unwrap();
    assert!(check().is_err());
    fs::remove_file(alias).unwrap();
    fs::write(journal.join("journal.pending"), "pending").unwrap();
    assert!(check().is_err());
    fs::remove_file(journal.join("journal.pending")).unwrap();
    check().unwrap();
    fs::create_dir_all(view.archive_dir(1).join("unreadable")).unwrap();
    assert!(check().is_err());
    assert_eq!(fs::read(&sealed).unwrap(), raw);
}

#[test]
fn another_process_cannot_read_past_a_writer_even_with_the_same_boot_id() {
    const ROOT: &str = "AQ_TEST_FOREIGN_JOURNAL";
    let boot = Uuid::from_u128(34);
    if let Some(dir) = std::env::var_os(ROOT) {
        let layout = view(Path::new(&dir));
        let error = custody::check(&layout, NODE, boot, &candidate(), limits()).unwrap_err();
        assert_eq!(error.to_string(), "current: external journal writer");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let layout = view(dir.path());
    let path = layout.fresh_current(1).unwrap().join("journal");
    let owner = Journal::create_identity(
        &path,
        WorkerIdentity {
            node_id: NODE,
            boot_id: boot,
        },
        limits(),
    )
    .unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("another_process_cannot_read_past_a_writer_even_with_the_same_boot_id")
        .env(ROOT, dir.path())
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    drop(owner);
    custody::check(&layout, NODE, boot, &candidate(), limits()).unwrap();
}

#[test]
fn matching_archived_journal_and_any_current_attempt_are_protected() {
    let dir = tempfile::tempdir().unwrap();
    let view = view(dir.path());
    let fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/aq-admission-0.1.7/artifacts/control.fixture.json"
    )))
    .unwrap();
    let identity: WorkerIdentity =
        serde_json::from_value(fixture["requests"]["accept"]["identity"].clone()).unwrap();
    let offer: NativeOffer = serde_json::from_value(fixture["native_offer"].clone()).unwrap();
    let adapter = offer.offered.offer.manifest.harness.adapter.clone();
    let runtime = RuntimeIdentity {
        runtime: adapter.clone(),
        qualification: adapter,
    };
    let current = view.fresh_current(1).unwrap();
    let node = identity.node_id;
    let boot = identity.boot_id;
    let mut journal =
        Journal::create_identity(&current.join("journal"), identity, limits()).unwrap();
    let attempt = journal
        .reserve(
            offer,
            runtime,
            aq_node_service::native_transport::boot_ns().unwrap() + 400_000_000,
            1024,
        )
        .unwrap();
    drop(journal);
    let mut c = candidate();
    assert!(custody::check(&view, node, boot, &c, limits()).is_err());
    let archive = view.archive_current(1, false).unwrap().unwrap();
    custody::check(&view, node, boot, &c, limits()).unwrap();
    // The old reservation exceeds today's capacity. Its sealed assignment
    // remains readable even though ordinary replay must refuse this history.
    let reduced = || Limits {
        disk_bytes: 1,
        ..limits()
    };
    let journal = archive.join("journal");
    assert!(Journal::inspect(&journal, node, reduced()).is_err());
    custody::check(&view, node, boot, &c, reduced()).unwrap();
    let owner = aq_node_service::session::own_state_root(&journal).unwrap();
    assert!(custody::check(&view, node, boot, &c, reduced()).is_err());
    drop(owner);
    c.attempt_id = attempt;
    assert!(custody::check(&view, node, boot, &c, limits()).is_err());
    assert!(custody::check(&view, node, boot, &c, reduced()).is_err());
    let sealed = journal.join("journal.json");
    let raw = fs::read(&sealed).unwrap();
    let mut corrupt: Value = serde_json::from_slice(&raw).unwrap();
    corrupt["state"]["revision"] = json!(99);
    fs::write(&sealed, serde_json::to_vec(&corrupt).unwrap()).unwrap();
    assert!(custody::check(&view, node, boot, &candidate(), reduced()).is_err());
    // An intact seal alone cannot excuse a mismatched index and binding.
    let key = attempt.to_string();
    corrupt["state"]["attempts"][&key]["reservation"]["offer"]["offered"]["offer"]["binding"]["attempt_id"] =
        json!(Uuid::new_v4());
    corrupt["digest"] =
        json!(aq_worker::native::journal::canonical_digest(&corrupt["state"]).unwrap());
    corrupt.sort_all_objects();
    fs::write(&sealed, serde_json::to_vec(&corrupt).unwrap()).unwrap();
    assert!(custody::check(&view, node, boot, &candidate(), reduced()).is_err());
}

async fn sandbox(dir: &Path, containers: Value, volumes: Value) -> DockerLocalConfig {
    let socket = dir.join("sandbox.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let app = Router::new()
        .route(
            "/v1.44/containers/json",
            get(
                move |Query(query): Query<BTreeMap<String, String>>| async move {
                    assert_eq!(query["all"], "true");
                    assert_eq!(
                        serde_json::from_str::<Value>(&query["filters"]).unwrap(),
                        json!({"label":[format!("aq.attempt={}",candidate().attempt_id)]})
                    );
                    Json(containers)
                },
            ),
        )
        .route("/v1.44/volumes", get(move || async move { Json(volumes) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    DockerLocalConfig::new(socket)
}

#[tokio::test]
async fn ambiguous_inventory_stopped_sandboxes_and_orphaned_volumes_all_block_release() {
    for (containers, volumes) in [
        (json!([{"State":"running"}]), json!({"Volumes":[]})),
        (json!([{"State":"exited"}]), json!({"Volumes":[]})),
        (json!([]), json!({"Volumes":[{}]})),
        (json!([]), json!({"Volumes":[], "Warnings":["incomplete"]})),
        (json!([]), json!({})),
        (json!(null), json!({"Volumes":null})),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let docker = sandbox(dir.path(), containers, volumes).await;
        assert!(
            custody::sandbox_absent(&docker, candidate().attempt_id)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn an_empty_slot_releases_only_after_independent_proof_on_the_current_registration() {
    let dir = tempfile::tempdir().unwrap();
    let view = view(dir.path());
    let docker = sandbox(dir.path(), json!([]), json!({"Volumes":null})).await;
    let session = NodeSession::default();
    session
        .update(&aq_protocol::ControlResponse {
            schema_version: aq_protocol::NODE_SLOTS_SCHEMA_VERSION,
            machine_key: "desk".into(),
            desired: aq_protocol::DesiredState::Running,
            generation: 1,
            handoff: vec![],
            qualification: None,
            slots: Some(1),
            limits: None,
            harnesses: None,
        })
        .unwrap();
    session
        .register_current(|_, _| async { Ok(()) })
        .await
        .unwrap();
    session.recovery_slots.lock().unwrap().observe(1, None, 1);
    let boot = session.boot_id;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/worker/lost-attempts",
        post(
            move |Query(query): Query<BTreeMap<String, String>>,
                  Json(request): Json<LostAttemptRelease>| async move {
                assert_eq!(query["boot_id"], boot.to_string());
                let attempt_id = request.attempt_id;
                tx.send(request).unwrap();
                Json(aq_protocol::LostAttemptReleased {
                    schema_version: 1,
                    attempt_id,
                    reason: LostReason::LostAfterReboot,
                    charged: false,
                    released: true,
                    held: None,
                })
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let link = ServerLink::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        "test",
        None,
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let verify = |c| verify_and_release(NODE, &session, &view, c, limits(), &docker, &link);
    let mut same = candidate();
    let now = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    same.guardian.machine_boot_id = now.trim().into();
    same.guardian.pid_namespace = fs::read_link("/proc/self/ns/pid")
        .unwrap()
        .to_str()
        .unwrap()
        .into();
    same.guardian.process =
        aq_session_host::ownership::process_evidence(std::process::id()).unwrap();
    verify(same.clone()).await.unwrap();
    same.guardian.process.pid = u32::MAX;
    verify(same).await.unwrap();
    fs::create_dir_all(view.slot_state(1)).unwrap();
    fs::write(view.slot_held(1), "held").unwrap();
    assert!(verify(candidate()).await.is_err());
    assert!(rx.try_recv().is_err());
    fs::remove_file(view.slot_held(1)).unwrap();
    let path = view.fresh_current(1).unwrap().join("journal");
    let _owner = Journal::create_identity(
        &path,
        WorkerIdentity {
            node_id: NODE,
            boot_id: boot,
        },
        limits(),
    )
    .unwrap();
    let flight = session.inventory.flight();
    assert!(verify(candidate()).await.is_err());
    assert!(rx.try_recv().is_err());
    drop(flight);
    verify(candidate()).await.unwrap();
    assert!(
        Journal::inspect(&path, NODE, limits()).is_err(),
        "sweep must leave writer ownership intact"
    );
    let release = rx.try_recv().unwrap();
    assert_eq!(release.attempt_id, candidate().attempt_id);
    assert_eq!(
        release.proof,
        aq_protocol::StopProof::BootChanged {
            old_boot_id: candidate().guardian.machine_boot_id.parse().unwrap(),
            new_boot_id: now.trim().parse().unwrap()
        }
    );
    assert!(rx.try_recv().is_err());
    server.abort();
}
