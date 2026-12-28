//! The installed service entry point registers a node and runs both Docker
//! adapters against loopback peers. Docker Engine is emulated on a private
//! Unix socket. The worker, session host, tmux, driver and checkpoint CLI run.
use super::*;
use aq_admission::scoped_presence as presence;
use aq_lifecycle_protocol as lifecycle;
use aq_node_service::{AqGitConfig, EnrollmentFile, Layout, ServiceConfig};
use aq_observation_admission as observations;
use aq_worker::artifact_client::{ArtifactTransferStatus, BeginArtifact, CommitArtifact};
use aq_worker::backend::docker_local::{DockerMethod, DockerRequest, DockerTransport};
use axum::{body::Bytes, extract::State as AxumState, http::StatusCode, routing::put};
use std::time::Duration;
use tokio::{process::Child, sync::watch};

#[path = "../docker_double.rs"]
mod docker_double;
use docker_double::{Runner, ScriptedDocker};

const WAIT: Uuid = Uuid::from_u128(0x5731);
const APPROVAL: Uuid = Uuid::from_u128(0x5732);
const EFFECT: Uuid = Uuid::from_u128(0x5733);
const SUMMARY: &str = "Retained context from the installed checkpoint command.";
const OWNER_WAIT_SOURCE: &str = "owner wait fixture";

#[derive(Default)]
struct Ledger {
    binding: Option<lifecycle::Binding>,
    directive: Option<lifecycle::Packet>,
    peer: Option<lifecycle::ConformancePeer>,
    uploads: BTreeMap<Uuid, Upload>,
    reports: Vec<lifecycle::Packet>,
    polls: usize,
    /// Successor continuation lookups (worker-lifecycle/v1) before launch.
    lookups: Vec<Value>,
    observation_owner: Option<observations::Owner>,
    observation_receipts: BTreeMap<Uuid, observations::Receipt>,
    question: Option<Value>,
}
struct Upload {
    begin: BeginArtifact,
    bytes: Vec<u8>,
    receipt: Option<lifecycle::RetentionReceipt>,
}
impl Upload {
    fn status(&self, transfer_id: Uuid) -> Json<ArtifactTransferStatus> {
        Json(ArtifactTransferStatus {
            transfer_id,
            offset: self.bytes.len() as u64,
            bytes: self.begin.bytes,
            state: if self.receipt.is_some() {
                "retained"
            } else {
                "uploading"
            }
            .into(),
            receipt: self.receipt.clone(),
        })
    }
}
type LedgerState = AxumState<Arc<Mutex<Ledger>>>;

fn node_auth(headers: &HeaderMap) {
    assert_eq!(headers["authorization"], "Bearer synthetic-node-secret");
}

async fn put_artifact(
    AxumState(ledger): LedgerState,
    headers: HeaderMap,
    HttpPath(id): HttpPath<Uuid>,
    Query(q): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Json<ArtifactTransferStatus> {
    node_auth(&headers);
    assert_eq!(q["digest"], lifecycle::Digest::of(&body).as_str());
    let mut ledger = ledger.lock().unwrap();
    let upload = ledger.uploads.get_mut(&id).unwrap();
    assert_eq!(q["offset"], upload.bytes.len().to_string());
    upload.bytes.extend_from_slice(&body);
    upload.status(id)
}

async fn fetch_artifact(
    AxumState(ledger): LedgerState,
    headers: HeaderMap,
    HttpPath(receipt_id): HttpPath<Uuid>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    node_auth(&headers);
    let ledger = ledger.lock().unwrap();
    assert_eq!(
        q["attempt_id"],
        ledger.binding.as_ref().unwrap().attempt_id.to_string()
    );
    let upload = ledger
        .uploads
        .values()
        .find(|u| {
            u.receipt
                .as_ref()
                .is_some_and(|r| r.receipt_id == receipt_id)
        })
        .unwrap();
    let offset: usize = q["offset"].parse().unwrap();
    let limit: usize = q["limit"].parse().unwrap();
    (
        [
            ("content-type", "application/octet-stream".to_string()),
            ("cache-control", "no-store".to_string()),
            ("x-aq-artifact-bytes", upload.bytes.len().to_string()),
            ("x-aq-artifact-offset", offset.to_string()),
        ],
        upload.bytes[offset..(offset + limit).min(upload.bytes.len())].to_vec(),
    )
        .into_response()
}

async fn retain_artifact(
    AxumState(ledger): LedgerState,
    headers: HeaderMap,
    HttpPath(id): HttpPath<Uuid>,
    Json(_commit): Json<CommitArtifact>,
) -> Json<ArtifactTransferStatus> {
    node_auth(&headers);
    let mut ledger = ledger.lock().unwrap();
    let binding_digest = lifecycle::canonical_digest(ledger.binding.as_ref().unwrap()).unwrap();
    let upload = ledger.uploads.get_mut(&id).unwrap();
    assert_eq!(upload.begin.bytes, upload.bytes.len() as u64);
    assert_eq!(
        upload.begin.artifact.digest,
        lifecycle::Digest::of(&upload.bytes)
    );
    let now = aq_handoff_note::now_ms();
    upload
        .receipt
        .get_or_insert_with(|| lifecycle::RetentionReceipt {
            receipt_id: Uuid::new_v4(),
            owner: lifecycle::Text::new("loopback retention ledger").unwrap(),
            binding_digest,
            artifact: upload.begin.artifact.clone(),
            role: upload.begin.role.clone(),
            bytes: upload.begin.bytes,
            retained_at_ms: now,
            retained_until_ms: now + 60_000,
        });
    upload.status(id)
}

fn lifecycle_routes(
    ledger: Arc<Mutex<Ledger>>,
    receipt_mode: watch::Receiver<Option<bool>>,
) -> Router {
    Router::new()
        .route("/v1/worker/lifecycle/directives", get(
            |AxumState(ledger): LedgerState, headers: HeaderMap,
             Query(q): Query<BTreeMap<String, Uuid>>| async move {
                node_auth(&headers);
                let mut ledger = ledger.lock().unwrap();
                assert_eq!(q["attempt_id"], ledger.binding.as_ref().unwrap().attempt_id);
                ledger.polls += 1;
                Json(aq_worker::hibernation::Directives {
                    suspend: ledger.directive.clone(),
                    disk_release: None,
                    continuation: None,
                })
            },
        ))
        .route("/v1/worker/lifecycle/continuation/lookup", post(
            |AxumState(ledger): LedgerState, headers: HeaderMap, Json(q): Json<Value>| async move {
                node_auth(&headers);
                ledger.lock().unwrap().lookups.push(q["successor"].clone());
                // An ordinary admitted launch: no parked predecessor handed off.
                Json(json!({"continuation_id": null}))
            },
        ))
        .route("/v1/worker/lifecycle/packets", post(
            move |AxumState(ledger): LedgerState, headers: HeaderMap, body: Bytes| {
                let mut mode = receipt_mode.clone();
                async move {
                    node_auth(&headers);
                    let packet = lifecycle::decode(&body).unwrap();
                    let is_parking = matches!(packet.body.message, lifecycle::Message::Parking(_));
                    let mut receipt = {
                        let mut ledger = ledger.lock().unwrap();
                        let receipt = ledger.peer.as_mut().unwrap().receive(&packet).unwrap();
                        if is_parking {
                            ledger.reports.push(packet);
                        }
                        receipt
                    };
                    if is_parking && !*mode.wait_for(Option::is_some).await.unwrap().as_ref().unwrap() {
                        receipt.body_digest = lifecycle::Digest::of(b"stale receipt");
                    }
                    Json(receipt)
                }
            },
        ))
        .route("/v1/execution/artifacts/begin", post(
            |AxumState(ledger): LedgerState, headers: HeaderMap, Json(begin): Json<BeginArtifact>| async move {
                node_auth(&headers);
                let mut ledger = ledger.lock().unwrap();
                assert_eq!(begin.attempt_id, ledger.binding.as_ref().unwrap().attempt_id);
                let id = begin.operation_id;
                let upload = ledger.uploads.entry(id).or_insert_with(|| Upload {
                    begin: begin.clone(),
                    bytes: Vec::new(),
                    receipt: None,
                });
                assert_eq!(upload.begin, begin);
                upload.status(id)
            },
        ))
        .route("/v1/worker/lifecycle/effects", post(
            |AxumState(ledger): LedgerState, headers: HeaderMap, Json(mut q): Json<Value>| async move {
                node_auth(&headers);
                assert_eq!(q["fence"]["binding"], json!(ledger.lock().unwrap().binding.as_ref().unwrap()));
                assert_eq!(q["fence"]["continuation"]["wait"]["wait_id"], json!(WAIT));
                assert_eq!(q["operation_ids"], json!([EFFECT]));
                q.sort_all_objects();
                let receipt = lifecycle::ArtifactRef {
                    id: lifecycle::Text::new("effect-ledger").unwrap(),
                    version: lifecycle::Text::new("1").unwrap(),
                    digest: lifecycle::Digest::of(&serde_json::to_vec(&q).unwrap()),
                };
                Json(json!({"fence":q["fence"],"observation":lifecycle::EffectsObservation::Reconciled{receipt}}))
            },
        ))
        .route("/v1/execution/artifacts/retained/{id}", get(fetch_artifact))
        .route("/v1/execution/artifacts/{id}/data", put(put_artifact))
        .route("/v1/execution/artifacts/{id}/commit", post(retain_artifact))
        .route("/v1/agent/questions", post(
            |AxumState(ledger): LedgerState, headers: HeaderMap, Json(body): Json<Value>| async move {
                assert!(headers["authorization"].to_str().unwrap().starts_with(
                    &format!("Bearer {}", aq_agent_channel::CREDENTIAL_PREFIX)));
                let mut ledger = ledger.lock().unwrap();
                assert!(ledger.question.is_none());
                let question = json!({"id": WAIT, "approval": APPROVAL, "question": body["question"], "state": "pending"});
                ledger.question = Some(question.clone());
                Json(question)
            }
        ).get(|AxumState(ledger): LedgerState| async move {
            Json(ledger.lock().unwrap().question.clone().unwrap())
        }))
        .with_state(ledger)
}

fn reference(id: &str) -> ArtifactRef {
    ArtifactRef {
        id: Text::new(id).unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(id.as_bytes()),
    }
}

fn install_config(root: &Path, docker: &Path, codex: bool) -> Layout {
    let mut offer = fixture_offer(codex, true, true);
    let (pins, definitions) = configure_result_fixture(&mut offer, true);
    let definition = root.join("result-definition.json");
    aq_node_service::write_private(&definition, &definitions[pins.adapter.digest.as_str()])
        .unwrap();
    let (claude_adapter, claude_composite) = if codex {
        let mut claude = fixture_offer(false, true, true);
        let (pins, definitions) = configure_result_fixture(&mut claude, true);
        let file = root.join("claude-definition.json");
        aq_node_service::write_private(&file, &definitions[pins.adapter.digest.as_str()]).unwrap();
        (pins.adapter, file)
    } else {
        (pins.adapter.clone(), definition.clone())
    };
    let installed = |name| {
        PathBuf::from(std::env::var_os(name).expect(name))
            .canonicalize()
            .unwrap()
    };
    let program = |name, path: PathBuf| json!({"path":path, "artifact":{"id":name,"version":"1","digest":Digest::of(&fs::read(&path).unwrap())}});
    let helper = program("aq-session-host", installed("AQ_TEST_SESSION_HOST"));
    let tmux = program("tmux", installed("AQ_TEST_TMUX"));
    let runtime = qualification();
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
    let inventory_bytes = serde_json::to_vec(&inventory).unwrap();
    let inventory_path = root.join("inventory.json");
    aq_node_service::write_private(&inventory_path, &inventory_bytes).unwrap();
    let source = &published_phase_fixture()["accept"]["hold"]["source_profile"];
    let negotiation = &published_phase_fixture()["proposal"]["negotiation"];
    let template = format!("sha256:{}", "5".repeat(64));
    let image = format!("docker.io/library/parking-fixture@{template}");
    let mut native = json!({
        "schema_version": 1,
        "state_dir": root,
        "git_root": root.join("git"),
        "git_socket": root.join("placeholder.sock"),
        "capacity": {"slots":1,"memory_bytes":1_u64<<30,"cpu_millis":2000,"disk_bytes":64_u64<<30},
        "runtime": runtime,
        "adapter": claude_adapter,
        "renderer": offer.startup.renderer_qualification,
        "adapter_manifest": root.join("unused-manifest.json"),
        "adapter_manifest_digest": Digest::of(b"unused manifest"),
        "capabilities": offer.offered.offer.required_capabilities,
        "features": offer.offered.required_features,
        "negotiation": negotiation, "source_profile": source,
        "maximum_preparation_ms":30000,
        "inventory_definition": inventory_path,
        "inventory_adapter": inventory.adapter,
        "inventory_evidence": inventory.adapter_qualification,
        "inventory_reference": {"id":format!("{}fixture",presence::QUALIFICATION_PREFIX),
                                "version":"1","digest":Digest::of(&inventory_bytes)},
        "harness_qualifications": [reference("aq.harness/claude-docker-local"), reference("aq.harness/codex-docker-local")],
        "inventory_ttl_ms":10000,
    });
    native["executor"] = json!({
        "kind":"claude-docker-local-result-local-v1", "composite_definition":claude_composite,
        "settings":{
            "environment":pins.environment,
            "host":{
                "root":root,"helper":helper,"tmux":tmux,"renderer":offer.startup.renderer_qualification,
                "columns":120,"rows":40,"claude_executable":"/opt/aq/bin/claude",
                "max_workspace_bytes":268435456,"template":template,
                "docker_local":{"socket":docker,"shared_root_fs":true,"templates":[{"image":image,"digest":template}]}
            }
        }
    });
    if codex {
        native["executor"]["settings"]["codex"] = json!({
            "adapter":pins.adapter,"environment":pins.environment,
            "composite_definition":definition,"executable":"/opt/aq/bin/codex"
        });
    }
    let native_template = root.join("native.json");
    aq_node_service::write_private(&native_template, &serde_json::to_vec(&native).unwrap())
        .unwrap();
    let git = root.join("fixture-git");
    fs::write(&git, include_str!("fixture_git.py")).unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let config = ServiceConfig {
        schema_version: 1,
        profile: "parking".into(),
        machine_key: "parking".into(),
        nodes: 1,
        native_template,
        state_root: root.join("state"),
        runtime_root: Some(root.join("run")),
        aq_git: AqGitConfig {
            binary: git,
            git_executable: "/usr/bin/git".into(),
        },
        manual: None,
        shutdown_grace_ms: 10_000,
        retry: Default::default(),
        kept: Default::default(),
        observations: Default::default(),
        environments: Default::default(),
    };
    let layout = Layout::for_service(root, &config);
    aq_node_service::write_private(
        &layout.service_toml(),
        toml::to_string(&config).unwrap().as_bytes(),
    )
    .unwrap();
    layout
}

fn serve_docker(path: &Path, docker: ScriptedDocker) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    let app = Router::new().fallback(move |mut request: axum::extract::Request| {
        let docker = docker.clone();
        async move {
            let path = request.uri().to_string();
            if path.contains("/containers/aq-checkpoint-probe-")
                && path.ends_with("/wait?condition=not-running")
            {
                let name = path.split('/').nth(3).unwrap();
                docker.set_status(name, "exited");
                return Json(json!({"StatusCode":0})).into_response();
            }
            if path.contains("/attach?") {
                let upgrade = hyper::upgrade::on(&mut request);
                tokio::spawn(async move {
                    // Keep the fixture TUI attached until the Docker writer stops.
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut conn = hyper_util::rt::TokioIo::new(upgrade.await.unwrap());
                    let _ = conn.write_all(b"waiting for owner\r\n").await;
                    let mut input = Vec::new();
                    let _ = conn.read_to_end(&mut input).await;
                });
                return (
                    StatusCode::SWITCHING_PROTOCOLS,
                    [("connection", "Upgrade"), ("upgrade", "tcp")],
                )
                    .into_response();
            }
            let method = match request.method().as_str() {
                "GET" => DockerMethod::Get,
                "POST" => DockerMethod::Post,
                "PUT" => DockerMethod::Put,
                "DELETE" => DockerMethod::Delete,
                other => panic!("unexpected engine method {other}"),
            };
            let body = axum::body::to_bytes(request.into_body(), 16 << 20)
                .await
                .unwrap();
            let reply = docker
                .send(DockerRequest {
                    method,
                    path,
                    content_type: None,
                    body: body.to_vec().into(),
                    max_response_bytes: 16 << 20,
                })
                .await
                .unwrap();
            (StatusCode::from_u16(reply.status).unwrap(), reply.body).into_response()
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
}

async fn observation_status(
    AxumState(ledger): LedgerState,
    headers: HeaderMap,
) -> impl IntoResponse {
    node_auth(&headers);
    let ledger = ledger.lock().unwrap();
    let owner = ledger.observation_owner.clone();
    let admitted_node_boot_id = owner
        .as_ref()
        .map(|owner| owner.current_boot_id)
        .unwrap_or_else(|| identity().boot_id);
    (
        [("cache-control", "no-store")],
        Json(observations::Status {
            version: 1,
            node_id: identity().node_id,
            admitted_node_boot_id,
            owner,
            accepted_through: 0,
        }),
    )
}

async fn observe_transport(
    AxumState(ledger): LedgerState,
    headers: HeaderMap,
    Json(request): Json<observations::Request>,
) -> impl IntoResponse {
    node_auth(&headers);
    let mut ledger = ledger.lock().unwrap();
    let boot_id = match &request.operation {
        observations::Operation::Prepare { boot_id, .. } => *boot_id,
        observations::Operation::Activate { marker } => marker.initial_boot_id,
        observations::Operation::AdvanceBoot { new_boot_id, .. } => *new_boot_id,
    };
    let access = observations::Access {
        node_id: identity().node_id,
        boot_id,
        accepted_through: 0,
        max_pending_distance: observations::MAX_PENDING_DISTANCE,
        new_boot_previously_owned: false,
    };
    let reply = observations::apply(
        ledger.observation_owner.as_ref(),
        ledger.observation_receipts.get(&request.operation_id),
        &request,
        &access,
        Some(Uuid::new_v4()),
    )
    .unwrap()
    .reply;
    ledger
        .observation_receipts
        .insert(request.operation_id, reply.receipt.clone());
    ledger.observation_owner = Some(reply.current_owner.clone());
    ([("cache-control", "no-store")], Json(reply))
}

async fn serve_worker_peer(
    ledger: Arc<Mutex<Ledger>>,
    mode: watch::Receiver<Option<bool>>,
    origin: watch::Receiver<String>,
    registered: tokio::sync::mpsc::UnboundedSender<WorkerIdentity>,
) -> (String, tokio::task::JoinHandle<()>) {
    let client = reqwest::Client::new();
    let app = lifecycle_routes(ledger.clone(), mode)
        .route("/v1/worker/control", post(|headers: HeaderMap, Json(q): Json<Value>| async move {
            node_auth(&headers);
            Json(json!({"schema_version":q["schema_version"],"machine_key":"parking",
                "desired":"running","generation":1,"handoff":[],"slots":1,
                "limits":{"sandbox_headroom_bytes":1,"build_cache_keys_kept":0}}))
        }))
        .route("/v1/worker/probe", post(|headers: HeaderMap, Json(q): Json<Value>| async move {
            node_auth(&headers);
            Json(json!({"nonce":q["nonce"],"server_time":chrono::Utc::now()}))
        }))
        .route("/v1/worker/heartbeat", post(|headers: HeaderMap| async move {
            node_auth(&headers);
            Json(json!({"server_version":"fixture","heartbeat_interval_secs":30}))
        }))
        .route("/v1/worker/profiled/register", post(
            move |headers: HeaderMap, Json(q): Json<aq_admission::transport::TransportDocument>| {
                let registered = registered.clone();
                async move {
                    node_auth(&headers);
                    assert_eq!(headers[aq_admission::node_slots::SLOTS_HEADER], "1");
                    q.validate().unwrap();
                    let aq_admission::transport::TransportDocument::Register(register) = &q else {
                        panic!("register document")
                    };
                    registered.send(register.identity.clone()).unwrap();
                    Json(q)
                }
            }
        ))
        .route("/v1/worker/machine", post(|headers: HeaderMap| async move {
            node_auth(&headers);
            Json(json!({"recorded":true}))
        }))
        .merge(Router::new().route("/v1/worker/observations/transport", post(observe_transport).get(observation_status))
            .with_state(ledger.clone()))
        .route("/v2/worker/agent-session", post(|headers: HeaderMap, Json(q): Json<Value>| async move {
            node_auth(&headers);
            let expires = chrono::Utc::now() + chrono::Duration::minutes(1);
            Json(json!({
                "api_version":1,"token":format!("{}{}", aq_agent_channel::CREDENTIAL_PREFIX, "t".repeat(43)),
                "context":{"credential":{"expires_at":expires.to_rfc3339(),
                    "version":(q["expected_credential_version"].as_u64().unwrap()+1).to_string()}}
            }))
        }))
        .fallback(move |request: axum::extract::Request| {
            let mut origin = origin.clone();
            let client = client.clone();
            async move {
                let (parts, body) = request.into_parts();
                if !parts.uri.path().starts_with("/v1/worker/profiled") {
                    return StatusCode::NOT_FOUND.into_response();
                }
                let origin = origin.wait_for(|value| !value.is_empty()).await.unwrap().clone();
                let data = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                let response = client.request(parts.method, format!("{origin}{}", parts.uri))
                    .headers(parts.headers).body(data).send().await.unwrap();
                (response.status(), response.headers().clone(), response.bytes().await.unwrap()).into_response()
            }
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, task)
}

fn worker_binary() -> PathBuf {
    std::env::var_os("AQ_TEST_WORKER")
        .map(PathBuf::from)
        .or_else(|| option_env!("CARGO_BIN_EXE_aq-worker").map(PathBuf::from))
        .expect("built aq-worker executable or AQ_TEST_WORKER")
}
fn start_service(layout: &Layout, git: &GitPeer, log: &Path) -> Child {
    let output = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    tokio::process::Command::new(worker_binary())
        .arg("run")
        .arg("--service-config")
        .arg(layout.service_toml())
        .env("AQ_FIXTURE_GIT", git._dir.path().join("git.sock"))
        .env("RUST_LOG", "aq_worker=debug,aq_node_service=debug")
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn eventually<T>(label: &str, log: &Path, mut read: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            if let Some(value) = read() {
                return value;
            }
            if let Ok(log) = fs::read_to_string(log) {
                assert!(!log.contains("failed at preparation"), "{label}\n{log}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{label}\n{}", fs::read_to_string(log).unwrap_or_default()))
}

async fn stop_service(child: &mut Child) {
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) },
        0
    );
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("worker service did not stop")
        .unwrap();
    assert!(status.success(), "{status}");
}

fn directives(binding: &lifecycle::Binding) -> (lifecycle::Packet, lifecycle::Packet) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../aq-lifecycle-protocol/artifacts/fixtures.json"
    ))
    .unwrap();
    let packet: lifecycle::Packet =
        serde_json::from_value(fixture["valid_packets"][2].clone()).unwrap();
    let lifecycle::Message::Suspend(mut intent) = packet.body.message else {
        unreachable!()
    };
    intent.binding = binding.clone();
    intent.continuation.wait.wait_id = WAIT;
    intent.issued_at_ms = aq_handoff_note::now_ms();
    intent.deadline_ms = intent.issued_at_ms + 15_000;
    let matching =
        lifecycle::Packet::seal(Uuid::new_v4(), lifecycle::Message::Suspend(intent.clone()))
            .unwrap();
    let mut stale = intent;
    let old_attempt = Uuid::new_v4();
    stale.binding.attempt_id = old_attempt;
    if let aq_lifecycle_protocol::SessionIdentity::Remote { attempt_id, .. } =
        &mut stale.binding.session
    {
        *attempt_id = old_attempt;
    }
    let stale =
        lifecycle::Packet::seal(Uuid::new_v4(), lifecycle::Message::Suspend(stale)).unwrap();
    (stale, matching)
}

fn attempt(journal: &Path, id: Uuid) -> Option<Value> {
    let bytes = fs::read(journal.join("journal.json")).ok()?;
    let mut snapshot: Value = serde_json::from_slice(&bytes).ok()?;
    snapshot["state"]["attempts"]
        .as_object_mut()?
        .remove(&id.to_string())
}

async fn dispatch_parking(codex: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let log = root.join("service.log");
    let socket = root.join("engine.sock");
    let docker = ScriptedDocker::new()
        .root_dir(Some(root.to_str().unwrap()))
        .runner(Runner::StaysRunning);
    let engine = serve_docker(&socket, docker.clone());
    let layout = install_config(root, &socket, codex);
    let layout = layout.for_node(1);
    let current = layout.current(1);
    let journal = current.join("journal");
    let export = synthetic();
    let git = GitPeer::at(
        journal.clone(),
        export.manifest.clone(),
        true,
        Some(current.join("git")),
    );
    let ledger: Arc<Mutex<Ledger>> = Arc::default();
    let (mode, receive_mode) = watch::channel(None);
    let (backend, receive_backend) = watch::channel(String::new());
    let (registered, mut registrations) = tokio::sync::mpsc::unbounded_channel();
    let (server_url, server) =
        serve_worker_peer(ledger.clone(), receive_mode, receive_backend, registered).await;
    EnrollmentFile {
        server_url,
        node_id: identity().node_id,
        credential: "synthetic-node-secret".into(),
        cf_client_id: None,
        cf_client_secret: None,
    }
    .save(&layout.slot_enrollment(1))
    .unwrap();
    let mut child = start_service(&layout, &git, &log);
    let identity = tokio::time::timeout(Duration::from_secs(60), registrations.recv())
        .await
        .unwrap_or_else(|_| panic!("{}", fs::read_to_string(&log).unwrap()))
        .unwrap();
    let inputs = Box::pin(Inputs::start_peer(
        export,
        true,
        0,
        true,
        codex,
        true,
        (true, false),
        Some(RegisteredLaunch {
            identity,
            journal: journal.clone(),
        }),
    ))
    .await;
    inputs.host_report_mode.store(1, Ordering::SeqCst);
    inputs.grant_window_ms.store(55_000, Ordering::SeqCst);
    let binding = inputs.lifecycle_binding.clone();
    let id = binding.attempt_id;
    {
        let mut server = ledger.lock().unwrap();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../aq-lifecycle-protocol/artifacts/fixtures.json"
        ))
        .unwrap();
        server.binding = Some(binding.clone());
        server.peer = Some(
            lifecycle::ConformancePeer::new(
                binding.clone(),
                serde_json::from_value(fixture["advertised_capabilities"].clone()).unwrap(),
            )
            .unwrap(),
        );
    }
    backend.send_replace(inputs.origin.clone());
    let owner = match binding.session {
        lifecycle::SessionIdentity::Remote {
            node_id, boot_id, ..
        } => aq_worker::backend::Ownership {
            node_id,
            boot_id,
            attempt_id: id,
        },
        _ => unreachable!(),
    };
    let boot_id = owner.boot_id;
    let name = owner.deterministic_name();
    let sandbox = eventually("Docker adapter never started", &log, || {
        docker.container(&name).filter(|c| c.status == "running")
    })
    .await;
    assert_eq!(ledger.lock().unwrap().lookups, [json!(binding)]);
    assert!(
        sandbox.layer.values().any(|entry| {
            let bytes = &entry.data;
            let executable = if codex {
                "/opt/aq/bin/codex"
            } else {
                "/opt/aq/bin/claude"
            };
            bytes
                .windows(executable.len())
                .any(|window| window == executable.as_bytes())
        }),
        "expected provider command in staged Docker launch"
    );
    let channel = sandbox.body["HostConfig"]["Mounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["Target"] == "/aq/channel")
        .unwrap();
    let channel =
        PathBuf::from(channel["Source"].as_str().unwrap()).join(aq_agent_channel::SOCKET_NAME);
    let agent = reqwest::Client::builder()
        .unix_socket(channel.clone())
        .build()
        .unwrap();
    let question: Value = agent
        .post("http://aq/v1/agent/questions")
        .json(&json!({"question":"Approve generated change?"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(question["id"], json!(WAIT));
    let running = eventually(
        "native host never recorded Running or polled directives",
        &log,
        || {
            let a = attempt(&journal, id)?;
            (!a["native_host"]["running"].is_null() && ledger.lock().unwrap().polls > 0)
                .then_some(a)
        },
    )
    .await;
    let result = &running["result"];
    let work: PathBuf =
        serde_json::from_value(result["scope"]["workspace"]["path"].clone()).unwrap();
    let checkpoint = aq_worker::hibernation::suspend::checkpoint_directory(&work, id);
    let gate = aq_worker::hibernation::InputGate::new(&checkpoint).unwrap();
    assert!(gate.fence().unwrap().is_none());
    assert!(ledger.lock().unwrap().uploads.is_empty());
    let (stale, matching) = directives(&binding);
    if codex {
        let prior = {
            let mut server = ledger.lock().unwrap();
            server.directive = Some(stale);
            server.polls
        };
        eventually("stale directive was never polled", &log, || {
            (ledger.lock().unwrap().polls > prior).then_some(())
        })
        .await;
        assert!(gate.fence().unwrap().is_none());
        assert!(attempt(&journal, id).unwrap()["native_host"]["stopped"].is_null());
    }
    ledger.lock().unwrap().directive = Some(matching);
    let request_url = format!("http://aq{}", aq_agent_channel::CHECKPOINT_PATH);
    let old_challenge = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let response: Value = agent
                .get(&request_url)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if !response.is_null() {
                assert_eq!(
                    response["request"]["continuation"]["wait"]["wait_id"],
                    json!(WAIT)
                );
                break response;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "no checkpoint request\n{}",
            fs::read_to_string(&log).unwrap()
        )
    });
    let summary = json!({"text":SUMMARY,"context_references":[],"pending_operation_ids":[EFFECT]});
    let read = agent
        .get("http://aq/v1/agent/questions")
        .send()
        .await
        .unwrap();
    assert_eq!(
        read.error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        question
    );
    let stale = agent
        .post(&request_url)
        .json(&json!({"challenge": old_challenge, "summary": summary}))
        .send()
        .await
        .unwrap();
    assert!(stale.status().is_client_error());
    assert!(gate.fence().unwrap().is_none());
    let challenge: Value = agent
        .get(&request_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let accepted_operation_id: Uuid =
        serde_json::from_value(challenge["last_accepted_operation_id"].clone()).unwrap();
    assert_ne!(
        challenge["last_accepted_operation_id"],
        old_challenge["last_accepted_operation_id"]
    );
    let checkpoint_cli = sandbox.body["HostConfig"]["Mounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["Target"] == "/opt/aq/bin/aq-worker")
        .unwrap();
    assert_eq!(checkpoint_cli["ReadOnly"], true);
    let mut submit = tokio::process::Command::new(checkpoint_cli["Source"].as_str().unwrap())
        .args(["harness-checkpoint", "--wait-id", &WAIT.to_string()])
        .env("AQ_CHANNEL", format!("unix:{}", channel.display()))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    submit
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&summary).unwrap())
        .await
        .unwrap();
    let mut lines = tokio::io::BufReader::new(submit.stdout.take().unwrap()).lines();
    assert_eq!(
        lines.next_line().await.unwrap().as_deref(),
        Some("Checkpoint accepted by the worker. Waiting for suspension.")
    );
    let packet = eventually("no parking report", &log, || {
        ledger.lock().unwrap().reports.first().cloned()
    })
    .await;
    let lifecycle::Message::Parking(report) = &packet.body.message else {
        unreachable!()
    };
    assert_eq!(report.binding, binding);
    assert_eq!(report.continuation.wait.wait_id, WAIT);
    assert_eq!(
        report.disposition,
        lifecycle::SuspensionDisposition::RetainedSuspended
    );
    assert_eq!(
        gate.fence().unwrap().unwrap().last_accepted_operation_id,
        Some(accepted_operation_id)
    );
    assert!(gate.admit(Uuid::new_v4()).is_err());
    let stopped = attempt(&journal, id).unwrap();
    let host: aq_session_host::HostObservation =
        serde_json::from_value(stopped["native_host"]["stopped"]["observation"].clone()).unwrap();
    assert!(host.kernel_wait_echild);
    let writer_set = lifecycle::Digest::of(
        &serde_json::to_vec(&(
            &host.guardian,
            aq_worker::backend::SandboxIdentity {
                kind: aq_worker::backend::BackendKind::DockerLocal,
                backend_id: name.clone(),
                owner,
            },
            sandbox.id,
        ))
        .unwrap(),
    );
    assert!(
        matches!(&report.stop, lifecycle::StopObservation::ReportedStopped {
        guardian_instance_id, writer_set_digest, writer_count, ..
    } if *guardian_instance_id == host.guardian.intent.launch_id
        && *writer_set_digest == writer_set && *writer_count as u64 == host.reaped_count)
    );
    assert_eq!(docker.container(&name).unwrap().status, "exited");
    assert_eq!(
        stopped["result"]["scope"]["binding"],
        result["scope"]["binding"]
    );
    assert!(stopped["result"]["claim"].is_null());
    assert!(stopped["result"]["receipt"].is_null());
    assert_eq!(stopped["result"]["source"], result["source"]);
    assert!(current.join("journal").is_dir());
    {
        let server = ledger.lock().unwrap();
        assert_eq!(server.uploads.len(), 4);
        let retained = |role| {
            server
                .uploads
                .values()
                .find(|upload| {
                    upload.begin.role == role
                        && report
                            .central_receipts
                            .contains(upload.receipt.as_ref().unwrap())
                })
                .unwrap()
        };
        let source = aq_worker::hibernation::archive::SourceArchive::from_bytes(
            &retained(lifecycle::ArtifactRole::Source).bytes,
        )
        .unwrap();
        assert!(source.decoded().unwrap().iter().any(|(path, data)| {
            *path == "retained.txt" && data == OWNER_WAIT_SOURCE.as_bytes()
        }));
        let checkpoint: lifecycle::Checkpoint =
            serde_json::from_slice(&retained(lifecycle::ArtifactRole::Checkpoint).bytes).unwrap();
        assert_eq!(checkpoint.binding, binding);
        let lifecycle::CheckpointClaim::Supplied { summary, .. } = checkpoint.claim else {
            panic!("no supplied checkpoint")
        };
        assert_eq!(summary.text.as_str(), SUMMARY);
        assert_eq!(summary.pending_operation_ids, [EFFECT]);
        let proof = retained(lifecycle::ArtifactRole::Result)
            .receipt
            .as_ref()
            .unwrap();
        assert_eq!(
            lifecycle::stop_proof_receipt(&report.stop, &report.central_receipts),
            Some(proof)
        );
        assert_eq!(server.question.as_ref(), Some(&question));
    }
    let available_polls = || {
        inputs
            .scoped_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(route, q)| route == "poll" && q["available"]["slots"] == 1)
            .count()
    };
    assert_eq!(available_polls(), 1);
    let reports_before_restart = if codex {
        mode.send_replace(Some(false));
        let reason = eventually("invalid parking receipt never held the slot", &log, || {
            layout.held_reason(1)
        })
        .await;
        assert!(
            reason.contains("identity or digest conflict") && reason.contains(&id.to_string()),
            "{reason}"
        );
        assert!(attempt(&journal, id).is_some());
        assert_eq!(available_polls(), 1);
        println!("stale receipt hold: {reason}");
        stop_service(&mut child).await;
        let count = ledger.lock().unwrap().reports.len();
        child = start_service(&layout, &git, &log);
        Some(count)
    } else {
        None
    };
    mode.send_replace(Some(true));
    let archived = eventually(
        "retained receipt did not release the service slot",
        &log,
        || {
            fs::read_dir(layout.archive_dir(1))
                .ok()?
                .filter_map(Result::ok)
                .find(|e| {
                    e.path()
                        .join(format!("owner-wait/{id}/suspension.json"))
                        .is_file()
                })
        },
    )
    .await;
    let dir = archived.path().join("owner-wait").join(id.to_string());
    let parked = aq_worker::hibernation::Suspender::retained_parking(&dir, &binding)
        .unwrap()
        .unwrap();
    parked.receipt.validate_against(&packet).unwrap();
    assert_eq!(&parked.report, report);
    eventually(
        "released slot did not poll with capacity again",
        &log,
        || (available_polls() > 1).then_some(()),
    )
    .await;
    if codex {
        let restarted = registrations.try_recv().unwrap();
        assert_ne!(restarted.boot_id, boot_id);
    }
    {
        let server = ledger.lock().unwrap();
        assert!(server.reports.iter().all(|r| r == &packet));
        if let Some(count) = reports_before_restart {
            assert!(server.reports.len() > count);
        }
        assert_eq!(server.question.as_ref(), Some(&question));
    }
    println!(
        "provider={} boot={boot_id} attempt={id} wait={WAIT} continuation={} parking={}",
        if codex { "codex" } else { "claude" },
        report.continuation.continuation_id,
        packet.body.message_id
    );
    stop_service(&mut child).await;
    submit.kill().await.unwrap();
    server.abort();
    engine.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs AQ_TEST_TMUX (tmux 3.4) and AQ_TEST_SESSION_HOST"]
async fn registered_claude_parking_releases_after_receipt() {
    Box::pin(dispatch_parking(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs AQ_TEST_TMUX (tmux 3.4) and AQ_TEST_SESSION_HOST"]
async fn registered_codex_parking_holds_stale_receipt_and_replays_on_restart() {
    Box::pin(dispatch_parking(true)).await;
}
