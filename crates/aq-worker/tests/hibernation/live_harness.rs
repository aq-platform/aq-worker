use super::*;
use aq_agent_channel::{AgentChannel, ChannelConfig, CredentialIssuer, IssueFuture, Issued};
use aq_worker::{
<<<<<<< HEAD
    artifact_client::{ArtifactClient, ArtifactTransferStatus, BeginArtifact, CommitArtifact},
    backend::{self as be, PlacementBackend},
    config::WorkerConfig,
    guardian::{self, GuardianIdentity, LaunchBinding, Operation},
    hibernation::http::HttpRetention,
=======
    artifact_client::{ArtifactClient, ArtifactTransferStatus, BeginArtifact},
    backend::{self as be, PlacementBackend},
    config::WorkerConfig,
    guardian::{self, GuardianIdentity, LaunchBinding, Operation},
>>>>>>> refs/remotes/central/main
};
use axum::{
    Json, Router,
    body::Bytes,
<<<<<<< HEAD
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
=======
    extract::{Path as RoutePath, State},
    http::{HeaderMap, StatusCode},
    routing::{post, put},
>>>>>>> refs/remotes/central/main
};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::Child,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const QUESTION: Uuid = Uuid::from_u128(0xc1);
const EFFECT: Uuid = Uuid::from_u128(0xc2);
const TRANSFER: Uuid = Uuid::from_u128(0xc3);
const RECEIPT: Uuid = Uuid::from_u128(0xc4);

struct Issuer;
impl CredentialIssuer for Issuer {
    fn issue(&self, previous: u64) -> IssueFuture<'_> {
        Box::pin(async move {
            Ok(Issued {
                token: agent_token().into(),
                version: previous + 1,
                expires_at_ms: aq_handoff_note::now_ms() + 60_000,
            })
        })
    }
}

fn agent_token() -> String {
    format!("{}{}", aq_agent_channel::CREDENTIAL_PREFIX, "t".repeat(43))
}

fn check_auth(headers: &HeaderMap, token: &str) {
    assert_eq!(headers["authorization"], format!("Bearer {token}"));
}

#[derive(Default)]
struct Central {
    question: Option<Value>,
    opens: usize,
    reads: usize,
<<<<<<< HEAD
    uploads: BTreeMap<Uuid, Upload>,
    refuse_source: bool,
=======
    upload: Option<BeginArtifact>,
    bytes: Vec<u8>,
    receipt: Option<RetentionReceipt>,
>>>>>>> refs/remotes/central/main
    begins: usize,
    commits: usize,
    reconciled: bool,
    effects_calls: usize,
}
type Store = Arc<Mutex<Central>>;

fn coordinator(store: Store) -> Router {
    Router::new()
        .route(
            "/v1/agent/questions",
            post(open_question).get(read_question),
        )
        .route("/v1/execution/artifacts/begin", post(begin))
        .route("/v1/execution/artifacts/{transfer}/data", put(chunk))
        .route("/v1/execution/artifacts/{transfer}/commit", post(commit))
<<<<<<< HEAD
        .route("/v1/execution/artifacts/retained/{receipt}", get(fetch))
=======
>>>>>>> refs/remotes/central/main
        .route("/v1/worker/lifecycle/effects", post(effects))
        .with_state(store)
}

async fn open_question(
    State(state): State<Store>,
    headers: HeaderMap,
    Json(question): Json<Value>,
) -> Json<Value> {
    check_auth(&headers, &agent_token());
    let mut state = state.lock().unwrap();
    assert!(state.question.is_none());
    state.opens += 1;
    let question = json!({
        "id": QUESTION, "wait_id": intent().continuation.wait.wait_id,
        "question": question["question"], "state": "pending", "approval": "pending",
    });
    state.question = Some(question.clone());
    Json(question)
}

async fn read_question(State(state): State<Store>, headers: HeaderMap) -> Json<Value> {
    check_auth(&headers, &agent_token());
    let mut state = state.lock().unwrap();
    state.reads += 1;
    Json(state.question.clone().unwrap())
}

<<<<<<< HEAD
struct Upload {
    begin: BeginArtifact,
    bytes: Vec<u8>,
    chunks: BTreeMap<Uuid, u64>,
    committed: Option<(Uuid, RetentionReceipt)>,
}
impl Upload {
    fn status(&self, transfer_id: Uuid, offset: u64) -> Json<ArtifactTransferStatus> {
        Json(ArtifactTransferStatus {
            transfer_id,
            offset,
            bytes: self.begin.bytes,
            state: if self.committed.is_some() {
=======
impl Central {
    fn status(&self) -> Json<ArtifactTransferStatus> {
        Json(ArtifactTransferStatus {
            transfer_id: TRANSFER,
            offset: self.bytes.len() as u64,
            bytes: self.upload.as_ref().unwrap().bytes,
            state: if self.receipt.is_some() {
>>>>>>> refs/remotes/central/main
                "retained"
            } else {
                "uploading"
            }
            .into(),
<<<<<<< HEAD
            receipt: self.committed.as_ref().map(|(_, receipt)| receipt.clone()),
=======
            receipt: self.receipt.clone(),
>>>>>>> refs/remotes/central/main
        })
    }
}

async fn begin(
    State(state): State<Store>,
    headers: HeaderMap,
    Json(request): Json<BeginArtifact>,
) -> Json<ArtifactTransferStatus> {
    check_auth(&headers, "node");
<<<<<<< HEAD
    assert_eq!(headers["x-aq-request"], "1");
    assert_eq!(request.attempt_id, predecessor().attempt_id);
    let mut state = state.lock().unwrap();
    let id = state.uploads.iter().find_map(|(id, upload)| {
        (upload.begin.operation_id == request.operation_id).then_some(*id)
    });
    if let Some(id) = id {
        let upload = &state.uploads[&id];
        assert_eq!(upload.begin, request);
        return upload.status(id, 0);
    }
    let id = if request
        .artifact
        .id
        .as_str()
        .starts_with("hibernation-agent-checkpoint-")
    {
        TRANSFER
    } else {
        Uuid::new_v4()
    };
    let upload = Upload {
        begin: request,
        bytes: Vec::new(),
        chunks: BTreeMap::new(),
        committed: None,
    };
    let status = upload.status(id, 0);
    assert!(state.uploads.insert(id, upload).is_none());
    state.begins += 1;
    status
}

#[derive(serde::Deserialize)]
struct Chunk {
    offset: u64,
    operation_id: Uuid,
    digest: Digest,
}
=======
    assert_eq!(request.attempt_id, predecessor().attempt_id);
    assert_eq!(request.role, ArtifactRole::Checkpoint);
    let mut state = state.lock().unwrap();
    state.begins += 1;
    if let Some(upload) = &state.upload {
        assert_eq!(upload, &request);
    }
    state.upload = Some(request);
    state.status()
}

>>>>>>> refs/remotes/central/main
async fn chunk(
    State(state): State<Store>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
<<<<<<< HEAD
    Query(chunk): Query<Chunk>,
    data: Bytes,
) -> Json<ArtifactTransferStatus> {
    check_auth(&headers, "node");
    assert_eq!(headers["x-aq-request"], "1");
    assert_eq!(Digest::of(&data), chunk.digest);
    let mut state = state.lock().unwrap();
    let upload = state.uploads.get_mut(&id).unwrap();
    let end = chunk.offset + data.len() as u64;
    if let Some(offset) = upload.chunks.get(&chunk.operation_id) {
        assert_eq!(*offset, end);
        assert_eq!(
            &upload.bytes[chunk.offset as usize..end as usize],
            data.as_ref()
        );
    } else {
        assert_eq!(upload.bytes.len() as u64, chunk.offset);
        upload.bytes.extend_from_slice(&data);
        upload.chunks.insert(chunk.operation_id, end);
    }
    upload.status(id, end)
=======
    data: Bytes,
) -> Json<ArtifactTransferStatus> {
    check_auth(&headers, "node");
    assert_eq!(id, TRANSFER);
    let mut state = state.lock().unwrap();
    assert!(state.bytes.is_empty());
    state.bytes = data.to_vec();
    state.status()
>>>>>>> refs/remotes/central/main
}

async fn commit(
    State(state): State<Store>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
<<<<<<< HEAD
    Json(request): Json<CommitArtifact>,
) -> Result<Json<ArtifactTransferStatus>, StatusCode> {
    check_auth(&headers, "node");
    assert_eq!(headers["x-aq-request"], "1");
    let mut state = state.lock().unwrap();
    if state.refuse_source && state.uploads[&id].begin.role == ArtifactRole::Source {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let upload = state.uploads.get_mut(&id).unwrap();
    if let Some((original, _)) = &upload.committed {
        assert_eq!(*original, request.operation_id);
        return Ok(upload.status(id, upload.begin.bytes));
    }
    assert_eq!(upload.bytes.len() as u64, upload.begin.bytes);
    assert_eq!(Digest::of(&upload.bytes), upload.begin.artifact.digest);
    let receipt = RetentionReceipt {
        receipt_id: if id == TRANSFER {
            RECEIPT
        } else {
            Uuid::new_v4()
        },
        owner: Text::new("test-central-archive").unwrap(),
        binding_digest: canonical_digest(&predecessor()).unwrap(),
        artifact: upload.begin.artifact.clone(),
        role: upload.begin.role.clone(),
        bytes: upload.begin.bytes,
        retained_at_ms: 1,
        retained_until_ms: 2,
    };
    upload.committed = Some((request.operation_id, receipt));
    let status = upload.status(id, upload.begin.bytes);
    state.commits += 1;
    Ok(status)
}

#[derive(serde::Deserialize)]
struct Fetch {
    attempt_id: Uuid,
    offset: usize,
    limit: usize,
}
async fn fetch(
    State(state): State<Store>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
    Query(query): Query<Fetch>,
) -> Result<Response, StatusCode> {
    check_auth(&headers, "node");
    assert_eq!(headers["x-aq-request"], "1");
    assert_eq!(query.attempt_id, predecessor().attempt_id);
    let state = state.lock().unwrap();
    let upload = state
        .uploads
        .values()
        .find(|upload| {
            upload
                .committed
                .as_ref()
                .is_some_and(|(_, receipt)| receipt.receipt_id == id)
        })
        .ok_or(StatusCode::NOT_FOUND)?;
    let end = (query.offset + query.limit).min(upload.bytes.len());
    Ok((
        [
            ("content-type", "application/octet-stream".into()),
            ("cache-control", "no-store".into()),
            ("x-aq-artifact-bytes", upload.bytes.len().to_string()),
            ("x-aq-artifact-offset", query.offset.to_string()),
        ],
        upload.bytes[query.offset..end].to_vec(),
    )
        .into_response())
=======
) -> Json<ArtifactTransferStatus> {
    check_auth(&headers, "node");
    assert_eq!(id, TRANSFER);
    let mut state = state.lock().unwrap();
    state.commits += 1;
    let upload = state.upload.as_ref().unwrap();
    assert_eq!(Digest::of(&state.bytes), upload.artifact.digest);
    state.receipt = Some(RetentionReceipt {
        receipt_id: RECEIPT,
        owner: Text::new("test-central-archive").unwrap(),
        binding_digest: canonical_digest(&predecessor()).unwrap(),
        artifact: upload.artifact.clone(),
        role: upload.role.clone(),
        bytes: upload.bytes,
        retained_at_ms: 1,
        retained_until_ms: 2,
    });
    state.status()
>>>>>>> refs/remotes/central/main
}

async fn effects(
    State(state): State<Store>,
    headers: HeaderMap,
    Json(mut request): Json<Value>,
) -> Json<Value> {
    check_auth(&headers, "node");
    let mut state = state.lock().unwrap();
    state.effects_calls += 1;
<<<<<<< HEAD
    let summary: SummaryClaim = serde_json::from_slice(&state.uploads[&TRANSFER].bytes).unwrap();
=======
    let summary: SummaryClaim = serde_json::from_slice(&state.bytes).unwrap();
>>>>>>> refs/remotes/central/main
    let checkpoint = Checkpoint {
        claim: CheckpointClaim::Supplied {
            summary_digest: canonical_digest(&summary).unwrap(),
            summary,
        },
        binding: predecessor(),
        continuation: intent().continuation,
    };
    assert_eq!(request["fence"]["binding"], json!(checkpoint.binding));
    assert_eq!(
        request["fence"]["continuation"],
        json!(checkpoint.continuation)
    );
    assert_eq!(
        request["fence"]["checkpoint_digest"],
        json!(canonical_digest(&checkpoint).unwrap())
    );
    assert_eq!(request["operation_ids"], json!([EFFECT]));
    request.sort_all_objects();
    let observation = if state.reconciled {
        EffectsObservation::Reconciled {
            receipt: ArtifactRef {
                digest: Digest::of(&serde_json::to_vec(&request).unwrap()),
                ..artifact("test-effects-ledger")
            },
        }
    } else {
        EffectsObservation::Pending {
            operation_ids: vec![EFFECT],
        }
    };
    Json(json!({"fence": request["fence"], "observation": observation}))
}

<<<<<<< HEAD
=======
struct Retention(Store, FakeRetention);
impl CentralRetention for Retention {
    fn upload_chunk(&mut self, id: Uuid, offset: u64, bytes: &[u8]) -> Result<u64> {
        self.1.upload_chunk(id, offset, bytes)
    }

    fn commit(
        &mut self,
        id: Uuid,
        artifact: &ArtifactRef,
        role: ArtifactRole,
        binding: &Binding,
    ) -> Result<RetentionReceipt> {
        self.1.commit(id, artifact, role, binding)
    }

    fn fetch(&self, receipt: &RetentionReceipt) -> Result<Vec<u8>> {
        let state = self.0.lock().unwrap();
        if state.receipt.as_ref() == Some(receipt) {
            return Ok(state.bytes.clone());
        }
        self.1.fetch(receipt)
    }
}

>>>>>>> refs/remotes/central/main
fn await_observation<T>(mut read: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "fixture observation absent"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Guardian {
    child: Child,
    dir: PathBuf,
    identity: GuardianIdentity,
}

impl Guardian {
    fn launch(dir: PathBuf, socket: &Path, owner: &be::Ownership) -> Self {
        fs::create_dir(&dir).unwrap();
        let executable = dir.join("waiting-harness");
        fs::write(&executable, include_str!("waiting_harness.py")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            dir.join("harness.json"),
            json!({"socket": socket, "operation": EFFECT, "worker": env!("CARGO_BIN_EXE_aq-worker")}).to_string(),
        )
        .unwrap();
        let now = aq_session_host::ownership::raw_boot_ms();
        let launch = LaunchBinding {
            launch_id: Uuid::new_v4(),
            identity: aq_worker_protocol::NodeIdentity {
                node_id: owner.node_id,
                boot_id: owner.boot_id,
            },
            attempt: aq_worker_protocol::AttemptRef {
                attempt_id: owner.attempt_id,
                session_id: predecessor().session_id(),
                generation: predecessor().attempt_generation,
            },
            spec_digest: "0".repeat(64),
            executable,
            workspace: None,
            initial_grant_sequence: 1,
            initial_deadline_ms: now + 60_000,
            logical_origin_ms: now,
            system_origin_ms: now,
            clock_offset_file: None,
            clock_offset_origin: 0,
        };
        fs::write(
            dir.join("guardian-launch.json"),
            serde_json::to_vec(&launch).unwrap(),
        )
        .unwrap();
        fs::write(dir.join("control.token"), Uuid::new_v4().to_string()).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_aq-fixture-agent"))
            .args(["--guardian", "--launch-dir"])
            .arg(&dir)
            .spawn()
            .unwrap();
        let identity = await_observation(|| guardian::read_identity(&dir).ok());
        let guard = Self {
            child,
            dir,
            identity,
        };
        let running = guardian::control(
            &guard.dir,
            &guard.identity,
            Operation::Start {
                grant_sequence: 1,
                deadline_ms: launch.initial_deadline_ms,
            },
            || Ok(()),
        )
        .unwrap();
        assert_eq!(running.phase, guardian::GuardianPhase::Running);
        assert_eq!(
            await_observation(|| {
                if let Ok(error) = fs::read_to_string(guard.dir.join("harness-error")) {
                    panic!("{error}");
                }
                fs::read_to_string(guard.dir.join("waiting")).ok()
            }),
            QUESTION.to_string()
        );
        guard
    }
}

impl Drop for Guardian {
    fn drop(&mut self) {
        let _ = LocalGuardian::new(&self.dir).stop_writers();
        let _ = self.child.wait();
    }
}

enum Writers {
    Local(LocalGuardian),
    Uncertain,
}
impl WriterGuardian for Writers {
    fn stop_writers(&mut self) -> Result<WriterStop> {
        match self {
            Self::Local(guardian) => guardian.stop_writers(),
            Self::Uncertain => Ok(WriterStop::Unknown {
                reason: "test writer ownership lost".into(),
            }),
        }
    }
}

struct Scenario {
    server: tokio::task::JoinHandle<()>,
    rt: tokio::runtime::Runtime,
    routes: routes::Shared,
    central: Store,
    worker: WorkerConfig,
    node: Node,
    owner: be::Ownership,
    sandbox: be::SandboxIdentity,
}

impl Scenario {
    fn new(deadline_ms: u64) -> (Self, be::FakeBackend) {
        let node = node();
        dirty_workspace(&node.layout);
        let central = Store::default();
        let routes = routes::Shared::default();
        let mut intent = intent();
        intent.issued_at_ms = deadline_ms - 10_000;
        intent.deadline_ms = deadline_ms;
        let binding = predecessor();
        routes.lock().unwrap().insert(
            "node".into(),
            routes::Attempt {
                binding: binding.clone(),
                peer: ConformancePeer::new(binding.clone(), caps()).unwrap(),
                directives: Directives {
                    suspend: Some(Packet::seal(Uuid::new_v4(), Message::Suspend(intent)).unwrap()),
                    continuation: None,
                    disk_release: None,
                },
                posts: 0,
            },
        );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        let app = coordinator(central.clone()).merge(routes::router(routes.clone()));
        let server = rt.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let SessionIdentity::Remote {
            node_id, boot_id, ..
        } = binding.session
        else {
            unreachable!()
        };
        let owner = be::Ownership {
            node_id,
            boot_id,
            attempt_id: binding.attempt_id,
        };
        let worker = WorkerConfig {
            server_url,
            node_id,
            credential: "node".into(),
            cf_client_id: None,
            cf_client_secret: None,
        };
        let mut backend = be::FakeBackend::default();
        let request = be::CreateRequest::new(
            owner.clone(),
            be::TemplateDigest::parse(format!("sha256:{}", "a".repeat(64))).unwrap(),
            100,
            vec![be::Capability::PersistentDiskDuringAttempt],
        );
        let sandbox = rt.block_on(backend.create(&request)).unwrap();
        rt.block_on(backend.deliver_private_material(&sandbox, be::PrivateMaterial::new(vec![1])))
            .unwrap();
        rt.block_on(backend.start_runner(&sandbox)).unwrap();
        (
            Self {
                rt,
                server,
                routes,
                central,
                worker,
                node,
                owner,
                sandbox,
            },
            backend,
        )
    }

    fn endpoint(&self) -> Arc<HarnessCheckpoint> {
        Arc::new(HarnessCheckpoint::open(&self.node.journal, predecessor(), vec![]).unwrap())
    }

    fn channel(&self, endpoint: Arc<HarnessCheckpoint>) -> AgentChannel {
        let directory = self.node._tmp.path().join("channel");
        let channel = self
            .rt
            .block_on(AgentChannel::open(
                ChannelConfig {
                    attempt_id: predecessor().attempt_id,
                    directory,
                    origin: self.worker.server_url.clone(),
                    access: None,
                    not_after_ms: aq_handoff_note::now_ms() + 60_000,
                },
                Arc::new(Issuer),
            ))
            .unwrap();
        channel.set_suspension(endpoint).unwrap();
        channel
    }

    fn ports(
        &self,
        backend: be::FakeBackend,
        writers: Writers,
<<<<<<< HEAD
    ) -> NodePorts<be::FakeBackend, Writers, HarnessLifecycle<ArtifactClient>> {
=======
    ) -> NodePorts<be::FakeBackend, Writers, HarnessLifecycle> {
>>>>>>> refs/remotes/central/main
        NodePorts::new(
            backend,
            self.sandbox.clone(),
            writers,
            HarnessLifecycle::new(
                self.endpoint(),
                ArtifactClient::from_config(&self.worker).unwrap(),
            )
            .unwrap(),
        )
        .unwrap()
    }

<<<<<<< HEAD
    fn suspension(&self) -> (Suspender, HttpLifecycleApi, Packet, HttpRetention) {
=======
    fn suspension(&self) -> (Suspender, HttpLifecycleApi, Packet, Retention) {
>>>>>>> refs/remotes/central/main
        let api = HttpLifecycleApi::new(&self.worker.server_url, &self.worker.credential).unwrap();
        let packet = api
            .directives(self.owner.attempt_id)
            .unwrap()
            .suspend
            .unwrap();
<<<<<<< HEAD
        let suspender = Suspender::new(&self.node.journal, predecessor(), self.node.layout.clone())
            .with_chunk_bytes(aq_worker::artifact_client::CHUNK_BYTES);
        let retention = HttpRetention::new(
            HttpLifecycleApi::new(&self.worker.server_url, &self.worker.credential).unwrap(),
            ArtifactClient::from_config(&self.worker).unwrap(),
            predecessor(),
        );
        (suspender, api, packet, retention)
=======
        let suspender = Suspender::new(&self.node.journal, predecessor(), self.node.layout.clone());
        (
            suspender,
            api,
            packet,
            Retention(self.central.clone(), FakeRetention::default()),
        )
>>>>>>> refs/remotes/central/main
    }

    fn sandbox_state(&self, backend: &mut be::FakeBackend) -> be::SandboxState {
        self.rt
            .block_on(backend.inspect(&self.sandbox))
            .unwrap()
            .state
    }
}

impl Drop for Scenario {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[test]
fn live_harness_checkpoint_fences_restarts_and_reconciles_before_release() {
    let (s, backend) = Scenario::new(aq_handoff_note::now_ms() + 10_000);
    let channel = s.channel(s.endpoint());
    let guardian = Guardian::launch(
        s.node._tmp.path().join("guardian"),
        &channel.socket_path(),
        &s.owner,
    );
    let (suspender, mut api, packet, mut retention) = s.suspension();
    let mut ports = s.ports(backend, Writers::Local(LocalGuardian::new(&guardian.dir)));
    let err = suspender
        .with_boundaries(Boundaries::crash_after("checkpoint_journaled"))
        .suspend(&packet, &mut ports, &mut api, &mut retention)
        .unwrap_err();
    assert!(err.downcast_ref::<Crashed>().is_some(), "{err:#}");
    let challenge: Value = await_observation(|| {
        if let Ok(error) = fs::read_to_string(guardian.dir.join("harness-error")) {
            panic!("{error}");
        }
        serde_json::from_slice(&fs::read(guardian.dir.join("fenced")).ok()?).ok()
    });
    let original_question = s.central.lock().unwrap().question.clone().unwrap();
    assert_eq!(
        s.sandbox_state(ports.backend_mut()),
        be::SandboxState::Running
    );
    let backend = std::mem::take(ports.backend_mut());
    drop(ports);
    s.rt.block_on(channel.stop()).unwrap();
    let channel = s.channel(s.endpoint());
    let mut ports = s.ports(backend, Writers::Local(LocalGuardian::new(&guardian.dir)));
    let reply = s.rt.block_on(async {
        reqwest::Client::builder()
            .unix_socket(channel.socket_path())
            .build()
            .unwrap()
            .post("http://aq/v1/agent/questions")
            .json(&json!({"question":"late"}))
            .send()
            .await
            .unwrap()
    });
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    let gate = InputGate::new(&s.node.journal).unwrap();
    assert_eq!(
        json!(gate.fence().unwrap().unwrap().last_accepted_operation_id),
        challenge["last_accepted_operation_id"]
    );
    assert!(gate.admit(Uuid::new_v4()).is_err());
    let mut recovered = HarnessLifecycle::new(
        s.endpoint(),
        ArtifactClient::from_config(&s.worker).unwrap(),
    )
    .unwrap();
    let Message::Suspend(intent) = &packet.body.message else {
        unreachable!()
    };
    let request = CheckpointRequest::for_intent(intent).unwrap();
    let receipt = recovered.request_checkpoint(&request).unwrap().unwrap();
    assert_eq!(receipt.receipt_id, RECEIPT);
    assert_eq!(receipt.artifact.id, request.artifact_id);
    assert_eq!(
        receipt.binding_digest,
        canonical_digest(&predecessor()).unwrap()
    );
<<<<<<< HEAD
    let (mut suspender, mut api, replay, mut retention) = s.suspension();
    assert_eq!(packet, replay);
    s.central.lock().unwrap().refuse_source = true;
    let err = suspender
        .resume(&mut ports, &mut api, &mut retention)
        .unwrap_err();
    assert!(format!("{err:#}").contains("commit retained source"));
    assert!(format!("{err:#}").contains("503"));
    assert_eq!(s.routes.lock().unwrap()["node"].posts, 1);
    assert_eq!(
        s.central.lock().unwrap().question.as_ref(),
        Some(&original_question)
    );
    assert_eq!(
        fs::read_to_string(s.node.layout.workspace().join("untracked.txt")).unwrap(),
        "new work
"
    );
    s.central.lock().unwrap().refuse_source = false;
    let (_, mut api, _, mut retention) = s.suspension();
    let err = suspender
        .resume(&mut ports, &mut api, &mut retention)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("reconcile the checkpoint's pending operations"),
=======
    let (mut suspender, mut api, replay, _) = s.suspension();
    assert_eq!(packet, replay);
    let err = suspender
        .suspend(&replay, &mut ports, &mut api, &mut retention)
        .unwrap_err();
    assert!(
        err.to_string().contains("authoritative reconciliation"),
>>>>>>> refs/remotes/central/main
        "{err:#}"
    );
    assert_eq!(
        s.sandbox_state(ports.backend_mut()),
        be::SandboxState::Running
    );
    assert!(
        guardian::read_state(&guardian.dir, &guardian.identity)
            .unwrap()
            .kernel_wait_echild
    );
    assert_eq!(s.routes.lock().unwrap()["node"].posts, 1);
    s.central.lock().unwrap().reconciled = true;
<<<<<<< HEAD
    let err = suspender
        .with_boundaries(Boundaries::crash_after("parking_report_journaled"))
        .resume(&mut ports, &mut api, &mut retention)
        .unwrap_err();
    assert!(err.downcast_ref::<Crashed>().is_some(), "{err:#}");
    assert_eq!(s.routes.lock().unwrap()["node"].posts, 1);
    assert_eq!(s.central.lock().unwrap().commits, 4);
    let (mut suspender, mut api, replay, mut retention) = s.suspension();
    let parked = suspender
        .resume(&mut ports, &mut api, &mut retention)
=======
    let parked = suspender
        .suspend(&replay, &mut ports, &mut api, &mut retention)
>>>>>>> refs/remotes/central/main
        .unwrap();
    assert_eq!(
        parked.report.disposition,
        SuspensionDisposition::RetainedSuspended
    );
    assert_eq!(parked.report.binding, predecessor());
    assert!(parked.report.compute_released);
    assert_eq!(
        s.sandbox_state(ports.backend_mut()),
        be::SandboxState::Stopped
    );
    assert_eq!(
        suspender
            .suspend(&replay, &mut ports, &mut api, &mut retention)
            .unwrap(),
        parked
    );
    assert_eq!(s.routes.lock().unwrap()["node"].posts, 2);
    let central = s.central.lock().unwrap();
    assert_eq!(
        (
            central.opens,
            central.reads,
            central.begins,
            central.commits,
            central.effects_calls
        ),
<<<<<<< HEAD
        (1, 1, 4, 4, 2)
    );
    assert_eq!(central.question.as_ref(), Some(&original_question));
    assert_eq!(original_question["approval"], "pending");
    let summary: SummaryClaim = serde_json::from_slice(&central.uploads[&TRANSFER].bytes).unwrap();
=======
        (1, 1, 1, 1, 2)
    );
    assert_eq!(central.question.as_ref(), Some(&original_question));
    assert_eq!(original_question["approval"], "pending");
    let summary: SummaryClaim = serde_json::from_slice(&central.bytes).unwrap();
>>>>>>> refs/remotes/central/main
    assert!(summary.text.as_str().contains(&QUESTION.to_string()));
    eprintln!(
        "attempt={} checkpoint={} receipt={} question={} effect={}",
        request.binding.attempt_id,
        receipt.artifact.id.as_str(),
        receipt.receipt_id,
        QUESTION,
        EFFECT
    );
}

#[test]
fn live_harness_missing_and_foreign_checkpoint_hold_compute() {
    let (s, backend) = Scenario::new(aq_handoff_note::now_ms() - 1);
    let channel = s.channel(s.endpoint());
    let guardian = Guardian::launch(
        s.node._tmp.path().join("guardian"),
        &channel.socket_path(),
        &s.owner,
    );
    let (mut suspender, mut api, packet, mut retention) = s.suspension();
    let mut ports = s.ports(backend, Writers::Uncertain);
    let Message::Suspend(mut foreign) = packet.body.message.clone() else {
        unreachable!()
    };
    foreign.binding = successor();
    let foreign = Packet::seal(Uuid::new_v4(), Message::Suspend(foreign)).unwrap();
    let err = suspender
        .suspend(&foreign, &mut ports, &mut api, &mut retention)
        .unwrap_err();
    assert!(err.to_string().contains("stale suspension directive"));
    assert!(!s.node.journal.join("suspension.json").exists());
    let err = suspender
        .suspend(&packet, &mut ports, &mut api, &mut retention)
        .unwrap_err();
    assert!(
        err.to_string()
<<<<<<< HEAD
            .contains("cannot park without the agent's checkpoint")
=======
            .contains("cannot park without the harness checkpoint")
>>>>>>> refs/remotes/central/main
    );
    assert_eq!(
        s.sandbox_state(ports.backend_mut()),
        be::SandboxState::Running
    );
    assert!(
        InputGate::new(&s.node.journal)
            .unwrap()
            .fence()
            .unwrap()
            .is_none()
    );
    assert_eq!(s.routes.lock().unwrap()["node"].posts, 1);
    let central = s.central.lock().unwrap();
    assert_eq!((central.opens, central.begins), (1, 0));
    assert_eq!(central.question.as_ref().unwrap()["approval"], "pending");
    assert_eq!(
        guardian::read_state(&guardian.dir, &guardian.identity)
            .unwrap()
            .phase,
        guardian::GuardianPhase::Running
    );
}

#[test]
fn live_harness_uncertain_writer_stop_holds_even_with_retained_checkpoint() {
    let (s, backend) = Scenario::new(aq_handoff_note::now_ms() + 10_000);
    let channel = s.channel(s.endpoint());
    let guardian = Guardian::launch(
        s.node._tmp.path().join("guardian"),
        &channel.socket_path(),
        &s.owner,
    );
    let (mut suspender, mut api, packet, mut retention) = s.suspension();
    let mut ports = s.ports(backend, Writers::Uncertain);
    let parked = suspender
        .suspend(&packet, &mut ports, &mut api, &mut retention)
        .unwrap();
    assert!(matches!(
        parked.report.disposition,
        SuspensionDisposition::Held { .. }
    ));
    assert!(matches!(
        parked.report.stop,
        StopObservation::Unknown { .. }
    ));
    assert!(!parked.report.compute_released);
    assert_eq!(
        s.sandbox_state(ports.backend_mut()),
        be::SandboxState::Running
    );
    assert_eq!(
        guardian::read_state(&guardian.dir, &guardian.identity)
            .unwrap()
            .phase,
        guardian::GuardianPhase::Running
    );
    assert_eq!(s.central.lock().unwrap().effects_calls, 0);
    assert_eq!(s.central.lock().unwrap().commits, 1);
}
