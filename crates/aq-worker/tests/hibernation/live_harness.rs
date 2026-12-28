use super::*;
use aq_agent_channel::{AgentChannel, ChannelConfig, CredentialIssuer, IssueFuture, Issued};
use aq_worker::{
<<<<<<< HEAD
    artifact_client::{ArtifactClient, ArtifactTransferStatus, BeginArtifact},
    backend::{self as be, PlacementBackend},
    config::WorkerConfig,
    guardian::{self, GuardianIdentity, LaunchBinding, Operation},
    hibernation::http::{LifecycleClient, SuspensionDispatch},
=======
    artifact_client::{ArtifactClient, ArtifactTransferStatus, BeginArtifact, CommitArtifact},
    backend::{self as be, PlacementBackend},
    config::WorkerConfig,
    guardian::{self, GuardianIdentity, LaunchBinding, Operation},
    hibernation::http::HttpRetention,
>>>>>>> refs/remotes/central/main
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode},
<<<<<<< HEAD
=======
    response::{IntoResponse, Response},
>>>>>>> refs/remotes/central/main
    routing::{get, post, put},
};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::Child,
    sync::{Arc, Mutex},
<<<<<<< HEAD
    time::{Duration, Instant},
=======
    time::Duration,
>>>>>>> refs/remotes/central/main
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
    upload: Option<BeginArtifact>,
    bytes: Vec<u8>,
    receipt: Option<RetentionReceipt>,
=======
    uploads: BTreeMap<Uuid, Upload>,
    refuse_source: bool,
>>>>>>> refs/remotes/central/main
    begins: usize,
    commits: usize,
    reconciled: bool,
    effects_calls: usize,
<<<<<<< HEAD
    artifacts: BTreeMap<Uuid, ArtifactUpload>,
}
type ArtifactUpload = (BeginArtifact, Vec<u8>, Option<RetentionReceipt>);
=======
}
>>>>>>> refs/remotes/central/main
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
        .route("/v1/execution/artifacts/retained/{receipt}", get(fetch))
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
impl Central {
    fn status(&self) -> Json<ArtifactTransferStatus> {
        Json(ArtifactTransferStatus {
            transfer_id: TRANSFER,
            offset: self.bytes.len() as u64,
            bytes: self.upload.as_ref().unwrap().bytes,
            state: if self.receipt.is_some() {
=======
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
>>>>>>> refs/remotes/central/main
                "retained"
            } else {
                "uploading"
            }
            .into(),
<<<<<<< HEAD
            receipt: self.receipt.clone(),
=======
            receipt: self.committed.as_ref().map(|(_, receipt)| receipt.clone()),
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
    assert_eq!(request.attempt_id, predecessor().attempt_id);
    let mut state = state.lock().unwrap();
    if !request
=======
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
>>>>>>> refs/remotes/central/main
        .artifact
        .id
        .as_str()
        .starts_with("hibernation-agent-checkpoint-")
    {
<<<<<<< HEAD
        let id = request.operation_id;
        let record = state
            .artifacts
            .entry(id)
            .or_insert_with(|| (request.clone(), vec![], None));
        assert_eq!(record.0, request);
        return extra_status(id, record);
    }
    assert_eq!(request.role, ArtifactRole::Checkpoint);
    state.begins += 1;
    if let Some(upload) = &state.upload {
        assert_eq!(upload, &request);
    }
    state.upload = Some(request);
    state.status()
}

=======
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
>>>>>>> refs/remotes/central/main
async fn chunk(
    State(state): State<Store>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
<<<<<<< HEAD
    data: Bytes,
) -> Json<ArtifactTransferStatus> {
    check_auth(&headers, "node");
    let mut state = state.lock().unwrap();
    if id != TRANSFER {
        let record = state.artifacts.get_mut(&id).unwrap();
        record.1.extend_from_slice(&data);
        return extra_status(id, record);
    }
    assert!(state.bytes.is_empty());
    state.bytes = data.to_vec();
    state.status()
=======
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
>>>>>>> refs/remotes/central/main
}

async fn commit(
    State(state): State<Store>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
<<<<<<< HEAD
) -> Json<ArtifactTransferStatus> {
    check_auth(&headers, "node");
    let mut state = state.lock().unwrap();
    if id != TRANSFER {
        let record = state.artifacts.get_mut(&id).unwrap();
        assert!(record.2.is_none());
        assert_eq!(Digest::of(&record.1), record.0.artifact.digest);
        record.2 = Some(retention_receipt(&record.0, id));
        return extra_status(id, record);
    }
    state.commits += 1;
    let upload = state.upload.as_ref().unwrap();
    assert_eq!(Digest::of(&state.bytes), upload.artifact.digest);
    state.receipt = Some(retention_receipt(upload, RECEIPT));
    state.status()
}

fn extra_status(
    id: Uuid,
    (request, data, receipt): &ArtifactUpload,
) -> Json<ArtifactTransferStatus> {
    Json(ArtifactTransferStatus {
        transfer_id: id,
        offset: data.len() as u64,
        bytes: request.bytes,
        state: if receipt.is_some() {
            "retained"
        } else {
            "uploading"
        }
        .into(),
        receipt: receipt.clone(),
    })
}

fn retention_receipt(upload: &BeginArtifact, receipt_id: Uuid) -> RetentionReceipt {
    let now = aq_handoff_note::now_ms();
    RetentionReceipt {
        receipt_id,
        owner: Text::new("test-central-archive").unwrap(),
        binding_digest: canonical_digest(&predecessor()).unwrap(),
        artifact: upload.artifact.clone(),
        role: upload.role.clone(),
        bytes: upload.bytes,
        retained_at_ms: now,
        retained_until_ms: now + 60_000,
    }
}

=======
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
>>>>>>> refs/remotes/central/main
async fn fetch(
    State(state): State<Store>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
<<<<<<< HEAD
    Query(query): Query<BTreeMap<String, String>>,
) -> (HeaderMap, Vec<u8>) {
    check_auth(&headers, "node");
    assert_eq!(id, RECEIPT);
    assert_eq!(query["attempt_id"], predecessor().attempt_id.to_string());
    let state = state.lock().unwrap();
    assert_eq!(query["offset"], "0");
    assert_eq!(query["limit"], state.bytes.len().to_string());
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/octet-stream".parse().unwrap());
    headers.insert("cache-control", "no-store".parse().unwrap());
    headers.insert("x-aq-artifact-offset", "0".parse().unwrap());
    headers.insert(
        "x-aq-artifact-bytes",
        state.bytes.len().to_string().parse().unwrap(),
    );
    (headers, state.bytes.clone())
=======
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
    let summary: SummaryClaim = serde_json::from_slice(&state.bytes).unwrap();
=======
    let summary: SummaryClaim = serde_json::from_slice(&state.uploads[&TRANSFER].bytes).unwrap();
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

fn await_observation<T>(mut read: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
=======
/// Waits on the fixture's condition only; a fixture that never gets there
/// hangs the test instead of failing it on a loaded machine.
fn await_observation<T>(mut read: impl FnMut() -> Option<T>) -> T {
>>>>>>> refs/remotes/central/main
    loop {
        if let Some(value) = read() {
            return value;
        }
<<<<<<< HEAD
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "fixture observation absent"
        );
=======
>>>>>>> refs/remotes/central/main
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
<<<<<<< HEAD
                polls: 0,
                parking: Vec::new(),
                stale_parking_receipt: false,
=======
>>>>>>> refs/remotes/central/main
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
    ) -> NodePorts<be::FakeBackend, Writers, HarnessLifecycle> {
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
    fn suspension(&self) -> (Suspender, HttpLifecycleApi, Packet, Retention) {
=======
    fn suspension(&self) -> (Suspender, HttpLifecycleApi, Packet, HttpRetention) {
>>>>>>> refs/remotes/central/main
        let api = HttpLifecycleApi::new(&self.worker.server_url, &self.worker.credential).unwrap();
        let packet = api
            .directives(self.owner.attempt_id)
            .unwrap()
            .suspend
            .unwrap();
<<<<<<< HEAD
        let suspender = Suspender::new(&self.node.journal, predecessor(), self.node.layout.clone());
        (
            suspender,
            api,
            packet,
            Retention(self.central.clone(), FakeRetention::default()),
        )
=======
        let suspender = Suspender::new(&self.node.journal, predecessor(), self.node.layout.clone())
            .with_chunk_bytes(aq_worker::artifact_client::CHUNK_BYTES);
        let retention = HttpRetention::new(
            HttpLifecycleApi::new(&self.worker.server_url, &self.worker.credential).unwrap(),
            ArtifactClient::from_config(&self.worker).unwrap(),
            predecessor(),
        );
        (suspender, api, packet, retention)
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
    let (mut suspender, mut api, replay, _) = s.suspension();
    assert_eq!(packet, replay);
    let err = suspender
        .suspend(&replay, &mut ports, &mut api, &mut retention)
        .unwrap_err();
    assert!(
        err.to_string().contains("authoritative reconciliation"),
=======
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
    let parked = suspender
        .suspend(&replay, &mut ports, &mut api, &mut retention)
=======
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
        (1, 1, 1, 1, 2)
    );
    assert_eq!(central.question.as_ref(), Some(&original_question));
    assert_eq!(original_question["approval"], "pending");
    let summary: SummaryClaim = serde_json::from_slice(&central.bytes).unwrap();
=======
        (1, 1, 4, 4, 2)
    );
    assert_eq!(central.question.as_ref(), Some(&original_question));
    assert_eq!(original_question["approval"], "pending");
    let summary: SummaryClaim = serde_json::from_slice(&central.uploads[&TRANSFER].bytes).unwrap();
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
            .contains("cannot park without the harness checkpoint")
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
<<<<<<< HEAD

impl Scenario {
    fn dispatch(&self) -> SuspensionDispatch {
        production_dispatch(&self.node.journal, &self.worker.server_url)
    }
}

fn production_dispatch(directory: &Path, origin: &str) -> SuspensionDispatch {
    let client = LifecycleClient::new(origin, "node", None).unwrap();
    SuspensionDispatch::new(directory.to_owned(), predecessor(), client)
}

#[test]
fn live_dispatch_replays_only_parking_after_stale_receipt_and_process_restart() {
    use aq_worker::{
        native::launch::claude_docker::{DockerHarness, select_harness},
        sandbox_driver::DriverHarness,
    };

    for (provider, expected) in [
        ("claude", DockerHarness::Claude),
        ("codex", DockerHarness::Codex),
    ] {
        assert_eq!(select_harness(provider, true).unwrap(), expected);
        let harness = if expected == DockerHarness::Claude {
            DriverHarness::Claude
        } else {
            DriverHarness::Codex
        };
        let (s, backend) = Scenario::new(aq_handoff_note::now_ms() + 10_000);
        let channel = s.channel(s.endpoint());
        let guardian = Guardian::launch(
            s.node._tmp.path().join(provider),
            &channel.socket_path(),
            &s.owner,
        );
        let mut ports = s.ports(backend, Writers::Local(LocalGuardian::new(&guardian.dir)));
        let other = s.rt.block_on(async {
            let owner = be::Ownership {
                attempt_id: Uuid::new_v4(),
                ..s.owner.clone()
            };
            let request = be::CreateRequest::new(
                owner,
                be::TemplateDigest::parse(format!("sha256:{}", "a".repeat(64))).unwrap(),
                100,
                vec![],
            );
            let backend = ports.backend_mut();
            let other = backend.create(&request).await.unwrap();
            backend
                .deliver_private_material(&other, be::PrivateMaterial::new(vec![1]))
                .await
                .unwrap();
            backend.start_runner(&other).await.unwrap();
            other
        });
        let before = s.central.lock().unwrap().question.clone().unwrap();
        s.central.lock().unwrap().reconciled = true;
        s.routes
            .lock()
            .unwrap()
            .get_mut("node")
            .unwrap()
            .stale_parking_receipt = true;
        let dispatch = s.dispatch();
        let packet = s.rt.block_on(dispatch.observe()).unwrap();
        let artifacts = ArtifactClient::from_config(&s.worker).unwrap();
        let error = dispatch
            .suspend(&packet, s.node.layout.clone(), artifacts, &mut ports)
            .unwrap_err();
        assert!(format!("{error:#}").contains("conflict"), "{error:#}");

        let challenge: Value =
            serde_json::from_slice(&fs::read(guardian.dir.join("fenced")).unwrap()).unwrap();
        let fence = InputGate::new(&s.node.journal)
            .unwrap()
            .fence()
            .unwrap()
            .unwrap();
        assert_eq!(
            json!(fence.last_accepted_operation_id),
            challenge["last_accepted_operation_id"]
        );
        assert_eq!(
            s.sandbox_state(ports.backend_mut()),
            be::SandboxState::Stopped
        );
        let stopped = guardian::read_state(&guardian.dir, &guardian.identity).unwrap();
        assert!(stopped.kernel_wait_echild);
        assert_eq!(stopped.phase, guardian::GuardianPhase::Stopped);
        let central = s.central.lock().unwrap();
        assert_eq!(central.artifacts.len(), 3);
        assert!(
            central
                .artifacts
                .values()
                .all(|(_, _, receipt)| receipt.is_some())
        );
        assert_eq!(central.question.as_ref(), Some(&before));
        assert_eq!(before["approval"], "pending");
        drop(central);

        {
            let mut shared = s.routes.lock().unwrap();
            let attempt = shared.get_mut("node").unwrap();
            assert_eq!(attempt.parking.len(), 1);
            assert_eq!(attempt.posts, 2);
            // AQ may stop sending the directive once it has accepted the report.
            attempt.directives.suspend = None;
            attempt.stale_parking_receipt = false;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "live_harness::production_dispatch_restart_child",
                "--ignored",
                "--nocapture",
            ])
            .env("AQ_PARKING_TEST_STATE", &s.node.journal)
            .env("AQ_PARKING_TEST_ORIGIN", &s.worker.server_url)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        let shared = s.routes.lock().unwrap();
        let attempt = &shared["node"];
        assert_eq!(attempt.parking.len(), 2);
        assert_eq!(attempt.parking[0], attempt.parking[1]);
        assert_eq!(attempt.posts, 3);
        let Message::Parking(report) = &attempt.parking[1].body.message else {
            unreachable!()
        };
        let StopObservation::ReportedStopped {
            guardian_instance_id,
            writer_set_digest,
            ..
        } = &report.stop
        else {
            unreachable!()
        };
        assert_eq!(*guardian_instance_id, guardian.identity.launch_id);
        assert_eq!(
            *writer_set_digest,
            Digest::of(&serde_json::to_vec(&guardian.identity).unwrap())
        );
        assert_eq!(report.disposition, SuspensionDisposition::RetainedSuspended);
        assert_eq!(
            s.rt.block_on(ports.backend_mut().inspect(&other))
                .unwrap()
                .state,
            be::SandboxState::Running
        );
        eprintln!(
            "provider={harness:?} attempt={} continuation={} wait={} directive={} parking={} guardian={} writers={} checkpoint_receipt={}",
            predecessor().attempt_id,
            report.continuation.continuation_id,
            report.continuation.wait.wait_id,
            packet.body.message_id,
            attempt.parking[1].body.message_id,
            guardian_instance_id,
            writer_set_digest.as_str(),
            RECEIPT
        );
    }
}

#[test]
#[ignore = "subprocess entry point for live_dispatch_replays_only_parking_after_stale_receipt_and_process_restart"]
fn production_dispatch_restart_child() {
    let directory = PathBuf::from(std::env::var_os("AQ_PARKING_TEST_STATE").unwrap());
    let origin = std::env::var("AQ_PARKING_TEST_ORIGIN").unwrap();
    let dispatch = production_dispatch(&directory, &origin);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let original = rt.block_on(dispatch.observe()).unwrap();
    let worker = WorkerConfig {
        server_url: origin,
        node_id: Uuid::from_u128(1),
        credential: "node".into(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    let routes = ArtifactClient::from_config(&worker).unwrap();
    let endpoint = Arc::new(HarnessCheckpoint::open(&directory, predecessor(), vec![]).unwrap());
    // Nothing in this process can reproduce a writer stop or capture the original source.
    let owner = be::Ownership {
        node_id: worker.node_id,
        boot_id: Uuid::from_u128(2),
        attempt_id: predecessor().attempt_id,
    };
    let sandbox = be::SandboxIdentity {
        kind: be::BackendKind::DockerLocal,
        backend_id: "absent".into(),
        owner,
    };
    let mut ports = NodePorts::new(
        be::FakeBackend::default(),
        sandbox,
        Writers::Uncertain,
        HarnessLifecycle::new(endpoint, routes.clone()).unwrap(),
    )
    .unwrap();
    let layout = CredentialLayout::new(directory.join("absent"), directory.join("absent"));
    let parked = dispatch
        .suspend(&original, layout.clone(), routes.clone(), &mut ports)
        .unwrap();
    assert_eq!(
        parked.report.disposition,
        SuspensionDisposition::RetainedSuspended
    );
    assert_eq!(
        parked.receipt.disposition,
        ReceiptDisposition::ParkingRecorded
    );
    let duplicate = rt.block_on(dispatch.observe()).unwrap();
    assert_eq!(duplicate, original);
    assert_eq!(
        parked,
        dispatch
            .suspend(&duplicate, layout, routes, &mut ports)
            .unwrap()
    );
}

#[test]
fn live_dispatch_holds_for_missing_checkpoint_and_ignores_no_directive_or_stale_binding() {
    let (s, backend) = Scenario::new(aq_handoff_note::now_ms() - 1);
    let channel = s.channel(s.endpoint());
    let guardian = Guardian::launch(
        s.node._tmp.path().join("guardian"),
        &channel.socket_path(),
        &s.owner,
    );
    let valid = s
        .routes
        .lock()
        .unwrap()
        .get_mut("node")
        .unwrap()
        .directives
        .suspend
        .take()
        .unwrap();
    let Message::Suspend(mut intent) = valid.body.message.clone() else {
        unreachable!()
    };
    intent.binding = successor();
    let stale = Packet::seal(Uuid::new_v4(), Message::Suspend(intent)).unwrap();
    for (index, directive) in [None, Some(stale)].into_iter().enumerate() {
        s.routes
            .lock()
            .unwrap()
            .get_mut("node")
            .unwrap()
            .directives
            .suspend = directive;
        let dispatch = s.dispatch();
        let poller = s.rt.spawn(async move { dispatch.observe().await });
        await_observation(|| (s.routes.lock().unwrap()["node"].polls > index).then_some(()));
        // The poller has no admitted directive and never fences the running harness.
        assert!(s.dispatch().recorded().unwrap().is_none());
        assert!(!poller.is_finished());
        poller.abort();
    }
    let gate = InputGate::new(&s.node.journal).unwrap();
    gate.admit(Uuid::new_v4()).unwrap();
    assert!(gate.fence().unwrap().is_none());
    s.routes
        .lock()
        .unwrap()
        .get_mut("node")
        .unwrap()
        .directives
        .suspend = Some(valid.clone());
    let dispatch = s.dispatch();
    let packet = s.rt.block_on(dispatch.observe()).unwrap();
    assert_eq!(packet, valid);
    let mut ports = s.ports(backend, Writers::Local(LocalGuardian::new(&guardian.dir)));
    let error = dispatch
        .suspend(
            &packet,
            s.node.layout.clone(),
            ArtifactClient::from_config(&s.worker).unwrap(),
            &mut ports,
        )
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("agent did not checkpoint before the directive deadline")
    );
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
    assert!(s.routes.lock().unwrap()["node"].parking.is_empty());
    assert!(gate.fence().unwrap().is_none());
}
=======
>>>>>>> refs/remotes/central/main
