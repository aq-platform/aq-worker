//! Run the production native CLI from the qualification image against a
//! loopback admission peer. The Docker source lifecycle uses the same installed
//! Git runtime in docker_local_backend::submodule_docker::workspace_sources.
use super::*;
use aq_admission::scoped_presence as presence;
use aq_worker::{
    config::WorkerConfig,
    native::journal::{Journal, Limits, RuntimeIdentity},
};
use axum::{Json, Router, http::HeaderMap, routing::post};
use sha2::{Digest as _, Sha256};
use std::{
    fs,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const PEER_CREDENTIAL: &str = "native-workspace-fixture";

fn check_auth(headers: &HeaderMap) {
    assert_eq!(
        headers["authorization"],
        format!("Bearer {PEER_CREDENTIAL}")
    );
}

fn packaged_claude_recipe(executable: &Path) -> ArtifactRef {
    // The all-features test build emits a bundle recipe. Read the recipe
    // compiled into the packaged worker that will validate this definition.
    let output = Command::new(executable)
        .arg("ms1-definitions")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut definitions: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut recipe = definitions["recipe"].take();
    recipe
        .as_object_mut()
        .expect("Claude recipe")
        .remove("body");
    serde_json::from_value(recipe).expect("Claude recipe reference")
}

struct Fixture {
    _root: tempfile::TempDir,
    worker: PathBuf,
    native: PathBuf,
    node: Uuid,
    runtime: RuntimeIdentity,
    limits: Limits,
}

impl Fixture {
    fn configure(
        root: tempfile::TempDir,
        install: &Path,
        git: &Path,
        socket: &Path,
        origin: &str,
        node: Uuid,
    ) -> Self {
        let dir = root.path();
        let state = dir.join("state");
        let host = dir.join("host");
        fs::create_dir(&host).unwrap();
        fs::set_permissions(&host, fs::Permissions::from_mode(0o700)).unwrap();
        let worker = dir.join("worker.toml");
        WorkerConfig {
            server_url: origin.into(),
            node_id: node,
            credential: PEER_CREDENTIAL.into(),
            cf_client_id: None,
            cf_client_secret: None,
        }
        .save(&worker)
        .unwrap();

        let mut definition = super::super::result_profile::definition();
        definition.profile =
            aq_worker::native::adapter::result_profile::ResultAdapterKind::Claude2318DockerLocalV1;
        definition.recipe = packaged_claude_recipe(&install.join("aq-worker"));
        let composite = dir.join("composite.json");
        super::super::write_private(&composite, &definition.encode().unwrap());
        let mut executor = executor(None);
        executor["composite_definition"] = json!(composite);
        let settings = &mut executor["settings"];
        settings["environment"] = json!(definition.environment);
        settings["host"]["root"] = json!(host);
        let program = |name: &str| {
            let path = install.join(name);
            json!({"path": path, "artifact": {"id": name, "version":"1",
                "digest": Digest::of(&fs::read(&path).unwrap())}})
        };
        settings["host"]["helper"] = program("aq-session-host");
        settings["host"]["tmux"] = program("tmux");
        // A disposable, unavailable backend keeps this boot in admission.
        // The physical build uses the separate Docker test with a real daemon.
        let unavailable = dir.join("sandbox.sock");
        drop(UnixListener::bind(&unavailable).unwrap());
        settings["host"]["docker_local"]["socket"] = json!(unavailable);
        settings["host"]["docker_local"]["workspace_bind_paths"] =
            json!({"worker_root": dir, "daemon_root": dir});

        let mut wire = native(&state, executor, &["aq.harness/claude-docker-local"]);
        let runtime = RuntimeIdentity {
            runtime: definition.runtime.clone(),
            qualification: reference("qualification"),
        };
        let inventory = presence::Qualification {
            schema_version: 1,
            protocol: presence::Protocol::ScopedMaterialPresenceV1,
            runtime: runtime.runtime.clone(),
            runtime_qualification: runtime.qualification.clone(),
            adapter: reference("fixture.inventory-adapter"),
            adapter_qualification: reference("fixture.inventory-evidence"),
            inventory_semantics: presence::InventorySemantics::ProvisionableOnlyAndScopedPresenceV1,
            observation_protocol: presence::ObservationProtocol::GrantIssuanceBoundedBoottimeV1,
            maximum_age_ms: 30_000,
            maximum_ttl_ms: 30_000,
        };
        let bytes = serde_json::to_vec(&inventory).unwrap();
        let inventory_path = dir.join("inventory.json");
        super::super::write_private(&inventory_path, &bytes);
        let limits = Limits {
            slots: 1,
            memory_bytes: 1 << 30,
            cpu_millis: 1000,
            disk_bytes: 64 << 30,
        };
        wire["adapter"] = json!(definition.artifact().unwrap());
        wire["runtime"] = json!(runtime);
        wire["inventory_definition"] = json!(inventory_path);
        wire["inventory_adapter"] = json!(inventory.adapter);
        wire["inventory_evidence"] = json!(inventory.adapter_qualification);
        wire["inventory_reference"] = json!({"id":format!("{}fixture", presence::QUALIFICATION_PREFIX),
            "version":"1", "digest":Digest::of(&bytes)});
        wire["inventory_ttl_ms"] = json!(10_000);
        wire["git_socket"] = json!(socket);
        wire["capacity"] = json!(limits);
        wire["node_git"] = json!({
            "repositories": dir.join("repositories"), "git": git, "author_name":"Fixture",
            "author_email":"fixture@invalid", "command_timeout_ms":60_000,
            "push_attempts":1, "retry_delay_ms":10
        });
        let native = dir.join("native.json");
        super::super::write_private(&native, &serde_json::to_vec(&wire).unwrap());
        Self {
            _root: root,
            worker,
            native,
            node,
            runtime,
            limits,
        }
    }

    fn command(&self, executable: &Path, mode: &str) -> Command {
        let mut command = Command::new(executable);
        command
            .arg("--config")
            .arg(&self.worker)
            .arg(mode)
            .arg("--native-config")
            .arg(&self.native);
        command
    }
}

fn installed() -> (PathBuf, PathBuf) {
    let path = |name| {
        PathBuf::from(std::env::var_os(name).expect(name))
            .canonicalize()
            .unwrap()
    };
    (
        path("AQ_X4_INSTALL"),
        path("AQ_TEST_GIT_RUNTIME").join("bin/git"),
    )
}

fn hash(path: &Path) -> String {
    let mut file = fs::File::open(path).unwrap();
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest).unwrap();
    format!("{:x}", digest.finalize())
}

async fn admission_peer() -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let registrations: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = registrations.clone();
    let app = Router::new()
        .route(
            "/v1/worker/heartbeat",
            post(|h: HeaderMap| async move {
                check_auth(&h);
                Json(json!({"server_version":"fixture", "heartbeat_interval_secs":30}))
            }),
        )
        .route(
            "/v1/worker/probe",
            post(|h: HeaderMap, Json(body): Json<Value>| async move {
                check_auth(&h);
                Json(json!({"nonce":body["nonce"], "server_time":"2026-12-18T00:00:00Z"}))
            }),
        )
        .route(
            "/v1/worker/profiled/register",
            post(move |h: HeaderMap, Json(body): Json<Value>| async move {
                check_auth(&h);
                seen.lock().unwrap().push(body.clone());
                Json(body)
            }),
        )
        .route(
            "/v1/worker/profiled/inventory-v2",
            post(
                |h: HeaderMap, Json(request): Json<presence::InventoryV2>| async move {
                    check_auth(&h);
                    let request_digest = request.digest().unwrap();
                    Json(presence::InventoryReceipt {
                        schema_version: 1,
                        identity: request.identity,
                        negotiation: request.negotiation,
                        inventory: presence::InventoryIdentity {
                            operation_id: request.operation_id,
                            sequence: request.sequence,
                            revision: 1,
                            request_digest,
                            snapshot_digest: Digest::of(b"fixture inventory snapshot"),
                        },
                        recorded_at_ms: 1,
                        expires_at_ms: 1 + request.ttl_ms,
                    })
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (
        origin,
        registrations,
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }),
    )
}

#[test]
fn packaged_claude_recipe_matches_worker_runtime_contract() {
    use aq_worker::native::adapter::result_profile::{ResultAdapterDefinition, ResultAdapterKind};

    let mut definition = super::super::result_profile::definition();
    definition.profile = ResultAdapterKind::Claude2318DockerLocalV1;
    definition.recipe = packaged_claude_recipe(Path::new(env!("CARGO_BIN_EXE_aq-worker")));
    assert_eq!(definition.recipe, definition.recipe_artifact());
    ResultAdapterDefinition::decode(&definition.encode().unwrap()).unwrap();

    let claude = aq_harness_catalog::catalog().harness("claude").unwrap();
    for (recipe, accepted) in [
        (&claude.recipe, true),
        (&claude.bundle_recipe, cfg!(feature = "provider_records")),
    ] {
        definition.recipe = serde_json::from_value(serde_json::to_value(recipe).unwrap()).unwrap();
        let decoded = ResultAdapterDefinition::decode(&definition.encode().unwrap());
        assert_eq!(
            decoded.is_ok(),
            accepted,
            "Claude recipe version {} acceptance mismatch",
            recipe.version
        );
        if !accepted {
            assert!(
                decoded
                    .unwrap_err()
                    .to_string()
                    .contains("unsupported result adapter contract/recipe/install reservation")
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the extracted native package and verified Git prefix"]
async fn x4_packaged_run_native_registers_probed_features() {
    let (install, git) = installed();
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let git_root = state.join("git");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let aq_git = install.join("aq-git");
    let service =
        aq_node_git::service::GitService::start_with_git(&aq_git, &hash(&aq_git), &git_root, &git)
            .unwrap();
    let socket = fs::read_dir(&git_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "sock"))
        .unwrap();
    let (origin, seen, peer) = admission_peer().await;
    let fixture = Fixture::configure(root, &install, &git, &socket, &origin, Uuid::new_v4());
    let executable = install.join("aq-worker");
    let output = fixture.command(&executable, "run-native").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("NoOffer"));
    let registered = seen.lock().unwrap();
    assert_eq!(registered.len(), 1);
    let capabilities = registered[0]["body"]["capabilities"].as_array().unwrap();
    for feature in ["lfs_v1", "submodule_v1"] {
        assert!(capabilities.contains(&json!({"id":feature,"version":1})));
    }
    let version = Command::new(&executable).arg("--version").output().unwrap();
    assert!(version.status.success());
    println!(
        "{}",
        json!({"version": String::from_utf8(version.stdout).unwrap().trim(),
        "worker_sha256": hash(&executable), "aq_git_sha256": hash(&aq_git),
        "registered_capabilities": capabilities})
    );
    peer.abort();
    drop(service);
}

#[test]
#[ignore = "requires the packaged worker and the pinned rollback executable"]
fn x4_native_pending_journal_survives_upgrade_and_rollback() {
    let (install, git) = installed();
    let older =
        PathBuf::from(std::env::var_os("AQ_X4_ROLLBACK_WORKER").expect("rollback executable"));
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let control: Value = serde_json::from_slice(include_bytes!(
        "../../../../vendor/aq-admission-0.1.7/artifacts/control.fixture.json"
    ))
    .unwrap();
    let identity: aq_admission::transport::WorkerIdentity =
        serde_json::from_value(control["requests"]["poll"]["identity"].clone()).unwrap();
    let offer: aq_admission::startup::NativeOffer =
        serde_json::from_value(control["native_offer"].clone()).unwrap();
    let fixture = Fixture::configure(
        root,
        &install,
        &git,
        &state.join("git.sock"),
        "http://127.0.0.1:1",
        identity.node_id,
    );
    let journal_dir = state.join("journal");
    let mut journal =
        Journal::create_identity(&journal_dir, identity, fixture.limits.clone()).unwrap();
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) },
        0
    );
    let deadline = now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64 + 200_000_000;
    let attempt = journal
        .reserve_with_workspaces(offer, fixture.runtime.clone(), deadline, 1 << 20, true)
        .unwrap();
    drop(journal);
    let journal_file = journal_dir.join("journal.json");
    let pending = fs::read(&journal_file).unwrap();
    assert!(
        Journal::open(&journal_dir, fixture.node, fixture.limits.clone())
            .unwrap()
            .recovery_required()
    );
    let candidate = install.join("aq-worker");
    assert_ne!(hash(&older), hash(&candidate));
    for (phase, exe) in [
        ("before upgrade", &older),
        ("after upgrade", &candidate),
        ("after rollback", &older),
    ] {
        let output = fixture
            .command(exe, "reconcile-native")
            .arg("--attempt-id")
            .arg(attempt.to_string())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{phase}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("NeverExecuted"));
        assert_eq!(
            fs::read(&journal_file).unwrap(),
            pending,
            "{phase} changed the reservation"
        );
        println!(
            "{}",
            json!({"phase":phase, "worker_sha256":hash(exe), "pending_journal_sha256":hash(&journal_file)})
        );
    }
}
