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
    for archives in [view.archive_dir(1), view.reconciliation_dir(1)] {
        fs::create_dir_all(archives.join("unreadable")).unwrap();
        assert!(check().is_err());
        fs::remove_dir_all(archives).unwrap();
        check().unwrap();
    }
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

fn reservation(view: &Layout) -> (Journal, Uuid, Vec<aq_session_protocol::Capability>) {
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
    let capabilities = serde_json::from_value(
        fixture["requests"]["accept"]["acceptance"]["advertised_capabilities"].clone(),
    )
    .unwrap();
    (journal, attempt, capabilities)
}

#[test]
fn matching_archived_journal_and_any_current_attempt_are_protected() {
    let dir = tempfile::tempdir().unwrap();
    let view = view(dir.path());
    let (journal, attempt, _) = reservation(&view);
    let WorkerIdentity {
        node_id: node,
        boot_id: boot,
    } = journal.state().identity.clone();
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

#[test]
fn only_fully_valid_unrelated_pending_archive_is_excluded() {
    use aq_worker::native::journal::{WriteFault, canonical_digest};
    let dir = tempfile::tempdir().unwrap();
    let view = view(dir.path());
    let (mut journal, attempt, capabilities) = reservation(&view);
    let WorkerIdentity {
        node_id: node,
        boot_id: boot,
    } = journal.state().identity.clone();
    let launch = journal.state().attempts[&attempt].reservation.launch_id;
    journal.inject_fault(WriteFault::AfterFileSync);
    let error = journal.begin_accept(attempt, capabilities).unwrap_err();
    assert!(error.to_string().contains("after file fsync"), "{error}");
    drop(journal);
    let check = |c: &Candidate| custody::check(&view, node, boot, c, limits());
    let c = candidate();
    assert_eq!(check(&c).unwrap_err().to_string(), "current: pending write");
    let archive = view.archive_current(1, false).unwrap().unwrap();
    let root = archive.join("journal");
    let pending = root.join("journal.pending");
    let published = root.join("journal.json");
    let first = fs::read(&published).unwrap();
    let second = fs::read(&pending).unwrap();
    let lock = aq_node_service::session::own_state_root(&root).unwrap();
    assert!(check(&c).is_err());
    drop(lock);
    check(&c).unwrap();
    assert!(custody::check(&view, Uuid::new_v4(), boot, &c, limits()).is_err());
    assert!(
        custody::check(
            &view,
            node,
            boot,
            &c,
            Limits {
                disk_bytes: 1,
                ..limits()
            }
        )
        .is_err()
    );
    let mut same = c.clone();
    same.guardian.intent.launch_id = launch;
    assert!(check(&same).is_err());
    same.attempt_id = attempt;
    assert!(check(&same).is_err());
    assert_eq!(fs::read(&published).unwrap(), first);
    assert_eq!(fs::read(&pending).unwrap(), second);
    for path in [&published, &pending] {
        let original = fs::read(path).unwrap();
        fs::write(path, &original[..original.len() / 2]).unwrap();
        assert!(check(&c).is_err());
        fs::write(path, original).unwrap();
    }
    for field in [
        "revision",
        "kernel",
        "reservation",
        "candidate",
        "nested",
        "checksum",
    ] {
        let mut value: Value = serde_json::from_slice(&second).unwrap();
        let record = &mut value["state"]["attempts"][attempt.to_string()];
        match field {
            "revision" => value["state"]["revision"] = json!(5),
            "kernel" => value["state"]["kernel_boot_id"] = json!(Uuid::new_v4()),
            "reservation" => record["reservation"]["launch_id"] = json!(Uuid::new_v4()),
            "candidate" => record["reservation"]["guardian_id"] = json!(c.attempt_id),
            "nested" => record["acceptance_digest"] = Value::Null,
            "checksum" => value["state"]["revision"] = json!(9),
            _ => unreachable!(),
        }
        if field != "checksum" {
            value["digest"] = json!(canonical_digest(&value["state"]).unwrap());
        }
        value.sort_all_objects();
        fs::write(&pending, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(check(&c).is_err(), "{field}");
    }
    fs::write(&pending, second).unwrap();
    check(&c).unwrap();
}

#[test]
fn retained_markers_override_any_archive_and_log_only_fixed_categories() {
    let dir = tempfile::tempdir().unwrap();
    let view = view(dir.path());
    let (journal, attempt, _) = reservation(&view);
    let WorkerIdentity {
        node_id: node,
        boot_id: boot,
    } = journal.state().identity.clone();
    let launch = journal.state().attempts[&attempt].reservation.launch_id;
    drop(journal);
    let root = view.archive_current(1, false).unwrap().unwrap();
    let reason = |c: &Candidate| {
        custody::check(&view, node, boot, c, limits())
            .unwrap_err()
            .to_string()
    };
    let c = candidate();
    let id = c.attempt_id;
    for (name, path) in [
        ("sandbox", root.join(format!("lost-{id}.json"))),
        ("proof", root.join(format!("lost-proof-{id}.json"))),
        (
            "request",
            root.join(format!("terminal-retention-{id}.request.json")),
        ),
        (
            "receipt",
            root.join(format!("terminal-retention-{id}.receipt.json")),
        ),
        (
            "host",
            root.join("host")
                .join(c.guardian.intent.launch_id.to_string()),
        ),
        ("result", root.join("result").join(id.to_string())),
        ("worktree", root.join("git/worktrees").join(id.to_string())),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"private").unwrap();
        assert_eq!(
            reason(&c),
            format!("archive 0: retained {name} journal=valid no match")
        );
        assert_eq!(fs::read(&path).unwrap(), b"private");
        fs::remove_file(path).unwrap();
    }
    let mut same = c;
    same.attempt_id = attempt;
    same.guardian.intent.launch_id = launch;
    fs::create_dir_all(root.join("result").join(attempt.to_string())).unwrap();
    fs::create_dir_all(root.join("git/worktrees").join(attempt.to_string())).unwrap();
    assert_eq!(
        reason(&same),
        "archive 0: retained result,worktree journal=valid match"
    );
    let reduced = Limits {
        disk_bytes: 1,
        ..limits()
    };
    assert_eq!(
        custody::check(&view, node, boot, &same, reduced)
            .unwrap_err()
            .to_string(),
        "archive 0: retained result,worktree journal=capacity match"
    );
    fs::write(root.join("journal/journal.json"), b"private").unwrap();
    assert_eq!(
        reason(&same),
        "archive 0: retained result,worktree journal=unknown"
    );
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
