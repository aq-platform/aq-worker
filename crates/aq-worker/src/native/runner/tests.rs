use super::*;
use crate::native::adapter::{AdapterManifest, FilePin, HandoffKind};
use std::os::unix::fs::{PermissionsExt, symlink};
#[path = "../../../tests/support/native_runner_config.rs"]
mod fixture;
pub(crate) use fixture::config;
use fixture::write;

#[tokio::test]
async fn unavailable_executor_refuses_before_any_journal_or_network_admission() {
    let (dir, c) = config();
    let (_, shutdown) = watch::channel(false);
    let worker = WorkerConfig {
        server_url: "http://127.0.0.1:9".into(),
        node_id: Uuid::new_v4(),
        credential: "test-node-credential".into(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    let error = run_once(&worker, c, &mut UnavailableExecutor, shutdown)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("no qualified native executor installed")
    );
    assert!(!dir.path().join("journal").exists());
    assert!(!dir.path().join("materials").exists());
    // The absent inventory file/Git socket would fail if any admission setup had run.
}
#[test]
fn private_config_refuses_symlink_public_mode_and_oversize() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config");
    write(&path, b"{}", 0o600);
    let link = dir.path().join("link");
    symlink(&path, &link).unwrap();
    assert!(config::private_file(&link, 10).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(config::private_file(&path, 10).is_err());
    write(&path, b"too many bytes", 0o600);
    assert!(config::private_file(&path, 10).is_err());
}
#[test]
fn existing_native_state_is_opened_for_validated_recovery() {
    let (dir, c) = config();
    let node = Uuid::new_v4();
    let root = dir.path().join("journal");
    let initial = Journal::create(&root, node, c.capacity.clone()).unwrap();
    let old = initial.state().identity.boot_id;
    drop(initial);
    let reopened = open_journal(&c, node).unwrap();
    assert!(reopened.recovery_required());
    assert_eq!(reopened.state().identity.boot_id, old);
}

#[test]
fn fresh_journal_refuses_orphan_materials_including_dangling_links() {
    let (_dir, c) = config();
    let node = Uuid::new_v4();
    let materials = c.state_dir.join("materials");
    std::fs::create_dir(&materials).unwrap();
    assert!(open_journal(&c, node).is_err());
    assert!(!c.state_dir.join("journal").exists());
    std::fs::remove_dir(&materials).unwrap();
    symlink(c.state_dir.join("missing"), &materials).unwrap();
    assert!(open_journal(&c, node).is_err());
    assert!(!c.state_dir.join("journal").exists());
    std::fs::remove_file(materials).unwrap();
    assert!(open_journal(&c, node).is_ok());
}

#[test]
fn retained_attempts_is_empty_without_journal() {
    let (_dir, c) = config();
    assert!(retained_attempts(&c, Uuid::new_v4()).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_node_presence_renews_inventory_and_bind_paths_poll_while_all_slots_busy() {
    use aq_admission::control::{ControlReply, NativePollPage};
    use aq_admission::scoped_presence::{
        InventoryIdentity, InventoryReceipt, InventorySemantics, ObservationProtocol, Protocol,
        QUALIFICATION_PREFIX, Qualification,
    };
    use aq_admission::transport::Poll;
    use aq_protocol::{ControlResponse, DesiredState, NODE_SLOTS_SCHEMA_VERSION};
    use axum::{Router, extract::State, http::HeaderMap, response::IntoResponse, routing::post};
    use std::sync::{Arc, Mutex};

    let (dir, mut cfg) = config();
    std::fs::create_dir_all(&cfg.git_root).unwrap();
    let qual = Qualification {
        schema_version: 1,
        protocol: Protocol::ScopedMaterialPresenceV1,
        runtime: cfg.runtime.runtime.clone(),
        runtime_qualification: cfg.runtime.qualification.clone(),
        adapter: cfg.inventory_adapter.clone(),
        adapter_qualification: cfg.inventory_evidence.clone(),
        inventory_semantics: InventorySemantics::ProvisionableOnlyAndScopedPresenceV1,
        observation_protocol: ObservationProtocol::GrantIssuanceBoundedBoottimeV1,
        maximum_age_ms: 30_000,
        maximum_ttl_ms: 30_000,
    };
    let qual_bytes = serde_json::to_vec(&qual).unwrap();
    cfg.inventory_definition = dir.path().join("inventory-def.json");
    cfg.inventory_reference.id =
        aq_session_protocol::Text::new(format!("{QUALIFICATION_PREFIX}test")).unwrap();
    cfg.inventory_reference.digest = aq_session_protocol::Digest::of(&qual_bytes);
    write(&cfg.inventory_definition, &qual_bytes, 0o600);
    cfg.inventory_ttl_ms = 1_200;
    cfg.node_git = Some(aq_node_git::test_support::config(&dir.path().join("repos")));
    let pin = serde_json::json!({"artifact": cfg.adapter, "path": dir.path().join("program")});
    let bind = dir.path().canonicalize().unwrap();
    cfg.executor = Some(
        serde_json::from_value(serde_json::json!({
            "kind": "claude-docker-local-result-local-v1",
            "composite_definition": dir.path().join("definition"),
            "settings": {
                "environment": cfg.renderer,
                "host": {
                    "root": dir.path(),
                    "helper": pin,
                    "tmux": pin,
                    "renderer": cfg.renderer,
                    "columns": 120,
                    "rows": 40,
                    "docker_local": {
                        "socket": dir.path().join("offline.sock"),
                        "workspace_bind_paths": {
                            "worker_root": bind,
                            "daemon_root": bind,
                        }
                    },
                    "template": format!("sha256:{}", "5".repeat(64)),
                    "claude_executable": "/opt/aq/bin/claude",
                    "max_workspace_bytes": 268435456
                }
            }
        }))
        .unwrap(),
    );

    #[derive(Default)]
    struct Seen {
        inventories: Vec<(u64, Option<String>, Option<String>)>,
        polls: Vec<(u64, u32, Option<String>)>,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let state = seen.clone();
    let probe = |axum::Json(q): axum::Json<serde_json::Value>| async move {
        axum::Json(serde_json::json!({"nonce": q["nonce"], "server_time": "2026-11-17T00:00:00Z"}))
    };
    let inv = |State(state): State<Arc<Mutex<Seen>>>,
               headers: HeaderMap,
               body: axum::body::Bytes| async move {
        let req: aq_admission::scoped_presence::InventoryV2 =
            serde_json::from_slice(&body).unwrap();
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        state.lock().unwrap().inventories.push((
            req.sequence,
            header(crate::native::http::SANDBOX_COPY_BOUND_HEADER),
            header(crate::native::http::TASK_POSTGRES_HEADER),
        ));
        let digest = req.digest().unwrap();
        let receipt = InventoryReceipt {
            schema_version: 1,
            identity: req.identity.clone(),
            negotiation: req.negotiation.clone(),
            inventory: InventoryIdentity {
                operation_id: req.operation_id,
                sequence: req.sequence,
                revision: req.sequence,
                request_digest: digest.clone(),
                snapshot_digest: digest,
            },
            recorded_at_ms: 1_000,
            expires_at_ms: 2_200,
        };
        axum::Json(receipt).into_response()
    };
    let poll = |State(state): State<Arc<Mutex<Seen>>>,
                headers: HeaderMap,
                body: axum::body::Bytes| async move {
        let req: Poll = serde_json::from_slice(&body).unwrap();
        let expansion = headers
            .get("aq-workspace-expansion")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        state
            .lock()
            .unwrap()
            .polls
            .push((req.inventory_sequence, req.available.slots, expansion));
        let page = ControlReply::Poll(NativePollPage {
            schema_version: 1,
            operation_id: req.operation_id,
            identity: req.identity.clone(),
            server_time_ms: 1_000,
            offers: vec![],
            cancellations: vec![],
            next_after: None,
        });
        axum::Json(page).into_response()
    };
    let app = Router::new()
        .route("/v1/worker/probe", post(probe))
        .route("/v1/worker/profiled/inventory-v2", post(inv))
        .route("/v1/worker/profiled/poll", post(poll))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let node_id = Uuid::new_v4();
    let worker = WorkerConfig {
        server_url: url,
        node_id,
        credential: "test-node-credential".into(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    let session = Arc::new(aq_node_service::session::NodeSession::pending());
    session
        .update(&ControlResponse {
            schema_version: NODE_SLOTS_SCHEMA_VERSION,
            machine_key: "desk".into(),
            desired: DesiredState::Running,
            generation: 1,
            handoff: vec![],
            qualification: None,
            harnesses: None,
            slots: Some(2),
            limits: None,
        })
        .unwrap();
    session
        .register_current(|_, _| async { Ok(()) })
        .await
        .unwrap();
    let _slot1 = session.try_queued().unwrap();
    let _slot2 = session.try_queued().unwrap();
    assert!(session.full(), "all slots must be occupied during test");

    for _ in 0..8 {
        keep_node_presence(&worker, &cfg, &session).await.unwrap();
        let now = crate::native::http::boot_ns().unwrap();
        assert!(
            session.inventory.current(now, 0).is_some(),
            "inventory must stay fresh while all slots are busy"
        );
        tokio::time::sleep(std::time::Duration::from_millis(320)).await;
    }

    let seen = seen.lock().unwrap();
    assert!(
        seen.inventories.len() >= 2,
        "expected repeated inventory-v2 refreshes while saturated, got {:?}",
        seen.inventories
    );
    // The node-level report carries the node's sandbox capacity like every slot's report. A
    // streaming executor has no aggregate copy ceiling, so it reports the representable maximum
    // whatever its legacy `max_workspace_bytes` says (docs/operations/workspace-transfers.md);
    // the offline Docker socket here cannot run a task PostgreSQL, so it is reported as "0".
    let streaming_bound = u64::MAX.to_string();
    assert!(
        seen.inventories.iter().all(|(_, bound, postgres)| {
            bound.as_deref() == Some(streaming_bound.as_str()) && postgres.as_deref() == Some("0")
        }),
        "expected sandbox capacity headers on every node inventory, got {:?}",
        seen.inventories
    );
    assert!(
        seen.polls.len() >= 2,
        "expected repeated polls while saturated, got {:?}",
        seen.polls
    );
    assert!(
        seen.polls
            .iter()
            .all(|(seq, slots, exp)| *seq > 0 && *slots == 0 && exp.as_deref() == Some("1")),
        "expected capacity-zero polls with aq-workspace-expansion: 1, got {:?}",
        seen.polls
    );
}
