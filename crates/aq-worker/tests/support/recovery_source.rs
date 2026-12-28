//! `SourceRetentionUnknown` recovery end to end through `reconcile_native`: a synthetic stopped
//! attempt in a real slot journal, a loopback aq-git socket and a loopback AQ server with the
//! source transfer and result routes. No live launch made the attempt, so the journal's
//! whole-state checks are skipped (`Journal::insert_synthetic`); every result check still runs.
use super::*;
use crate::native::result::{
    StoppedWorkspaceState,
    history::{ClaimRecord, StopAnchor},
    observe_stopped_workspace,
};
use crate::source::{Checkpoint, GitAction, PendingGitOperation};
use aq_worker_protocol::{
    CentralRetentionReceipt, ObjectAlgorithm, ObjectId, TransferManifest, TransferStatus,
    TransferStatusRequest,
};
use axum::{body::Bytes, extract::Query, http::HeaderMap, routing::put};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    io::{BufRead, BufReader, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path as FsPath, PathBuf},
};

fn oid(c: &str) -> ObjectId {
    ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex: c.repeat(40),
    }
}
/// The workspace head the live owner froze before its checkpoint ("b") and the checkpoint ("c").
const FROZEN_HEAD: &str = "b";
const CHECKPOINT: &str = "c";
const ARTIFACT: u128 = 81;

/// A loopback aq-git: the frozen checkpoint and export each answer as aq-git would, the
/// export writing its artifact under the managed root. Records every request.
struct Git {
    requests: Arc<Mutex<Vec<Value>>>,
    head: Arc<Mutex<String>>,
    checkpoint_applied: Arc<Mutex<Vec<Value>>>,
    lose_checkpoint: Arc<Mutex<bool>>,
}
impl Git {
    fn serve(socket: &FsPath, root: PathBuf, allocation: Value) -> Self {
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let head = Arc::new(Mutex::new(CHECKPOINT.repeat(40)));
        let checkpoint_applied = Arc::new(Mutex::new(Vec::new()));
        let lose_checkpoint = Arc::new(Mutex::new(false));
        let (recorded, current) = (requests.clone(), head.clone());
        let (applied, lose) = (checkpoint_applied.clone(), lose_checkpoint.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut line = String::new();
                BufReader::new(conn.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                recorded.lock().unwrap().push(req.clone());
                let head = current.lock().unwrap().clone();
                let mut reply = serde_json::json!({"protocol_version":1,"request_id":req["request_id"],"ok":true});
                if req["operation"] == "workspace.checkpoint" {
                    let mut applied = applied.lock().unwrap();
                    if !applied.contains(&req["operation_id"]) {
                        if req["params"]["expected_head"]["hex"] != head {
                            reply["ok"] = false.into();
                            reply["error"] = serde_json::json!({"code":"workspace_changed","message":"workspace generation or HEAD changed"});
                        } else {
                            applied.push(req["operation_id"].clone());
                            *current.lock().unwrap() = CHECKPOINT.repeat(40);
                            if std::mem::take(&mut *lose.lock().unwrap()) {
                                continue;
                            }
                        }
                    }
                }
                if reply["ok"] == true {
                    reply["result"] = git_reply(&req, &root, &allocation, &head);
                }
                if let Some(id) = req.get("operation_id") {
                    reply["operation_id"] = id.clone();
                }
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                let _ = conn.write_all(&bytes);
            }
        });
        Self {
            requests,
            head,
            checkpoint_applied,
            lose_checkpoint,
        }
    }
    /// The operation IDs of every `operation` request.
    fn operations(&self, operation: &str) -> Vec<Value> {
        let requests = self.requests.lock().unwrap();
        let matching = requests.iter().filter(|r| r["operation"] == operation);
        matching.map(|r| r["operation_id"].clone()).collect()
    }
}
fn git_reply(req: &Value, root: &FsPath, allocation: &Value, head: &str) -> Value {
    match req["operation"].as_str().unwrap() {
        "capabilities" => {
            serde_json::json!({"protocol_version":1,"artifact_format_version":1,"limits":{"artifact":{"max_expanded_bytes":536870912_u64,"max_bundle_bytes":67108864_u64}},"git":{"checkout_profile":"no_attributes_v1"},"operations":["repo.show","artifact.import","workspace.create","workspace.checkpoint","workspace.retire","artifact.export","retention.release","repo.cache-evict","workspace.inspect","retention.inspect"]})
        }
        "repo.show" => {
            serde_json::json!({"repository_id":Uuid::from_u128(20),"binding_generation":1,"identity":"fixture","mode":"worker"})
        }
        "workspace.inspect" => {
            let mut workspace = allocation.clone();
            if head == CHECKPOINT.repeat(40) {
                workspace["generation"] = 2.into();
            }
            serde_json::json!({"workspace":workspace,"head":{"algorithm":"sha1","hex":head},"clean":true,"status":""})
        }
        "workspace.checkpoint" => serde_json::to_value(Checkpoint {
            workspace_id: Uuid::from_u128(31),
            workspace_generation: 2,
            source: oid(CHECKPOINT),
            retention_handle: Uuid::from_u128(80),
        })
        .unwrap(),
        "artifact.export" => export_artifact(root),
        other => panic!("unexpected aq-git operation {other}"),
    }
}
/// The checkpoint's bundle as aq-git exports it: the same artifact on every replay.
fn export_artifact(root: &FsPath) -> Value {
    let artifact = Uuid::from_u128(ARTIFACT);
    let bundle = b"stopped result checkpoint bundle".to_vec();
    let manifest = serde_json::json!({
        "format_version":1,"repository_id":Uuid::from_u128(20),
        "repository_identity":"fixture","binding_generation":1,
        "transfer_id":artifact,"object_format":"sha1",
        "base":oid("a"),"source":oid(CHECKPOINT),
        "prerequisites":[oid("a")],"bundle_size":bundle.len(),
        "bundle_sha256":format!("{:x}",Sha256::digest(&bundle)),
        "producer_installation_id":Uuid::from_u128(82),
        "reference_only":false,"caller_correlation":{}
    });
    let directory = root.join("artifacts").join(artifact.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    for (name, data) in [
        ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
        ("objects.bundle", bundle),
    ] {
        let path = directory.join(name);
        std::fs::write(&path, data).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    serde_json::json!({"artifact_handle":artifact,"manifest":manifest})
}

/// The loopback AQ server's transfer and result records. `lose` answers 502 once after
/// applying the named request ("finalize", "report"); `down` refuses every transfer request.
#[derive(Default)]
struct Central {
    manifest: Option<TransferManifest>,
    status: Option<TransferStatus>,
    uploaded: Vec<u8>,
    receipts_created: u32,
    calls: Vec<(String, Uuid)>,
    reports: Vec<Vec<u8>>,
    reported_source: Option<(String, String)>,
    expected_git_head: Option<(PathBuf, String, String)>,
    terminal_retentions: Vec<Vec<u8>>,
    recorded: BTreeMap<Uuid, aq_admission::result_record::Receipt>,
    lose: Vec<&'static str>,
    /// How many result reports are still refused with `500 handler_error` (not applied).
    refuse_reports: u32,
    down: bool,
    terminal_retention_down: bool,
    stopped_receipt: Option<aq_session_protocol::ArtifactRef>,
}
type Shared = State<Arc<Mutex<Central>>>;
fn lost(c: &mut Central, route: &'static str) -> bool {
    let at = c.lose.iter().position(|r| *r == route);
    at.map(|i| c.lose.remove(i)).is_some()
}
async fn begin(State(c): Shared, Json(r): Json<Value>) -> Response {
    let mut c = c.lock().unwrap();
    let operation = serde_json::from_value(r["operation_id"].clone()).unwrap();
    c.calls.push(("begin".into(), operation));
    if c.down {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let manifest: TransferManifest = serde_json::from_value(r["manifest"].clone()).unwrap();
    let status = TransferStatus {
        transfer_id: manifest.transfer_id,
        manifest_offset: 0,
        bundle_offset: 0,
        receipt: None,
    };
    c.manifest.get_or_insert(manifest);
    Json(c.status.get_or_insert(status).clone()).into_response()
}
async fn chunk(
    State(c): Shared,
    Path((_, file)): Path<(Uuid, String)>,
    Query(q): Query<HashMap<String, String>>,
    bytes: Bytes,
) -> Response {
    let mut c = c.lock().unwrap();
    c.calls
        .push((file.clone(), q["operation_id"].parse().unwrap()));
    let offset: u64 = q["offset"].parse().unwrap();
    let mut status = c.status.clone().unwrap();
    let at = match file.as_str() {
        "manifest" => &mut status.manifest_offset,
        _ => &mut status.bundle_offset,
    };
    if *at == offset {
        *at += bytes.len() as u64;
        if file == "manifest" {
            c.uploaded.extend_from_slice(&bytes);
        }
    }
    c.status = Some(status.clone());
    Json(status).into_response()
}
async fn finalize(State(c): Shared, Json(r): Json<TransferStatusRequest>) -> Response {
    let mut c = c.lock().unwrap();
    c.calls.push(("finalize".into(), r.operation_id));
    let m = c.manifest.clone().unwrap();
    let mut status = c.status.clone().unwrap();
    assert_eq!(
        (status.manifest_offset, status.bundle_offset),
        (m.manifest_bytes, m.bundle_bytes)
    );
    if status.receipt.is_none() {
        let native: crate::source::GitManifest = serde_json::from_slice(&c.uploaded).unwrap();
        c.receipts_created += 1;
        status.receipt = Some(CentralRetentionReceipt {
            receipt_id: Uuid::from_u128(90),
            transfer_id: m.transfer_id,
            repository_id: m.source.repository_id,
            binding_generation: m.source.binding_generation,
            source: m.checkpoint.clone(),
            retention_handle: m.artifact_id,
            manifest_digest: native.canonical_digest().unwrap(),
        });
        c.status = Some(status.clone());
    }
    if lost(&mut c, "finalize") {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    Json(status).into_response()
}
async fn result(State(c): Shared, headers: HeaderMap, bytes: Bytes) -> Response {
    use aq_node_git::transport::{PUSHED_HEAD_HEADER, PUSHED_REF_HEADER};

    let mut c = c.lock().unwrap();
    let report: aq_admission::transport::ResultReport = serde_json::from_slice(&bytes).unwrap();
    c.calls.push(("report".into(), report.operation_id));
    c.reports.push(bytes.to_vec());
    if c.refuse_reports > 0 {
        c.refuse_reports -= 1;
        let body = r#"{"error":"handler_error","message":"result upload failed"}"#;
        return (StatusCode::INTERNAL_SERVER_ERROR, body).into_response();
    }
    c.reported_source = headers
        .get(PUSHED_REF_HEADER)
        .zip(headers.get(PUSHED_HEAD_HEADER))
        .map(|(task_ref, head)| {
            (
                task_ref.to_str().unwrap().to_owned(),
                head.to_str().unwrap().to_owned(),
            )
        });
    let receipt = aq_admission::result_record::Receipt {
        schema_version: 1,
        operation_id: report.operation_id,
        report_id: report.report_id,
        binding: report.binding.clone(),
        report_digest: aq_admission::result_record::report_digest(&report).unwrap(),
        expected_outcome: crate::native::result::tests::history()
            .scope
            .binding
            .expected_outcome,
        stopped_receipt: c.stopped_receipt.clone().unwrap(),
        recorded_at_ms: 1,
        disposition: aq_admission::result_record::Disposition::Recorded,
    };
    let recorded = c
        .recorded
        .entry(report.report_id)
        .or_insert(receipt)
        .clone();
    if lost(&mut c, "report") {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    Json(recorded).into_response()
}

async fn terminal_retention(State(c): Shared, bytes: Bytes) -> Response {
    use crate::native::result::terminal_retention as tr;
    let mut c = c.lock().unwrap();
    let req: tr::Request = serde_json::from_slice(&bytes).unwrap();
    req.validate().unwrap();
    if let Some((repository, task_ref, head)) = &c.expected_git_head {
        assert_eq!(
            aq_node_git::test_support::git(repository, &["rev-parse", "--verify", task_ref]),
            *head,
            "the exact result head must be published before requesting retention"
        );
    }
    c.calls
        .push(("terminal_retention".into(), req.operation_id));
    c.terminal_retentions.push(bytes.to_vec());
    if c.terminal_retention_down {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if lost(&mut c, "terminal_retention") {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let retention = match &req.retention {
        tr::Retention::SourceExport { artifact_id, .. } => aq_admission::ArtifactRef {
            id: aq_admission::Text::new(format!("aq.source-export/{artifact_id}")).unwrap(),
            version: aq_admission::Text::new("1").unwrap(),
            digest: aq_admission::Digest::of(b"confirmed-source-export"),
        },
        tr::Retention::Retained { receipt } => receipt.clone(),
        tr::Retention::QuarantinedSandbox { .. } => unreachable!(),
    };
    let receipt = tr::Receipt {
        schema_version: 1,
        operation_id: req.operation_id,
        request_digest: aq_admission::Digest::of(&bytes),
        node_id: req.node_id().unwrap(),
        attempt_id: req.binding.attempt_id,
        task_id: Uuid::from_u128(1),
        disposition: tr::Disposition::TerminalRetentionConfirmed,
        owner: req.owner,
        grant_id: req.grant_id,
        stopped_receipt: req.stopped_receipt,
        retention_identity: req.retention,
        retention,
        recorded_at_ms: 1,
    };
    Json(serde_json::json!({"outcome": "confirmed", "receipt": receipt})).into_response()
}

/// One polling slot holding stopped attempts: its native config, worker and peers.
struct Slot {
    _dir: tempfile::TempDir,
    config: NativeConfig,
    worker: WorkerConfig,
    git: Git,
    central: Arc<Mutex<Central>>,
    _server: tokio::task::JoinHandle<()>,
}
impl Slot {
    async fn new() -> Self {
        let (dir, config) = super::super::super::tests::config();
        std::fs::create_dir(&config.git_root).unwrap();
        std::fs::set_permissions(&config.git_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = config.git_root.canonicalize().unwrap();
        let git = Git::serve(&config.git_socket, root, allocation(&config.git_root));
        let central = Arc::new(Mutex::new(Central::default()));
        let app = Router::new()
            .route("/v1/execution/sources/begin", post(begin))
            .route("/v1/execution/sources/finalize", post(finalize))
            .route("/v1/execution/sources/{transfer}/{file}", put(chunk))
            .route("/v1/worker/profiled/results", post(result))
            .route(
                "/v1/worker/profiled/terminal-retention",
                post(terminal_retention),
            )
            .with_state(central.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            worker: worker(&url, Uuid::from_u128(1)),
            _dir: dir,
            config,
            git,
            central,
            _server: server,
        }
    }
    /// Publishes the stopped attempts in a new slot journal.
    fn journal(&self, attempts: Vec<(Uuid, Attempt)>) {
        let root = self.config.state_dir.join("journal");
        let capacity = self.config.capacity.clone();
        let mut journal = Journal::create(&root, self.worker.node_id, capacity).unwrap();
        let stop = attempts[0]
            .1
            .result
            .as_ref()
            .unwrap()
            .stop
            .as_ref()
            .unwrap();
        self.central.lock().unwrap().stopped_receipt = Some(stop.stopped_receipt.clone());
        journal.insert_synthetic(10, attempts).unwrap();
    }
    async fn reconcile(&self, id: Uuid) -> Result<ReconcileDisposition> {
        reconcile_native(&self.worker, &self.config, id).await
    }
    fn history(&self, id: Uuid) -> ResultHistory {
        let root = self.config.state_dir.join("journal");
        let journal = Journal::open(&root, self.worker.node_id, self.config.capacity.clone());
        let journal = journal.unwrap();
        journal.state().result_history(id).unwrap().clone()
    }
    fn calls(&self) -> Vec<(String, Uuid)> {
        self.central.lock().unwrap().calls.clone()
    }
}
/// aq-git's original allocation record of the attempt workspace `one`.
fn allocation(git_root: &FsPath) -> Value {
    let path = git_root.canonicalize().unwrap().join("workspaces/one");
    serde_json::json!({"workspace_id":Uuid::from_u128(31),"generation":1,"path":path,
        "repository_id":Uuid::from_u128(20),"binding_generation":1,"base":"a".repeat(40),"lifecycle":"active"})
}

/// A stopped attempt as the live owner left it when its source capture or transfer failed:
/// its claim, stop and checkpoint intent (with its frozen head) are journaled, the failure
/// is `SourceRetentionUnknown`, no report intent exists. With `checkpointed`, the checkpoint
/// completed and the export intent is frozen; its export never completed.
fn source_unknown(git_root: &FsPath, workspace: &str, checkpointed: bool) -> Attempt {
    let mut a = stopped_attempt(false);
    let f = fixture(false);
    let host = a.native_host.as_mut().unwrap();
    let t = host.terminal.as_mut().unwrap();
    t.started.receipt = Some(serde_json::from_value(f["started_receipt"].clone()).unwrap());
    let stopped = t.stopped.as_mut().unwrap();
    stopped.receipt = Some(serde_json::from_value(f["stopped_receipt"].clone()).unwrap());
    let stopped_receipt = stopped
        .receipt
        .as_ref()
        .unwrap()
        .original
        .artifact()
        .unwrap();
    let proof_digest = host.stopped.as_ref().unwrap().proof_digest.clone();
    let mut h = crate::native::result::tests::history();
    let launch = &f["stopped_request"]["original"]["evidence"]["binding"];
    h.scope.binding.launch = serde_json::from_value(launch.clone()).unwrap();
    let root = git_root.canonicalize().unwrap();
    let path = root.join("workspaces").join(workspace);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("result.txt"), b"stopped work").unwrap();
    let pin = |p: &FsPath| {
        let m = std::fs::metadata(p).unwrap();
        crate::native::result::history::DirectoryPin {
            device: m.dev(),
            inode: m.ino(),
        }
    };
    let s = &mut h.scope;
    (s.git_pin, s.workspace_pin) = (pin(&root), pin(&path));
    (s.managed_root, s.workspace.path) = (root.clone(), path);
    s.root = root.with_file_name(format!("result-{workspace}"));
    let claim = local::Submission::new(
        s.binding.clone(),
        local::SubmissionInput {
            schema_version: 1,
            conclusion: local::Conclusion::new("Change made; checks passed; no limits").unwrap(),
        },
    )
    .unwrap();
    let bytes = local::encode(&claim).unwrap();
    h.claim = Some(ClaimRecord {
        bytes_digest: aq_session_protocol::Digest::of(&bytes),
        bytes,
        submission_digest: claim.digest().unwrap(),
        recorded_revision: 4,
    });
    h.intake_closed = true;
    h.stop = Some(StopAnchor {
        proof_digest,
        native_stopped_revision: 4,
        recorded_revision: 5,
        stopped_receipt,
        outcome: aq_admission::transport::ProcessOutcome::Success,
    });
    h.failure = Some(local::RecoveryCode::SourceRetentionUnknown);
    let s = &h.scope;
    let frozen = |key: &str, id, action: GitAction| {
        let request = action.request_as(&s.source, id, None);
        let operation = PendingGitOperation {
            operation_id: id,
            request,
            result: None,
        };
        (key.to_string(), operation)
    };
    let (key, mut operation) = frozen(
        "checkpoint",
        s.operations.checkpoint,
        GitAction::Checkpoint {
            workspace_id: s.workspace.workspace_id,
            generation: s.workspace.generation,
            head: oid(FROZEN_HEAD),
        },
    );
    let checkpoint = Checkpoint {
        workspace_id: s.workspace.workspace_id,
        workspace_generation: 2,
        source: oid(CHECKPOINT),
        retention_handle: Uuid::from_u128(80),
    };
    let export = frozen(
        "export",
        s.operations.export,
        GitAction::Export {
            source: checkpoint.source.clone(),
            retention_handle: checkpoint.retention_handle,
        },
    );
    (h.source.head, h.source.workspace_bytes) = (Some(oid(FROZEN_HEAD)), Some(12));
    if checkpointed {
        operation.result = Some(serde_json::to_value(&checkpoint).unwrap());
        h.source.checkpoint = Some(checkpoint);
        h.source.operations.extend([export]);
    }
    h.source.operations.insert(key, operation);
    h.validate().unwrap();
    // The original aq-git allocation, which the head check compares the workspace with.
    let spec: Value = serde_json::from_slice(include_bytes!(
        "../../../../vendor/aq-admission-0.1.7/artifacts/execution-spec.fixture.json"
    ))
    .unwrap();
    let create = serde_json::json!({"operation_id":Uuid::from_u128(70),"request":{},"result":allocation(git_root)});
    a.source = Some(serde_json::from_value(serde_json::json!({
        "spec":spec["spec"],"spec_artifact":crate::native::result::tests::history().scope.contract,
        "preparation":{"protocol":"phase","record":a.phase_preparation},
        "created_revision":1,"created_ns":1,"root":root,"reserved_bytes":1,"discovery_id":Uuid::from_u128(71),
        "manifest":null,"manifest_offset":0,"bundle_offset":0,"pending":null,"ranges":0,"verified":null,
        "operations":{"create":create}
    })).unwrap());
    a.result = Some(h);
    a
}

/// Criterion 1: a source transfer that failed after Stopped (`SourceRetentionUnknown`, no
/// report intent) is retained by the next recovery pass, which then sends exactly one report
/// naming that retained source and records it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_source_transfer_is_retained_and_reported_once_by_recovery() {
    let slot = Slot::new().await;
    let id = Uuid::from_u128(0x5e1);
    slot.journal(vec![(
        id,
        source_unknown(&slot.config.git_root, "one", true),
    )]);
    // The AQ server is unreachable for the transfer: the source stays unretained.
    slot.central.lock().unwrap().down = true;
    let failed = slot.reconcile(id).await.unwrap_err();
    assert!(
        failed.downcast_ref::<RecoveryHold>().is_none(),
        "{failed:#}"
    );
    let h = slot.history(id);
    let failure = Some(local::RecoveryCode::SourceRetentionUnknown);
    assert_eq!(h.failure, failure);
    assert!(h.report.is_none() && h.source.receipt.is_none() && h.source.export.is_some());
    assert!(
        !h.source.upload.as_ref().unwrap().begun,
        "the refused begin stays unconfirmed"
    );
    let begin = ("begin".to_string(), h.scope.operations.upload_begin);
    assert_eq!(slot.calls(), std::slice::from_ref(&begin));

    slot.central.lock().unwrap().down = false;
    let recorded = slot.reconcile(id).await.unwrap();
    assert_eq!(recorded, ReconcileDisposition::ResultRecorded);
    let h = slot.history(id);
    let receipt = h.source.receipt.clone().expect("retained source receipt");
    assert_eq!(receipt.transfer_id, h.scope.operations.transfer);
    {
        let central = slot.central.lock().unwrap();
        assert_eq!(central.calls[1], begin, "the original begin is sent again");
        assert_eq!(central.reports.len(), 1, "exactly one B1 result report");
        let sent: aq_admission::transport::ResultReport =
            serde_json::from_slice(&central.reports[0]).unwrap();
        assert_eq!(sent.source_receipt_ids, vec![receipt.receipt_id]);
        assert_eq!(central.reports[0], h.report.as_ref().unwrap().bytes);
        assert!(matches!(
            sent.outcome,
            aq_admission::transport::ProcessOutcome::Success
        ));
        assert_eq!(central.receipts_created, 1);
        assert!(h.receipt.is_some(), "the journal records the result");
    }
    // Recorded: a further pass sends nothing.
    let calls = slot.calls().len();
    let again = slot.reconcile(id).await.unwrap();
    assert_eq!(again, ReconcileDisposition::ResultRecorded);
    assert_eq!(slot.calls().len(), calls);
    assert_eq!(slot.git.operations("artifact.export").len(), 1);
    assert!(slot.git.operations("workspace.checkpoint").is_empty());
}

/// Criterion 2: recovery interrupted after the export and transfer applied (finalize response
/// lost) resumes from the journal: no second checkpoint or export, the original upload
/// operations and one central receipt adopted. A report whose response is lost is resent with
/// the same bytes and identity until it is recorded (P19).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_recovery_resumes_with_the_original_operations_and_report_bytes() {
    let slot = Slot::new().await;
    let id = Uuid::from_u128(0x5e2);
    slot.journal(vec![(
        id,
        source_unknown(&slot.config.git_root, "one", false),
    )]);
    *slot.git.head.lock().unwrap() = FROZEN_HEAD.repeat(40);
    *slot.git.lose_checkpoint.lock().unwrap() = true;
    slot.central.lock().unwrap().lose = vec!["finalize", "report"];
    assert!(
        slot.reconcile(id).await.is_err(),
        "checkpoint response lost"
    );
    assert!(slot.history(id).source.checkpoint.is_none());
    assert_eq!(*slot.git.head.lock().unwrap(), CHECKPOINT.repeat(40));
    assert!(slot.reconcile(id).await.is_err(), "finalize response lost");
    let h = slot.history(id);
    assert!(h.source.receipt.is_none() && h.report.is_none());
    // P19: the report whose response was lost is resent in place with the same bytes.
    let recorded = slot.reconcile(id).await.unwrap();
    let intent = slot
        .history(id)
        .report
        .expect("report intent before the report");
    assert_eq!(recorded, ReconcileDisposition::ResultRecorded);

    let h = slot.history(id);
    let ops = &h.scope.operations;
    assert_eq!(slot.git.operations("artifact.export"), [json(&ops.export)]);
    assert_eq!(
        slot.git.operations("workspace.checkpoint"),
        vec![json(&ops.checkpoint); 2]
    );
    assert_eq!(
        *slot.git.checkpoint_applied.lock().unwrap(),
        [json(&ops.checkpoint)]
    );
    let central = slot.central.lock().unwrap();
    let of = |route: &str| -> Vec<Uuid> {
        let calls = central.calls.iter().filter(|(r, _)| r == route);
        calls.map(|(_, op)| *op).collect()
    };
    assert_eq!(of("begin"), [ops.upload_begin]);
    assert_eq!(of("finalize"), [ops.upload_finalize; 2]);
    assert_eq!((of("manifest").len(), of("bundle").len()), (1, 1));
    assert_eq!(
        central.receipts_created, 1,
        "the central receipt is adopted"
    );
    assert_eq!(central.reports.len(), 2);
    assert!(central.reports.iter().all(|r| *r == intent.bytes));
    assert_eq!(of("report"), [h.scope.binding.operation_id; 2]);
    assert_eq!(central.recorded.len(), 1);
    assert_eq!(h.report.unwrap().bytes, intent.bytes);
    let receipt = h.source.receipt.unwrap().receipt_id;
    let sent: aq_admission::transport::ResultReport =
        serde_json::from_slice(&central.reports[1]).unwrap();
    assert_eq!(sent.source_receipt_ids, vec![receipt]);
}
fn json(id: &Uuid) -> Value {
    serde_json::to_value(id).unwrap()
}

#[test]
fn stopped_workspace_evidence_is_bound_to_the_original_path_and_receipt() {
    let root = tempfile::tempdir().unwrap();
    let mut attempt = source_unknown(root.path(), "checkout", false);
    let result = attempt.result.as_ref().unwrap();
    assert!(result.report.is_none());
    let path = result.scope.workspace.path.clone();
    let receipt_digest = result.stop.as_ref().unwrap().stopped_receipt.digest.clone();
    let observe = |attempt: &Attempt, expected| {
        let evidence = observe_stopped_workspace(attempt).unwrap();
        assert_eq!(evidence.state, expected);
        assert_eq!(evidence.stopped_receipt_digest, receipt_digest);
    };

    observe(&attempt, StoppedWorkspaceState::Present);
    let moved = path.with_extension("moved");
    std::fs::rename(&path, &moved).unwrap();
    observe(&attempt, StoppedWorkspaceState::RecordedPathMissing);
    std::os::unix::fs::symlink(path.with_extension("unavailable"), &path).unwrap();
    observe(&attempt, StoppedWorkspaceState::Unverified);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    observe(&attempt, StoppedWorkspaceState::Unverified);

    let host = attempt.native_host.as_mut().unwrap();
    host.terminal
        .as_mut()
        .unwrap()
        .stopped
        .as_mut()
        .unwrap()
        .receipt = None;
    assert!(observe_stopped_workspace(&attempt).is_none());
    assert!(moved.join("result.txt").is_file());
}

/// Criterion 3: a stopped workspace that is gone, or whose head moved since its checkpoint was
/// frozen, holds its attempt with a distinct reason and reports nothing, while another attempt
/// of the same slot still recovers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_or_moved_workspace_holds_its_attempt_and_the_slot_recovers_the_others() {
    let slot = Slot::new().await;
    let root = &slot.config.git_root;
    let (missing, moved, healthy) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
    let gone = source_unknown(root, "gone", true);
    let attempts = vec![
        (missing, gone),
        (moved, source_unknown(root, "one", false)),
        (healthy, source_unknown(root, "other", true)),
    ];
    slot.journal(attempts);
    let gone = slot.history(missing).scope.workspace.path;
    std::fs::remove_dir_all(&gone).unwrap();
    *slot.git.head.lock().unwrap() = "d".repeat(40);
    let hold = |e: anyhow::Error| e.downcast_ref::<RecoveryHold>().map(|h| h.0);
    let before = slot.history(missing).digest().unwrap();
    let e = slot.reconcile(missing).await.unwrap_err();
    assert_eq!(hold(e), Some("result_source_workspace_missing"));
    std::os::unix::fs::symlink(gone.with_extension("missing"), &gone).unwrap();
    let e = slot.reconcile(missing).await.unwrap_err();
    assert_eq!(hold(e), Some("result_source_workspace_changed"));
    std::fs::remove_file(&gone).unwrap();
    let parent = gone.parent().unwrap();
    let moved_parent = parent.with_extension("moved");
    std::fs::rename(parent, &moved_parent).unwrap();
    let e = slot.reconcile(missing).await.unwrap_err();
    assert_eq!(hold(e), Some("result_source_workspace_changed"));
    std::fs::rename(moved_parent, parent).unwrap();
    let e = slot.reconcile(moved).await.unwrap_err();
    assert_eq!(hold(e), Some("result_source_workspace_changed"));
    assert!(
        slot.calls().is_empty(),
        "nothing reported for a held attempt"
    );
    assert!(slot.git.checkpoint_applied.lock().unwrap().is_empty());
    assert_eq!(slot.history(missing).digest().unwrap(), before);
    assert!(slot.history(moved).report.is_none());

    let e = slot.reconcile(healthy).await.unwrap_err();
    assert_eq!(hold(e), Some("result_source_workspace_changed"));
    assert!(slot.calls().is_empty());
    *slot.git.head.lock().unwrap() = CHECKPOINT.repeat(40);
    let recorded = slot.reconcile(healthy).await.unwrap();
    assert_eq!(recorded, ReconcileDisposition::ResultRecorded);
    assert!(slot.history(healthy).receipt.is_some());
    // The moved workspace back at its frozen head: its frozen checkpoint is re-run.
    *slot.git.head.lock().unwrap() = FROZEN_HEAD.repeat(40);
    let e = slot.reconcile(missing).await.unwrap_err();
    assert_eq!(hold(e), Some("result_source_workspace_missing"));
    slot.central.lock().unwrap().down = true; // stop before the transfer: no second report
    assert!(slot.reconcile(moved).await.is_err());
    let checkpoint = slot.history(moved).scope.operations.checkpoint;
    assert_eq!(
        slot.git.operations("workspace.checkpoint"),
        [json(&checkpoint), json(&checkpoint)]
    );
}

/// 5b7e2c1a: a result report the server refuses with `500 handler_error` is resent with
/// bounded backoff. When the refusals outlast the resends, the exact report stays in the node's
/// journal, the attempt is `report_upload_pending` (not `ReportUnknown`) and stays owed, and
/// the next recovery from a reopened journal (as after a worker restart) sends it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_refused_with_a_handler_error_is_kept_and_resent_after_restart() {
    use aq_node_service::native_transport::{ResendsExhausted, SERVER_FAILURE_TRIES};
    let slot = Slot::new().await;
    let id = Uuid::from_u128(0x5ea);
    slot.journal(vec![(
        id,
        source_unknown(&slot.config.git_root, "one", true),
    )]);
    slot.central.lock().unwrap().refuse_reports = u32::MAX;
    let failed = slot.reconcile(id).await.unwrap_err();
    let exhausted = failed.downcast_ref::<ResendsExhausted>();
    assert_eq!(
        exhausted.map(|e| e.tries),
        Some(SERVER_FAILURE_TRIES),
        "{failed:#}"
    );
    assert_eq!(
        crate::native::result::report_failure_code(&failed),
        local::RecoveryCode::ReportUploadPending
    );
    let h = slot.history(id);
    assert_eq!(h.failure, Some(local::RecoveryCode::ReportUploadPending));
    assert!(h.receipt.is_none());
    let kept = h
        .report
        .as_ref()
        .expect("the report stays on the node")
        .bytes
        .clone();
    {
        let central = slot.central.lock().unwrap();
        assert_eq!(central.reports.len(), SERVER_FAILURE_TRIES as usize);
        assert!(
            central.reports.iter().all(|r| *r == kept),
            "the same report is resent"
        );
    }
    let owed = unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap();
    assert_eq!(owed, Some(id), "a restarted worker still owes the report");

    // A live attempt's saved report has no salvage custody. History-only recovery must
    // still persist the pending diagnostic when another bounded resend is refused.
    {
        let mut journal = Journal::open(
            &slot.config.state_dir.join("journal"),
            slot.worker.node_id,
            slot.config.capacity.clone(),
        )
        .unwrap();
        journal
            .update_result(id, &h.digest().unwrap(), |h, _| {
                h.salvaged = None;
                h.failure = Some(local::RecoveryCode::ReportUnknown);
                Ok(())
            })
            .unwrap();
    }
    let failed = slot.reconcile(id).await.unwrap_err();
    assert!(failed.is::<ResendsExhausted>(), "{failed:#}");
    let h = slot.history(id);
    assert!(h.salvaged.is_none());
    assert_eq!(h.failure, Some(local::RecoveryCode::ReportUploadPending));
    let ack = serde_json::to_value(h.acknowledgment().unwrap().unwrap()).unwrap();
    assert_eq!(ack["phase"]["code"], "report_upload_pending");
    assert_eq!(h.report.as_ref().unwrap().bytes, kept);

    // After a restart: one more refusal is resent in place and the kept report is recorded.
    slot.central.lock().unwrap().refuse_reports = 1;
    let recorded = slot.reconcile(id).await.unwrap();
    assert_eq!(recorded, ReconcileDisposition::ResultRecorded);
    let h = slot.history(id);
    assert!(h.receipt.is_some());
    assert_eq!(h.report.as_ref().unwrap().bytes, kept);
    let central = slot.central.lock().unwrap();
    assert_eq!(central.reports.len(), 2 * SERVER_FAILURE_TRIES as usize + 2);
    assert!(central.reports.iter().all(|r| *r == kept));
}

/// Criterion 5: a result with a report intent (or `ReportUnknown`) is replayed as before; one
/// without a failed source, or with a preserved claim, is not re-captured.
#[test]
fn only_a_failed_source_without_report_intent_is_recaptured() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let a = source_unknown(dir.path(), "one", true);
    assert!(source_retention_unknown(&a));
    for code in [None, Some(local::RecoveryCode::ReportUnknown)] {
        let mut other = a.clone();
        other.result.as_mut().unwrap().failure = code;
        assert!(!source_retention_unknown(&other));
    }
    let mut reported = a.clone();
    let fixture: Value = serde_json::from_slice(include_bytes!(
        "../../../../vendor/aq-admission-0.1.10/artifacts/result-record.fixture.json"
    ))
    .unwrap();
    reported.result.as_mut().unwrap().report = Some(crate::native::result::history::ReportIntent {
        request: serde_json::from_value(fixture["report"].clone()).unwrap(),
        bytes: vec![],
        digest: aq_session_protocol::Digest::of(b"report"),
        recorded_revision: 6,
    });
    assert!(!source_retention_unknown(&reported));
}

/// db5317c4: provider telemetry is absent, but the stopped journal and retained
/// checkpoint still suffice for salvage. No clock or Docker daemon is involved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_without_telemetry_salvages_the_retained_checkpoint_after_an_outage() {
    let slot = Slot::new().await;
    let id = Uuid::from_u128(0x5e9);
    let mut attempt = source_unknown(&slot.config.git_root, "one", true);
    let host = attempt.native_host.as_mut().unwrap();
    host.intent.host_root = slot._dir.path().join("missing-provider-telemetry");
    assert!(!host.intent.host_root.exists());
    let history = attempt.result.as_mut().unwrap();
    let claim = local::Submission::new(
        history.scope.binding.clone(),
        local::SubmissionInput {
            schema_version: 1,
            conclusion: local::Conclusion::new(
                "Outcome: failed. Interrupted attempt; retain its checkpoint for the replacement.",
            )
            .unwrap(),
        },
    )
    .unwrap();
    let bytes = local::encode(&claim).unwrap();
    let retained = history.claim.as_mut().unwrap();
    retained.bytes_digest = aq_session_protocol::Digest::of(&bytes);
    retained.bytes = bytes;
    retained.submission_digest = claim.digest().unwrap();
    history.stop.as_mut().unwrap().outcome = aq_admission::transport::ProcessOutcome::Failed;
    let checkpoint = history.source.checkpoint.clone().unwrap();
    slot.journal(vec![(id, attempt)]);
    slot.central.lock().unwrap().down = true;
    for _ in 0..8 {
        assert!(
            salvage_interrupted(&slot.worker, &slot.config, id)
                .await
                .is_err()
        );
        assert_eq!(
            serde_json::to_value(slot.history(id).source.checkpoint).unwrap(),
            serde_json::to_value(Some(&checkpoint)).unwrap()
        );
    }
    slot.central.lock().unwrap().down = false;
    assert_eq!(
        salvage_interrupted(&slot.worker, &slot.config, id)
            .await
            .unwrap(),
        SalvageDisposition::AlreadyReported
    );
    let history = slot.history(id);
    let central = slot.central.lock().unwrap();
    assert_eq!(central.reports.len(), 1);
    let report: aq_admission::transport::ResultReport =
        serde_json::from_slice(&central.reports[0]).unwrap();
    assert!(matches!(
        report.outcome,
        aq_admission::transport::ProcessOutcome::Failed
    ));
    assert_eq!(
        history.source.receipt.as_ref().unwrap().source,
        checkpoint.source
    );
    assert_eq!(
        report.source_receipt_ids,
        vec![history.source.receipt.as_ref().unwrap().receipt_id]
    );
    assert_eq!(central.reports[0], history.report.as_ref().unwrap().bytes);
    assert!(history.receipt.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_without_telemetry_reports_an_explicit_hold_when_salvage_is_impossible() {
    let slot = Slot::new().await;
    let id = Uuid::from_u128(0x5ea);
    let mut attempt = source_unknown(&slot.config.git_root, "one", true);
    attempt.native_host.as_mut().unwrap().intent.host_root =
        slot._dir.path().join("missing-telemetry");
    let history = attempt.result.as_mut().unwrap();
    history.failure = None;
    let checkpoint = history.source.checkpoint.clone().unwrap();
    slot.journal(vec![(id, attempt)]);
    let disposition = salvage_interrupted(&slot.worker, &slot.config, id)
        .await
        .unwrap();
    assert_eq!(
        disposition,
        SalvageDisposition::Unsalvageable("no_sandbox_executor", None)
    );
    assert_eq!(
        aq_machine_load::slot_availability::public_code("no_sandbox_executor"),
        "no_sandbox_executor"
    );
    assert_eq!(
        serde_json::to_value(slot.history(id).source.checkpoint).unwrap(),
        serde_json::to_value(Some(checkpoint)).unwrap()
    );
    assert!(slot.central.lock().unwrap().reports.is_empty());
}

/// Criterion 2: when capture or source checkpoint fails after the agent pushed commits via
/// `agent_channel`, the branch head and pushed commit are retained in the journal, never
/// marked `SourceRetentionUnknown`, and `settled_claimed_attempts` leaves an unreported
/// claimed sandbox intact for recovery rather than causing `sandbox_absent`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_failure_retains_pushed_branch_head_and_keeps_sandbox_for_recovery() {
    use crate::native::runner::settled_claimed_attempts;
    use aq_node_git::test_support::{
        Central as GitCentral, config as git_config, git as run_git, remote as git_remote,
    };

    let mut slot = Slot::new().await;
    let central = GitCentral::start();
    let repos = slot._dir.path().join("repositories");
    let wt_root = slot._dir.path().join("worktrees");
    std::fs::create_dir_all(&repos).unwrap();
    let node_cfg = git_config(&repos);
    slot.config.node_git = Some(node_cfg.clone());
    let node = node_cfg.node(git_remote(&central));

    let id = Uuid::from_u128(0x5ec);
    let grant = central.grant("t-retained", None);
    let worktree = wt_root.join(id.to_string());
    let wt = node
        .start(id, worktree.clone(), grant.clone())
        .await
        .unwrap();
    assert_eq!(wt.path, worktree);
    std::fs::write(worktree.join("committed.txt"), "agent work\n").unwrap();
    run_git(&worktree, &["add", "committed.txt"]);
    run_git(&worktree, &["commit", "-qm", "agent commit"]);
    let pushed_hex = run_git(&worktree, &["rev-parse", "HEAD"]);
    run_git(
        &worktree,
        &[
            "push",
            "--quiet",
            central.remote().to_str().unwrap(),
            &format!("HEAD:{}", grant.task_ref),
        ],
    );
    assert_eq!(
        central.head(&grant.task_ref).as_deref(),
        Some(pushed_hex.as_str())
    );

    let mut attempt = source_unknown(&slot.config.git_root, "one", false);
    attempt.source.as_mut().unwrap().worktree = Some(worktree.clone());
    let history = attempt.result.as_mut().unwrap();
    history.failure = None;
    history.source = Default::default();
    history.report = None;
    history.receipt = None;
    let mut journal = Journal::create(
        &slot.config.state_dir.join("journal"),
        slot.worker.node_id,
        slot.config.capacity.clone(),
    )
    .unwrap();
    let boot_id = journal.state().identity.boot_id;
    journal.insert_synthetic(10, vec![(id, attempt)]).unwrap();
    // MaterialStore requires a 0700 root; create_dir_all would follow the
    // process umask (0755 on CI runners).
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(slot.config.state_dir.join("materials"))
        .unwrap();
    let materials = crate::native::materials::MaterialStore::open(
        &slot.config.state_dir.join("materials"),
        aq_admission::transport::WorkerIdentity {
            node_id: slot.worker.node_id,
            boot_id,
        },
        32,
    )
    .unwrap();
    let pipeline = InputPipeline::new(
        journal,
        materials,
        NativeClient::from_config(&slot.worker).unwrap(),
    );
    let node_arc = Arc::new(node);
    let pushed = pipeline
        .retain_branch_head_with_node(id, Some(node_arc))
        .await
        .unwrap();
    assert!(pushed, "pushed commits must be recognized");
    drop(pipeline);

    let saved = slot.history(id);
    assert_eq!(
        saved.source.head.as_ref().map(|h| h.hex.as_str()),
        Some(pushed_hex.as_str())
    );
    assert_eq!(
        saved.source.pushed,
        Some(aq_node_git::Pushed::Pushed {
            task_ref: grant.task_ref,
            commit: pushed_hex,
        })
    );
    assert_ne!(
        saved.failure,
        Some(local::RecoveryCode::SourceRetentionUnknown)
    );
    // Because receipt is still None (capture/report did not finish), settled_claimed_attempts
    // must NOT destroy this sandbox during post-attempt release_claimed even though a claim exists.
    assert_eq!(
        crate::native::runner::claimed_attempts(&slot.config, slot.worker.node_id).unwrap(),
        vec![id]
    );
    assert!(
        settled_claimed_attempts(&slot.config, slot.worker.node_id)
            .unwrap()
            .is_empty()
    );
    tokio::task::spawn_blocking(move || drop(central))
        .await
        .unwrap();
}

/// aq-server dd06277d (5cd7c5ec): a stopped attempt's committed work that never reached its
/// task ref is an owed push the slot reports (so the node service keeps the slot and the
/// workspace) until the push lands; a result that pushed or retained its source owes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpushed_stopped_worktree_is_an_owed_push_until_it_lands() {
    use crate::native::runner::owed_source_candidates;
    use aq_node_git::test_support::{Central as GitCentral, config as git_config, git as run_git};

    let (dir, mut config) = super::super::super::tests::config();
    let central = GitCentral::start();
    std::fs::create_dir(&config.git_root).unwrap();
    config.node_git = Some(git_config(dir.path()));
    // Slot settlement runs after the supervisor stops the slot's aq-git service.
    let worker = WorkerConfig {
        credential: "node-secret".into(),
        ..worker(&central.url, Uuid::from_u128(1))
    };
    let node = config.git_node(&worker).unwrap();
    let id = Uuid::from_u128(0x5cd7_c5ec);
    let grant = central.grant("t-owed", None);
    let worktree = dir.path().join("worktrees").join(id.to_string());
    node.start(id, worktree.clone(), grant.clone())
        .await
        .unwrap();
    std::fs::write(worktree.join("done.txt"), "verified work\n").unwrap();
    run_git(&worktree, &["add", "done.txt"]);
    run_git(&worktree, &["commit", "-qm", "agent commit"]);
    let head = run_git(&worktree, &["rev-parse", "HEAD"]);

    let mut attempt = source_unknown(&config.git_root, "one", false);
    attempt.source.as_mut().unwrap().worktree = Some(worktree.clone());
    let history = attempt.result.as_mut().unwrap();
    (history.failure, history.report, history.receipt) = (None, None, None);
    history.source = Default::default();
    let root = config.state_dir.join("journal");
    let publish = |attempt: Attempt| {
        let _ = std::fs::remove_dir_all(&root);
        let mut journal = Journal::create(&root, worker.node_id, config.capacity.clone()).unwrap();
        journal.insert_synthetic(10, vec![(id, attempt)]).unwrap();
    };
    publish(attempt.clone());

    // An attempt that never launched an agent owes no push, whatever its worktree's HEAD
    // (attempt 03ac9b03, never granted, held desktop slot 1 for 13 hours).
    let mut never_launched = attempt.clone();
    (never_launched.native_host, never_launched.result) = (None, None);
    publish(never_launched);
    assert!(
        owed_source_candidates(&config, worker.node_id)
            .unwrap()
            .is_empty()
    );
    publish(attempt.clone());

    let owed = owed_source_candidates(&config, worker.node_id).unwrap();
    assert_eq!(owed.len(), 1);
    let owed = owed.into_iter().next().unwrap();
    assert_eq!(
        (owed.attempt, &owed.worktree, owed.claimed),
        (id, &worktree, true)
    );
    let path = owed.worktree.clone();
    assert!(
        node.owes_push(path.clone(), id, owed.claimed)
            .await
            .unwrap()
    );
    assert_eq!(
        central.head(&grant.task_ref),
        None,
        "the work is not on the task ref"
    );

    // Older journals could record a push conflict. It leaves the same work owed.
    attempt.result.as_mut().unwrap().source.pushed = Some(aq_node_git::Pushed::Conflict);
    publish(attempt.clone());
    let candidates = owed_source_candidates(&config, worker.node_id).unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].attempt, id);

    let pushed = node
        .push_owed(path.clone(), id, owed.claimed, owed.author)
        .await
        .unwrap();
    assert_eq!(
        pushed,
        aq_node_git::Pushed::Pushed {
            task_ref: grant.task_ref.clone(),
            commit: head.clone()
        }
    );
    assert_eq!(
        central.head(&grant.task_ref).as_deref(),
        Some(head.as_str())
    );
    assert!(!node.owes_push(path, id, true).await.unwrap(), "settled");

    // A result whose source push is journaled owes nothing, whatever its receipts.
    attempt.result.as_mut().unwrap().source.pushed = Some(pushed);
    publish(attempt);
    assert!(
        owed_source_candidates(&config, worker.node_id)
            .unwrap()
            .is_empty()
    );
    tokio::task::spawn_blocking(move || drop(central))
        .await
        .unwrap();
}

/// Starts a slot backed by `aq_node_git::test_support::Central::start_with`, sharing one HTTP
/// endpoint for both central `aq-git` (`/v1/git/...`) and AQ worker routes
/// (`/v1/worker/profiled/terminal-retention`, `/v1/worker/profiled/results`).
struct WorktreeSlot {
    _dir: tempfile::TempDir,
    config: NativeConfig,
    worker: WorkerConfig,
    _git: Git,
    central: Arc<Mutex<Central>>,
    git_central: Option<aq_node_git::test_support::Central>,
    node: aq_node_git::Node,
    grant: aq_node_git::Grant,
    worktree: PathBuf,
    id: Uuid,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_wait_retention_settles_only_after_the_exact_parking_receipt() {
    use crate::hibernation::{InputGate, http::PACKETS_PATH, suspend::checkpoint_directory};
    use crate::native::runner::{owed_source_candidates, reclamation_receipts, resume_owner_wait};
    use aq_lifecycle_protocol::{
        Message, Packet, Receipt, ReceiptDisposition, SCHEMA_VERSION, StopObservation,
        canonical_digest,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    let packets = Arc::new(Mutex::new(Vec::<Packet>::new()));
    let refuse = Arc::new(AtomicBool::new(true));
    let routes = Router::new().route(
        PACKETS_PATH,
        post({
            let packets = packets.clone();
            let refuse = refuse.clone();
            move |headers: HeaderMap, Json(packet): Json<Packet>| async move {
                assert_eq!(headers["authorization"], "Bearer node-secret");
                assert_eq!(headers["x-aq-request"], "1");
                packets.lock().unwrap().push(packet.clone());
                if refuse.load(Ordering::SeqCst) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                let receipt = Receipt {
                    schema_version: SCHEMA_VERSION,
                    message_id: packet.body.message_id,
                    body_digest: packet.body_digest,
                    disposition: ReceiptDisposition::ParkingRecorded,
                    through_sequence: None,
                };
                Json(receipt).into_response()
            }
        }),
    );
    let mut slot = WorktreeSlot::with_routes(routes).await;
    // Replay of the frozen report needs the original configuration. A successful
    // replay never contacts the Docker socket or republishes the result.
    slot.config.executor = Some(recovery_final_message::docker_executor(
        &slot.config,
        &slot._dir.path().join("unused.sock"),
        &slot._dir.path().join("host"),
    ));
    let mut attempt = slot.build_attempt(false);
    attempt.result.as_mut().unwrap().claim = None;
    let binding = attempt.reservation.offer.offered.lifecycle_binding.clone();
    let stopped = attempt
        .native_host
        .as_ref()
        .unwrap()
        .stopped
        .as_ref()
        .unwrap();
    let fixture = parking_fixture();
    let packet: Packet = serde_json::from_value(fixture["valid_packets"][2].clone()).unwrap();
    let Message::Suspend(mut intent) = packet.body.message else {
        unreachable!()
    };
    let packet: Packet = serde_json::from_value(fixture["valid_packets"][3].clone()).unwrap();
    let Message::Parking(mut report) = packet.body.message else {
        unreachable!()
    };
    intent.binding = binding.clone();
    report.binding = binding.clone();
    for retained in &mut report.central_receipts {
        retained.binding_digest = canonical_digest(&binding).unwrap();
    }
    let StopObservation::ReportedStopped {
        guardian_instance_id,
        ..
    } = &mut report.stop
    else {
        panic!("parking fixture must carry stopped-writer proof");
    };
    *guardian_instance_id = stopped.observation.guardian.intent.launch_id;
    slot.write_journal(attempt);
    let result_before = serde_json::to_value(slot.history()).unwrap();
    let dir = super::super::super::parking::directory(&slot.config.state_dir, slot.id);
    let path = checkpoint_directory(&slot.worktree, slot.id);
    let fence = InputGate::new(&path).unwrap().close().unwrap();
    let journal = aq_node_service::lifecycle_journal::Journal::new(&dir, "suspension").unwrap();
    let held = || {
        assert_eq!(
            unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
            Some(slot.id)
        );
        assert!(
            reclamation_receipts(&slot.config, slot.worker.node_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            owed_source_candidates(&slot.config, slot.worker.node_id).unwrap()[0].attempt,
            slot.id
        );
    };
    let resume = || resume_owner_wait(&slot.worker, &slot.config, slot.id);
    held();
    assert!(
        resume()
            .await
            .unwrap_err()
            .to_string()
            .contains("parking journal missing")
    );
    journal
        .store(&serde_json::json!({
            "intent_digest":canonical_digest(&intent).unwrap(), "intent":intent,
            "checkpoint_message_id":Uuid::new_v4(), "parking_message_id":packet.body.message_id,
            "disk_message_id":Uuid::new_v4(), "stop_observation_id":Uuid::new_v4(),
            "checkpoint_recorded":true, "input_fence":fence, "stop":report.stop,
            "credential_fingerprints":[], "scrubbed":true, "uploads":[],
            "effects":report.effects, "compute_released":true, "pending_parking":report
        }))
        .unwrap();
    held();
    assert!(format!("{:#}", resume().await.unwrap_err()).contains("403"));
    held();
    refuse.store(false, Ordering::SeqCst);
    assert!(resume().await.unwrap());
    assert!(resume().await.unwrap());
    let sent = packets.lock().unwrap().clone();
    assert_eq!(
        sent,
        vec![Packet::seal(packet.body.message_id, Message::Parking(report)).unwrap(); 2]
    );
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    assert!(
        owed_source_candidates(&slot.config, slot.worker.node_id)
            .unwrap()
            .is_empty()
    );
    let receipts = reclamation_receipts(&slot.config, slot.worker.node_id)
        .unwrap()
        .unwrap();
    assert_eq!(receipts[0].attempt, slot.id);
    assert_eq!(
        receipts[0].receipt["receipt"]["message_id"],
        sent[0].body.message_id.to_string()
    );
    assert_eq!(serde_json::to_value(slot.history()).unwrap(), result_before);
    assert!(slot.calls().is_empty());

    let saved: Value = journal.load().unwrap().unwrap();
    let mut invalid = saved.clone();
    invalid["parking"][1]["message_id"] = Uuid::new_v4().to_string().into();
    journal.store(&invalid).unwrap();
    assert!(resume().await.is_err());
    assert!(unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).is_err());
    assert!(reclamation_receipts(&slot.config, slot.worker.node_id).is_err());

    let mut stale = saved;
    stale["parking"][0]["binding"]["session"]["boot_id"] = Uuid::new_v4().to_string().into();
    journal.store(&stale).unwrap();
    assert!(
        resume()
            .await
            .unwrap_err()
            .to_string()
            .contains("parking receipt binding changed")
    );
    assert!(unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).is_err());
    assert!(owed_source_candidates(&slot.config, slot.worker.node_id).is_err());
    assert!(reclamation_receipts(&slot.config, slot.worker.node_id).is_err());
    slot.shutdown().await;
}

fn parking_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../aq-lifecycle-protocol/artifacts/fixtures.json"
    ))
    .unwrap()
}

impl WorktreeSlot {
    async fn new() -> Self {
        Self::with_routes(Router::new()).await
    }

    async fn with_routes(routes: Router) -> Self {
        use aq_node_git::test_support::{
            Central as GitCentral, config as git_config, remote as git_remote,
        };
        let (dir, mut config) = super::super::super::tests::config();
        std::fs::create_dir(&config.git_root).unwrap();
        std::fs::set_permissions(&config.git_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = config.git_root.canonicalize().unwrap();
        let git = Git::serve(
            &config.git_socket,
            root.clone(),
            allocation(&config.git_root),
        );
        let central = Arc::new(Mutex::new(Central::default()));
        let extra = Router::new()
            .route("/v1/worker/profiled/results", post(result))
            .route(
                "/v1/worker/profiled/terminal-retention",
                post(terminal_retention),
            )
            .with_state(central.clone())
            .merge(routes);
        let git_central = GitCentral::start_with(extra);
        let repos = dir.path().join("repositories");
        std::fs::create_dir_all(&repos).unwrap();
        let node_cfg = git_config(&repos);
        config.node_git = Some(node_cfg.clone());
        let node = node_cfg.node(git_remote(&git_central));
        let id = Uuid::from_u128(1);
        let task_id = Uuid::from_u128(1);
        let grant = git_central.grant(&task_id.to_string(), None);
        let worktree = root.join("worktrees").join(id.to_string());
        node.start(id, worktree.clone(), grant.clone())
            .await
            .unwrap();
        let mut w = worker(&git_central.url, Uuid::from_u128(1));
        w.credential = "node-secret".into();
        Self {
            _dir: dir,
            config,
            worker: w,
            _git: git,
            central,
            git_central: Some(git_central),
            node,
            grant,
            worktree,
            id,
        }
    }

    fn build_attempt(&self, mark_failure: bool) -> Attempt {
        let mut a = source_unknown(&self.config.git_root, "one", false);
        let root = self.config.git_root.canonicalize().unwrap();
        let pin = |p: &FsPath| {
            let m = std::fs::metadata(p).unwrap();
            crate::native::result::history::DirectoryPin {
                device: m.dev(),
                inode: m.ino(),
            }
        };
        let base_oid = ObjectId {
            algorithm: ObjectAlgorithm::Sha1,
            hex: self.grant.base.clone(),
        };
        let binding = a.reservation.offer.offered.offer.binding.clone();
        let source_binding = aq_worker_protocol::SourceBinding {
            repository_id: self.grant.repository_id,
            binding_generation: 1,
            logical_identity: "fixture".into(),
            base: base_oid.clone(),
        };
        let artifact_id = Uuid::from_u128(0x21);
        let manifest = TransferManifest {
            transfer_id: artifact_id,
            role: aq_worker_protocol::SourceRole::Base,
            checkpoint: base_oid,
            attempt: aq_worker_protocol::AttemptRef {
                attempt_id: binding.attempt_id,
                session_id: Uuid::from_u128(1),
                generation: binding.assignment_generation,
            },
            resolved_spec_digest: binding.execution_spec_digest.as_str().into(),
            source: source_binding.clone(),
            artifact_id,
            manifest_digest: "c".repeat(64),
            bundle_digest: Some("d".repeat(64)),
            manifest_bytes: 128,
            bundle_bytes: 256,
        };
        let s = a.source.as_mut().unwrap();
        s.manifest = Some(manifest);
        s.worktree = Some(self.worktree.clone());
        s.git_grant = Some(self.grant.clone());
        let h = a.result.as_mut().unwrap();
        h.scope.source = source_binding;
        h.scope.managed_root = root.clone();
        h.scope.workspace.path = self.worktree.clone();
        h.scope.git_pin = pin(&root);
        h.scope.workspace_pin = pin(&self.worktree);
        h.source = Default::default();
        h.report = None;
        h.receipt = None;
        h.failure = mark_failure.then_some(local::RecoveryCode::SourceRetentionUnknown);
        h.validate().unwrap();
        a
    }

    fn write_journal(&self, attempt: Attempt) {
        let root = self.config.state_dir.join("journal");
        let _ = std::fs::remove_dir_all(&root);
        let mut journal =
            Journal::create(&root, self.worker.node_id, self.config.capacity.clone()).unwrap();
        let stop = attempt.result.as_ref().unwrap().stop.as_ref().unwrap();
        self.central.lock().unwrap().stopped_receipt = Some(stop.stopped_receipt.clone());
        journal
            .insert_synthetic(10, vec![(self.id, attempt)])
            .unwrap();
    }

    fn history(&self) -> ResultHistory {
        let root = self.config.state_dir.join("journal");
        let journal =
            Journal::open(&root, self.worker.node_id, self.config.capacity.clone()).unwrap();
        journal.state().result_history(self.id).unwrap().clone()
    }

    fn calls(&self) -> Vec<(String, Uuid)> {
        self.central.lock().unwrap().calls.clone()
    }

    fn git_head(&self) -> Option<String> {
        self.git_central
            .as_ref()
            .unwrap()
            .head(&self.grant.task_ref)
    }

    fn claim(&self, conclusion: &str, mark_failure: bool) -> Attempt {
        let mut attempt = self.build_attempt(mark_failure);
        let h = attempt.result.as_mut().unwrap();
        let submission = local::Submission::new(
            h.scope.binding.clone(),
            local::SubmissionInput {
                schema_version: 1,
                conclusion: local::Conclusion::new(conclusion).unwrap(),
            },
        )
        .unwrap();
        let bytes = local::encode(&submission).unwrap();
        let claim = h.claim.as_mut().unwrap();
        claim.bytes_digest = aq_session_protocol::Digest::of(&bytes);
        claim.submission_digest = submission.digest().unwrap();
        claim.bytes = bytes;
        attempt
    }

    fn commit_locally(&self, changed: bool) -> String {
        use aq_node_git::test_support::git;
        if changed {
            std::fs::write(self.worktree.join("work.txt"), "committed result\n").unwrap();
            git(&self.worktree, &["add", "work.txt"]);
        }
        git(
            &self.worktree,
            &["commit", "--allow-empty", "-qm", "Result"],
        );
        let head = git(&self.worktree, &["rev-parse", "HEAD"]);
        assert_ne!(head, self.grant.base);
        assert!(self.git_head().is_none());
        self.central.lock().unwrap().expected_git_head = Some((
            self.git_central.as_ref().unwrap().remote(),
            self.grant.task_ref.clone(),
            head.clone(),
        ));
        head
    }

    async fn reconcile(&self) -> Result<ReconcileDisposition> {
        reconcile_native(&self.worker, &self.config, self.id).await
    }

    fn assert_retained_result(&self, head: &str, tree_changed: bool, changes: &str) {
        use crate::native::runner::unconfirmed_retention_attempt;
        let h = self.history();
        assert_eq!(self.git_head().as_deref(), Some(head));
        assert_eq!(h.source.head.unwrap().hex, head);
        assert_eq!(h.source.commit_tree_changed, Some(tree_changed));
        assert!(h.source.terminal_retention_receipt.is_some());
        assert!(h.receipt.is_some());
        let c = self.central.lock().unwrap();
        assert!(c.calls.len() >= 2);
        let (report_call, retention_calls) = c.calls.split_last().unwrap();
        assert_eq!(report_call.0, "report");
        assert!(
            retention_calls
                .iter()
                .all(|call| call.0 == "terminal_retention")
        );
        assert_eq!(
            c.reported_source,
            Some((self.grant.task_ref.clone(), head.to_owned()))
        );
        let report = aq_admission::result_record::decode_report(&c.reports[0]).unwrap();
        assert!(matches!(
            report.outcome,
            aq_admission::transport::ProcessOutcome::Success
        ));
        assert!(
            report
                .conclusion
                .as_str()
                .starts_with(&format!("Outcome: done; {changes}")),
            "{}",
            report.conclusion.as_str()
        );
        if tree_changed {
            assert!(
                !report
                    .conclusion
                    .as_str()
                    .to_ascii_lowercase()
                    .contains("changes: none")
            );
        }
        assert_eq!(
            unconfirmed_retention_attempt(&self.config, self.worker.node_id).unwrap(),
            None
        );
    }

    async fn shutdown(mut self) {
        if let Some(central) = self.git_central.take() {
            tokio::task::spawn_blocking(move || drop(central))
                .await
                .unwrap();
        }
    }
}

#[path = "recovery_final_message.rs"]
mod recovery_final_message;
#[cfg(feature = "project_environments")]
#[path = "recovery_readoption.rs"]
mod recovery_readoption;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_claim_no_changes_is_corrected_after_a_changed_commit() {
    let slot = WorktreeSlot::new().await;
    let attempt = slot.claim("Outcome: done; Changes: none; Copied: none", true);
    slot.write_journal(attempt);
    let head = slot.commit_locally(true);
    assert_eq!(
        slot.reconcile().await.unwrap(),
        ReconcileDisposition::ResultRecorded
    );
    slot.assert_retained_result(
        &head,
        true,
        "Changes: committed tree differs from attempt base;",
    );
    slot.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_claim_with_tree_identical_commit_records_no_source_changes() {
    let slot = WorktreeSlot::new().await;
    let attempt = slot.claim("Outcome: done; Changes: none; Copied: none", true);
    slot.write_journal(attempt);
    let head = slot.commit_locally(false);
    assert_eq!(
        slot.reconcile().await.unwrap(),
        ReconcileDisposition::ResultRecorded
    );
    slot.assert_retained_result(
        &head,
        false,
        "Changes: none; Final tree matches attempt base;",
    );
    slot.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_claim_accurate_changed_head_recovers_without_failure_marker() {
    use crate::native::runner::{claimed_worktree_needs_retention, unconfirmed_worktree_claim};

    let slot = WorktreeSlot::new().await;
    let head = slot.commit_locally(true);
    let mut attempt = slot.claim("Outcome: done; Changes: work.txt", false);
    let stop = attempt.native_host.as_mut().unwrap().stopped.take();
    assert!(claimed_worktree_needs_retention(&attempt));
    attempt.native_host.as_mut().unwrap().stopped = stop;
    slot.write_journal(attempt);
    // A stopped claim with no failure marker must recover all the way to the push,
    // and an unavailable receipt must keep the slot held and the report unsent.
    slot.central.lock().unwrap().lose.push("terminal_retention");
    let error = slot.reconcile().await.unwrap_err();
    assert!(format!("{error:#}").contains("502"), "{error:#}");
    assert_eq!(slot.git_head().as_deref(), Some(head.as_str()));
    assert_eq!(slot.history().source.commit_tree_changed, Some(true));
    assert!(slot.central.lock().unwrap().reports.is_empty());
    assert_eq!(
        unconfirmed_worktree_claim(&slot.config, slot.worker.node_id).unwrap(),
        Some(slot.id)
    );
    assert_eq!(
        slot.reconcile().await.unwrap(),
        ReconcileDisposition::ResultRecorded
    );
    slot.assert_retained_result(
        &head,
        true,
        "Changes: committed tree differs from attempt base;",
    );
    assert_eq!(
        unconfirmed_worktree_claim(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    slot.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_claim_recorded_before_push_recovers_the_exact_head_after_restart() {
    recover_legacy_claim(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_claim_in_an_archived_journal_recovers_the_retained_ref() {
    recover_legacy_claim(true).await;
}

async fn recover_legacy_claim(archived: bool) {
    use crate::native::runner::unconfirmed_retention_attempt;
    use aq_admission::{
        Label, result_record,
        transport::{ResultReport, WorkerIdentity},
    };

    let mut slot = WorktreeSlot::new().await;
    let mut attempt = slot.claim("Outcome: done; Changes: work.txt", false);
    let head = slot.commit_locally(true);
    let (stop, stopped_receipt) = crate::native::journal::result_terminal_stop(&attempt).unwrap();
    let stop = stop.clone();
    let h = attempt.result.as_mut().unwrap();
    let binding = &h.scope.binding;
    let (node_id, boot_id) = match binding.launch.session {
        aq_session_protocol::SessionIdentity::Remote {
            node_id, boot_id, ..
        } => (node_id, boot_id),
        _ => unreachable!(),
    };
    // Older workers could send a result with AQ-Push-Conflict and no source
    // receipt. The result receipt only acknowledges that immutable report.
    h.source.head = Some(ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex: head.clone(),
    });
    h.source.pushed = Some(aq_node_git::Pushed::Conflict);
    let report = ResultReport {
        schema_version: 1,
        operation_id: binding.operation_id,
        identity: WorkerIdentity { node_id, boot_id },
        binding: binding.launch.clone(),
        report_id: binding.report_id,
        supersedes: None,
        outcome: h.stop.as_ref().unwrap().outcome,
        stop: stop.evidence,
        source_receipt_ids: vec![],
        pending_effect_ids: vec![],
        conclusion: Label::new(
            h.claim
                .as_ref()
                .unwrap()
                .submission()
                .unwrap()
                .conclusion
                .as_str(),
        )
        .unwrap(),
        agent_turns: stop.agent_turns,
        provider_limit: None,
        started_head: None,
    };
    let digest = result_record::report_digest(&report).unwrap();
    let bytes = serde_json::to_vec(&report).unwrap();
    h.receipt = Some(result_record::Receipt {
        schema_version: 1,
        operation_id: report.operation_id,
        report_id: report.report_id,
        binding: report.binding.clone(),
        report_digest: digest.clone(),
        expected_outcome: binding.expected_outcome.clone(),
        stopped_receipt,
        recorded_at_ms: 1,
        disposition: result_record::Disposition::Recorded,
    });
    h.report = Some(crate::native::result::history::ReportIntent {
        request: report,
        bytes: bytes.clone(),
        digest,
        recorded_revision: 6,
    });
    slot.write_journal(attempt);
    let retained_ref = format!("refs/aq/unpushed/{}", slot.id);
    let repository = aq_node_git::NodeGit::open(&slot.worktree)
        .unwrap()
        .repository;
    if archived {
        aq_node_git::test_support::git(&slot.worktree, &["update-ref", &retained_ref, &head]);
        slot.node.end(slot.worktree.clone()).await.unwrap();
        let archive = slot.config.state_dir.join("archive");
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&archive)
            .unwrap();
        std::fs::rename(
            slot.config.state_dir.join("journal"),
            archive.join("journal"),
        )
        .unwrap();
        std::fs::rename(&slot.config.git_root, archive.join("git")).unwrap();
        slot.config.state_dir = archive;
        slot.config.git_root = slot.config.state_dir.join("git");
        slot.config.git_socket = slot.config.state_dir.join("retired-aq-git.sock");
    }
    let local_head = || {
        let (path, name) = if archived {
            (&repository, retained_ref.as_str())
        } else {
            (&slot.worktree, "HEAD")
        };
        aq_node_git::test_support::git(path, &["rev-parse", name])
    };

    let refuse = &slot.git_central.as_ref().unwrap().refuse;
    refuse.store(true, Ordering::SeqCst);
    let error = slot.reconcile().await.unwrap_err();
    assert!(error.is::<aq_node_git::PublicationRefused>(), "{error:#}");
    assert!(slot.git_head().is_none());
    assert_eq!(local_head(), head);
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        Some(slot.id)
    );
    refuse.store(false, Ordering::SeqCst);

    slot.central.lock().unwrap().lose.push("terminal_retention");
    assert!(slot.reconcile().await.is_err());
    assert_eq!(slot.git_head().as_deref(), Some(head.as_str()));
    assert_eq!(local_head(), head);
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        Some(slot.id)
    );

    // The next invocation reopens the journal after the first owner exits.
    assert_eq!(
        slot.reconcile().await.unwrap(),
        ReconcileDisposition::ResultRecorded
    );
    let h = slot.history();
    assert_eq!(h.source.head.unwrap().hex, head);
    assert_eq!(h.report.unwrap().bytes, bytes);
    assert!(h.source.terminal_retention_receipt.is_some());
    assert_eq!(slot.git_head().as_deref(), Some(head.as_str()));
    if archived {
        assert_eq!(
            local_head(),
            head,
            "keep the original local ref after recovery"
        );
    }
    assert!(slot.central.lock().unwrap().reports.is_empty());
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    slot.shutdown().await;
}

/// Criterion 2 & 4: normal worktree attempt end enforces the strict sequence:
/// `source capture (commit) -> push to aq-git task branch -> durable terminal-retention receipt
/// -> result report -> worktree cleanup / slot release`. Also reproduces the previous bug where
/// `pushed` without a terminal-retention receipt was treated as complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_normal_end_enforces_push_then_terminal_retention_receipt_then_report_then_cleanup()
 {
    use crate::native::result::terminal_retention as tr;
    use crate::native::runner::{settled_claimed_attempts, unconfirmed_retention_attempt};

    let slot = WorktreeSlot::new().await;
    std::fs::write(slot.worktree.join("work.txt"), "normal end output\n").unwrap();
    let mut attempt = slot.build_attempt(true);

    // Reproduce the previous bug: a pushed worktree WITHOUT terminal_retention_receipt must
    // NOT count as confirmed retention, must NOT settle claimed sandboxes, and must block release.
    {
        let mut unconfirmed = attempt.clone();
        unconfirmed.result.as_mut().unwrap().source.pushed = Some(aq_node_git::Pushed::Pushed {
            task_ref: slot.grant.task_ref.clone(),
            commit: "e".repeat(40),
        });
        assert!(
            !unconfirmed
                .result
                .as_ref()
                .unwrap()
                .source
                .has_confirmed_retention()
        );
        slot.write_journal(unconfirmed);
        assert!(
            crate::native::runner::reclamation_receipts(&slot.config, slot.worker.node_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
            Some(slot.id),
            "pushed worktree without terminal retention receipt must block slot release"
        );
        assert!(
            settled_claimed_attempts(&slot.config, slot.worker.node_id)
                .unwrap()
                .is_empty(),
            "sandbox must not be destroyed before retention receipt and result report"
        );
    }

    // Now run the full normal-end sequence from unpushed worktree edits.
    attempt.result.as_mut().unwrap().source = Default::default();
    slot.write_journal(attempt);
    assert!(slot.git_head().is_none(), "nothing pushed before retention");

    let disp = reconcile_native(&slot.worker, &slot.config, slot.id)
        .await
        .unwrap();
    assert_eq!(disp, ReconcileDisposition::ResultRecorded);

    // 1. Source captured and pushed to central aq-git task branch.
    let h = slot.history();
    let Some(aq_node_git::Pushed::Pushed { task_ref, commit }) = &h.source.pushed else {
        panic!("expected pushed commit in journal: {:?}", h.source.pushed);
    };
    assert_eq!(task_ref, &slot.grant.task_ref);
    assert_eq!(slot.git_head().as_deref(), Some(commit.as_str()));

    // 2. Durable terminal-retention receipt obtained BEFORE result report.
    let calls = slot.calls();
    assert_eq!(
        calls.len(),
        2,
        "expected [terminal_retention, report]: {calls:?}"
    );
    assert_eq!(calls[0].0, "terminal_retention");
    assert_eq!(calls[1].0, "report");
    let req_path = tr::path(&slot.config.state_dir, slot.id, "request");
    let ack_path = tr::path(&slot.config.state_dir, slot.id, "receipt");
    assert!(req_path.is_file(), "durable request outbox persisted");
    assert!(ack_path.is_file(), "durable receipt persisted");
    assert_eq!(std::fs::metadata(&ack_path).unwrap().mode() & 0o777, 0o600);
    assert!(
        h.source.terminal_retention_receipt.is_some() && h.source.has_confirmed_retention(),
        "journal must record confirmed terminal-retention receipt"
    );

    // 3. Result report recorded after retention receipt.
    assert!(h.receipt.is_some());
    let reclamation =
        crate::native::runner::reclamation_receipts(&slot.config, slot.worker.node_id)
            .unwrap()
            .unwrap();
    assert_eq!(reclamation.len(), 1);
    assert_eq!(reclamation[0].attempt, slot.id);
    assert_eq!(
        reclamation[0].receipt,
        serde_json::to_value(h.source.terminal_retention_receipt.as_ref().unwrap()).unwrap()
    );

    // 4. Worktree cleaned up and slot eligible for release ONLY now.
    assert!(
        !slot.worktree.exists(),
        "worktree removed after both receipts"
    );
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    assert_eq!(
        settled_claimed_attempts(&slot.config, slot.worker.node_id).unwrap(),
        vec![slot.id]
    );
    slot.shutdown().await;
}

/// Criterion 3: crash between `push` to central `aq-git` and receiving the durable
/// terminal-retention receipt. Before recovery completes, the slot stays unconfirmed (blocked
/// from release), the sandbox is not destroyed, the worktree is kept, and no result report is
/// sent. After restart, recovery replays the exact same `operation_id`/request bytes without
/// pushing again, persists the receipt, reports the result, and only then allows slot release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_crash_between_push_and_terminal_retention_receipt_replays_exact_operation() {
    use crate::native::result::terminal_retention as tr;
    use crate::native::runner::{
        needs_pushed_retention_or_report, settled_claimed_attempts, unconfirmed_retention_attempt,
    };

    let slot = WorktreeSlot::new().await;
    std::fs::write(slot.worktree.join("work.txt"), "crash before receipt\n").unwrap();
    // Simulate a crash right after push succeeded and BEFORE terminal-retention receipt:
    // commit & push the worktree, record `h.source.pushed`, leave `failure = None` (hard crash).
    let (_, pushed) = slot
        .node
        .finish(slot.worktree.clone(), "AQ attempt".into())
        .await
        .unwrap();
    let aq_node_git::Pushed::Pushed {
        commit: head_hex, ..
    } = pushed.clone()
    else {
        panic!("expected pushed commit: {pushed:?}");
    };
    assert_eq!(slot.git_head().as_deref(), Some(head_hex.as_str()));
    let mut attempt = slot.build_attempt(false);
    attempt.result.as_mut().unwrap().source.head = Some(ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex: head_hex.clone(),
    });
    attempt.result.as_mut().unwrap().source.pushed = Some(pushed.clone());
    assert!(needs_pushed_retention_or_report(&attempt));
    slot.write_journal(attempt);

    // First recovery pass loses the terminal-retention reply (502 after writing .request.json).
    slot.central.lock().unwrap().lose.push("terminal_retention");
    let err = reconcile_native(&slot.worker, &slot.config, slot.id)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("502"),
        "expected 502 terminal retention error: {err:#}"
    );
    let req_bytes = std::fs::read(tr::path(&slot.config.state_dir, slot.id, "request")).unwrap();
    assert!(!tr::path(&slot.config.state_dir, slot.id, "receipt").exists());
    assert!(slot.worktree.exists(), "worktree kept until confirmed");
    assert!(
        slot.central.lock().unwrap().reports.is_empty(),
        "must not report result before terminal-retention receipt"
    );
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        Some(slot.id)
    );
    assert!(
        settled_claimed_attempts(&slot.config, slot.worker.node_id)
            .unwrap()
            .is_empty()
    );

    // Restart recovery: replays the exact same request bytes/operation_id, gets receipt, reports.
    let disp = reconcile_native(&slot.worker, &slot.config, slot.id)
        .await
        .unwrap();
    assert_eq!(disp, ReconcileDisposition::ResultRecorded);
    assert_eq!(slot.git_head().as_deref(), Some(head_hex.as_str()));
    {
        let c = slot.central.lock().unwrap();
        assert_eq!(
            c.terminal_retentions,
            vec![req_bytes.clone(), req_bytes],
            "retry must replay exact original request bytes and operation_id"
        );
        assert_eq!(c.reports.len(), 1);
    }
    let h = slot.history();
    assert!(h.source.has_confirmed_retention() && h.receipt.is_some());
    assert!(!slot.worktree.exists());
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    assert_eq!(
        settled_claimed_attempts(&slot.config, slot.worker.node_id).unwrap(),
        vec![slot.id]
    );
    slot.shutdown().await;
}

/// Criterion 3: crash between receiving the durable terminal-retention receipt and slot release.
/// Covers both (a) crash after `.receipt.json` is written on disk before journal update / result
/// report (recovery adopts `.receipt.json` with 0 extra `/terminal-retention` POSTs, sends result
/// report, then clears `unconfirmed_retention_attempt`), and (b) crash after both receipts are
/// journaled before slot archive (recovery settles cleanly with 0 extra HTTP POSTs).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_crash_between_terminal_retention_receipt_and_slot_release_settles_without_reposting()
 {
    use crate::native::result::terminal_retention as tr;
    use crate::native::runner::{settled_claimed_attempts, unconfirmed_retention_attempt};

    let slot = WorktreeSlot::new().await;
    std::fs::write(slot.worktree.join("work.txt"), "crash after receipt\n").unwrap();
    let (_, pushed) = slot
        .node
        .finish(slot.worktree.clone(), "AQ attempt".into())
        .await
        .unwrap();
    let aq_node_git::Pushed::Pushed {
        commit: head_hex, ..
    } = pushed.clone()
    else {
        panic!("expected pushed commit: {pushed:?}");
    };
    let mut attempt = slot.build_attempt(false);
    attempt.result.as_mut().unwrap().source.head = Some(ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex: head_hex,
    });
    attempt.result.as_mut().unwrap().source.pushed = Some(pushed);
    slot.write_journal(attempt.clone());

    // (a) Simulate crash right after `.receipt.json` is durably written on disk BEFORE the
    // journal is updated with `terminal_retention_receipt` or `report`.
    let client = NativeClient::from_config(&slot.worker).unwrap();
    let identity = tr::Identity::for_pushed_attempt(&attempt, slot.worker.node_id).unwrap();
    let held = tr::open_state_dir(&slot.config.state_dir).unwrap();
    let op = tr::Operation::open(&slot.config.state_dir, &held, identity).unwrap();
    op.acknowledge_with(|bytes| client.confirm_terminal_retention(bytes))
        .await
        .unwrap();
    drop(held);
    assert!(tr::path(&slot.config.state_dir, slot.id, "receipt").is_file());
    assert_eq!(slot.central.lock().unwrap().terminal_retentions.len(), 1);
    assert!(slot.central.lock().unwrap().reports.is_empty());
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        Some(slot.id)
    );
    assert!(
        settled_claimed_attempts(&slot.config, slot.worker.node_id)
            .unwrap()
            .is_empty()
    );
    assert!(slot.worktree.exists());

    // Restart recovery: adopts `.receipt.json` (0 extra terminal-retention POSTs), sends report.
    let disp = reconcile_native(&slot.worker, &slot.config, slot.id)
        .await
        .unwrap();
    assert_eq!(disp, ReconcileDisposition::ResultRecorded);
    assert_eq!(
        slot.central.lock().unwrap().terminal_retentions.len(),
        1,
        "must adopt durable .receipt.json without re-posting"
    );
    assert_eq!(slot.central.lock().unwrap().reports.len(), 1);
    let h = slot.history();
    assert!(h.source.has_confirmed_retention() && h.receipt.is_some());
    assert!(!slot.worktree.exists());
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    assert_eq!(
        settled_claimed_attempts(&slot.config, slot.worker.node_id).unwrap(),
        vec![slot.id]
    );

    // (b) Simulate crash after both receipts are journaled before the supervisor archives the slot.
    let calls_before = slot.calls().len();
    let again = reconcile_native(&slot.worker, &slot.config, slot.id)
        .await
        .unwrap();
    assert_eq!(again, ReconcileDisposition::ResultRecorded);
    assert_eq!(slot.calls().len(), calls_before, "no extra HTTP calls");
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    slot.shutdown().await;
}

impl WorktreeSlot {
    /// The attempt as a stop without a result claim leaves it (task 84a0156f-…-0192): the
    /// physical stop and its acknowledged Stopped receipt are journaled, the result intake is
    /// closed with no claim, stop anchor, report or source custody, and the attempt's real
    /// (empty) local result channel proves that no submission is pending.
    fn unclaimed_attempt(&self) -> (Attempt, aq_session_protocol::ArtifactRef) {
        let mut a = self.build_attempt(false);
        let h = a.result.as_mut().unwrap();
        let stopped_receipt = h.stop.as_ref().unwrap().stopped_receipt.clone();
        (h.claim, h.stop) = (None, None);
        let storage = aq_agent_client::completion::storage::ChannelStorage::create(
            &h.scope.root,
            &h.scope.workspace.path,
        )
        .unwrap();
        let crate::native::result::history::StorageStage::Ready { pins, .. } = &mut h.scope.storage
        else {
            panic!("fixture storage is ready");
        };
        *pins = storage.pins().clone();
        h.validate().unwrap();
        (a, stopped_receipt)
    }

    fn write_unclaimed_journal(
        &self,
        attempt: Attempt,
        stopped_receipt: aq_session_protocol::ArtifactRef,
    ) {
        let root = self.config.state_dir.join("journal");
        let _ = std::fs::remove_dir_all(&root);
        let mut journal =
            Journal::create(&root, self.worker.node_id, self.config.capacity.clone()).unwrap();
        self.central.lock().unwrap().stopped_receipt = Some(stopped_receipt);
        journal
            .insert_synthetic(10, vec![(self.id, attempt)])
            .unwrap();
    }

    /// Agent work as a session leaves it: one commit not pushed and one uncommitted file.
    fn leave_unpushed_and_uncommitted_work(&self) {
        use aq_node_git::test_support::git as run_git;
        std::fs::write(
            self.worktree.join("committed.txt"),
            "committed, not pushed\n",
        )
        .unwrap();
        run_git(&self.worktree, &["add", "committed.txt"]);
        run_git(&self.worktree, &["commit", "-qm", "agent commit"]);
        std::fs::write(self.worktree.join("uncommitted.txt"), "never committed\n").unwrap();
    }

    fn assert_retained_commit_holds_the_work(&self, commit: &str) {
        use aq_node_git::test_support::git as run_git;
        for (file, text) in [
            ("committed.txt", "committed, not pushed"),
            ("uncommitted.txt", "never committed"),
        ] {
            let shown = run_git(&self.worktree, &["show", &format!("{commit}:{file}")]);
            assert_eq!(
                shown.trim(),
                text,
                "{file} retained in the pushed checkpoint"
            );
        }
    }
}

/// Task 84a0156f-…-0192, criteria 1, 2 and 4 (restart owner): a worktree attempt that stopped
/// without a result claim (natural exit, a killed process or a freed slot all leave this same
/// journal) holds its slot until its committed-unpushed and uncommitted work is checkpointed,
/// pushed to its aq-git task branch and confirmed by a durable terminal-retention receipt.
/// No claim and no result report are made. On main 4ac1f5f2 nothing was pushed: the
/// attempt had no claim, so the source was never captured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unclaimed_stop_pushes_unpushed_and_uncommitted_work_before_the_slot_is_released() {
    use crate::native::result::terminal_retention as tr;
    use crate::native::runner::{
        settled_claimed_attempts, unclaimed_source_unretained, unconfirmed_retention_attempt,
    };

    let slot = WorktreeSlot::new().await;
    slot.leave_unpushed_and_uncommitted_work();
    let (attempt, stopped_receipt) = slot.unclaimed_attempt();
    assert!(unclaimed_source_unretained(&attempt));
    slot.write_unclaimed_journal(attempt, stopped_receipt);
    assert!(
        slot.git_head().is_none(),
        "nothing pushed when the session ended"
    );
    // The owed push keeps the slot held: it is never released before retention.
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        Some(slot.id),
        "an unclaimed stop with an owed push must keep its slot held"
    );

    let disp = reconcile_native(&slot.worker, &slot.config, slot.id)
        .await
        .unwrap();
    assert_eq!(disp, ReconcileDisposition::UnclaimedSourceRetained);

    let h = slot.history();
    let Some(aq_node_git::Pushed::Pushed { task_ref, commit }) = &h.source.pushed else {
        panic!("expected a pushed checkpoint: {:?}", h.source.pushed);
    };
    assert_eq!(task_ref, &slot.grant.task_ref);
    assert_eq!(slot.git_head().as_deref(), Some(commit.as_str()));
    assert_eq!(
        h.source.head.as_ref().map(|o| o.hex.as_str()),
        Some(commit.as_str()),
        "the retained head is journaled"
    );
    slot.assert_retained_commit_holds_the_work(commit);
    assert!(h.source.terminal_retention_receipt.is_some() && h.source.has_confirmed_retention());
    assert!(tr::path(&slot.config.state_dir, slot.id, "receipt").is_file());
    // No result claim is fabricated and no report is sent.
    assert!(h.claim.is_none() && h.stop.is_none() && h.report.is_none() && h.receipt.is_none());
    let calls: Vec<_> = slot.calls().into_iter().map(|(c, _)| c).collect();
    assert_eq!(calls, ["terminal_retention"]);
    // Only now may the slot be released; the unclaimed sandbox is never destroyed as claimed.
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    assert!(
        settled_claimed_attempts(&slot.config, slot.worker.node_id)
            .unwrap()
            .is_empty()
    );
    // A repeated pass changes nothing and posts nothing.
    assert_eq!(
        reconcile_native(&slot.worker, &slot.config, slot.id)
            .await
            .unwrap(),
        ReconcileDisposition::StopReported
    );
    assert_eq!(slot.calls().len(), 1);
    slot.shutdown().await;
}

/// Task 84a0156f-…-0192, criterion 3: the terminal-retention reply is lost after the push (a
/// crash between push and receipt). The slot stays held with the pushed head journaled; the
/// next pass after a restart replays the exact stored request, records the receipt and only
/// then lets the slot go. The owed push is never given up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unclaimed_stop_whose_retention_receipt_is_lost_stays_held_and_recovers_after_restart() {
    use crate::native::result::terminal_retention as tr;
    use crate::native::runner::unconfirmed_retention_attempt;

    let slot = WorktreeSlot::new().await;
    slot.leave_unpushed_and_uncommitted_work();
    let (attempt, stopped_receipt) = slot.unclaimed_attempt();
    slot.write_unclaimed_journal(attempt, stopped_receipt);

    slot.central.lock().unwrap().lose.push("terminal_retention");
    let err = reconcile_native(&slot.worker, &slot.config, slot.id)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("502"), "{err:#}");
    let h = slot.history();
    let Some(aq_node_git::Pushed::Pushed { commit, .. }) = h.source.pushed.clone() else {
        panic!(
            "the push is journaled before the receipt: {:?}",
            h.source.pushed
        );
    };
    assert_eq!(slot.git_head().as_deref(), Some(commit.as_str()));
    assert!(h.source.terminal_retention_receipt.is_none());
    assert!(!tr::path(&slot.config.state_dir, slot.id, "receipt").exists());
    let request = std::fs::read(tr::path(&slot.config.state_dir, slot.id, "request")).unwrap();
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        Some(slot.id),
        "retention failure keeps the slot held"
    );

    // Restart: the same journal and outbox, a new recovery pass.
    let disp = reconcile_native(&slot.worker, &slot.config, slot.id)
        .await
        .unwrap();
    assert_eq!(disp, ReconcileDisposition::UnclaimedSourceRetained);
    assert_eq!(
        slot.central.lock().unwrap().terminal_retentions,
        vec![request.clone(), request],
        "the retry replays the exact stored request"
    );
    let h = slot.history();
    assert_eq!(
        h.source.pushed,
        Some(aq_node_git::Pushed::Pushed {
            task_ref: slot.grant.task_ref.clone(),
            commit: commit.clone(),
        }),
        "no second checkpoint or push"
    );
    slot.assert_retained_commit_holds_the_work(&commit);
    assert!(h.source.has_confirmed_retention() && h.claim.is_none() && h.report.is_none());
    assert!(slot.central.lock().unwrap().reports.is_empty());
    assert_eq!(
        unconfirmed_retention_attempt(&slot.config, slot.worker.node_id).unwrap(),
        None
    );
    slot.shutdown().await;
}

/// The shared no-claim completion used by RunningHost (both native runners):
/// real checkpoint/push/receipt before the bounded comment, and source remains
/// releasable regardless of comment delivery. A restart replays the operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unclaimed_native_stop_posts_final_text_after_retention_and_replays_without_a_second_comment()
 {
    use crate::native::result::{ResultStopCause, retain_unclaimed_after_restart, salvage_roots};
    use crate::native::runner::{codex::UnclaimedStopReport, final_message::complete_report};
    use aq_handoff_note::final_message::{PostStatus, comment_body, comment_operation};
    use std::io::Read;
    for harness in ["claude_docker", "codex"] {
        for (trigger, cause) in [
            ("natural", ResultStopCause::Natural),
            ("slot_freed", ResultStopCause::Failure),
        ] {
            let slot = WorktreeSlot::new().await;
            slot.leave_unpushed_and_uncommitted_work();
            let (attempt, stopped_receipt) = slot.unclaimed_attempt();
            slot.write_unclaimed_journal(attempt, stopped_receipt);
            let root = slot._dir.path().join("comments");
            let channel = root.join(slot.id.to_string());
            std::fs::create_dir_all(&channel).unwrap();
            let listener =
                std::os::unix::net::UnixListener::bind(channel.join(aq_agent_channel::SOCKET_NAME))
                    .unwrap();
            let transcript = slot._dir.path().join("transcript");
            std::fs::create_dir(&transcript).unwrap();
            let text = format!(
                "{harness} {trigger}: done\u{7}\n```\n{}",
                "é".repeat(20_000)
            );
            let record = if harness == "claude_docker" {
                serde_json::json!({"type":"assistant","message":{"model":"claude","content":[{"type":"text","text":text}]}})
            } else {
                serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","phase":"final_answer","content":[{"type":"Text","text":text}]}}})
            };
            std::fs::write(transcript.join("session.jsonl"), format!("{record}\n")).unwrap();
            let receipt = crate::native::result::terminal_retention::path(
                &slot.config.state_dir,
                slot.id,
                "receipt",
            );
            let id = slot.id;
            let expected = comment_body(id, &text);
            let server = std::thread::spawn(move || {
                let mut comments = BTreeMap::new();
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    assert!(
                        receipt.is_file(),
                        "source receipt must precede comment delivery"
                    );
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" {
                            break;
                        }
                        if let Some(value) = line.strip_prefix("Content-Length: ") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut bytes = vec![0; length];
                    reader.read_exact(&mut bytes).unwrap();
                    let value: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(value["body"], expected);
                    assert_eq!(value["operation_id"], comment_operation(id).to_string());
                    comments.insert(value["operation_id"].to_string(), value);
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .unwrap();
                }
                comments.len()
            });
            for _restart in 0..2 {
                let journal = Journal::open(
                    &slot.config.state_dir.join("journal"),
                    slot.worker.node_id,
                    slot.config.capacity.clone(),
                )
                .unwrap();
                let roots =
                    salvage_roots(journal.state().result_history(slot.id).unwrap()).unwrap();
                let client = NativeClient::from_config(&slot.worker).unwrap();
                let retained = retain_unclaimed_after_restart(
                    journal,
                    slot.id,
                    roots,
                    slot.config.git_client(&slot.worker).unwrap(),
                    &client,
                )
                .await
                .unwrap()
                .unwrap();
                let mut report = UnclaimedStopReport {
                    outcome: cause.unclaimed_outcome(),
                    retained,
                    final_message: PostStatus::NoChannel,
                };
                complete_report(&mut report, Some(root.clone()), Some(transcript.clone())).await;
                assert_eq!(report.final_message, PostStatus::Posted);
                assert_eq!(
                    serde_json::to_value(report.outcome).unwrap(),
                    serde_json::to_value(cause.unclaimed_outcome()).unwrap()
                );
                assert!(slot.history().claim.is_none() && slot.history().report.is_none());
                assert_eq!(
                    crate::native::runner::unconfirmed_retention_attempt(
                        &slot.config,
                        slot.worker.node_id
                    )
                    .unwrap(),
                    None
                );
                slot.assert_retained_commit_holds_the_work(&report.retained.head.hex);
            }
            assert_eq!(server.join().unwrap(), 1);
            slot.shutdown().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unclaimed_final_message_failures_never_hold_retained_source_or_change_the_stop() {
    use crate::native::result::{retain_unclaimed_after_restart, salvage_roots};
    use crate::native::runner::{codex::UnclaimedStopReport, final_message::complete_report};
    use aq_handoff_note::final_message::PostStatus;
    for mode in ["no_channel", "no_text", "failed_channel", "silent_channel"] {
        let slot = WorktreeSlot::new().await;
        slot.leave_unpushed_and_uncommitted_work();
        let (attempt, stopped_receipt) = slot.unclaimed_attempt();
        slot.write_unclaimed_journal(attempt, stopped_receipt);
        let transcript = slot._dir.path().join("transcript");
        std::fs::create_dir(&transcript).unwrap();
        if mode != "no_text" {
            std::fs::write(
                transcript.join("session.jsonl"),
                "{\"type\":\"result\",\"result\":\"Final answer\"}\n",
            )
            .unwrap();
        }
        let root = slot._dir.path().join("comments");
        let channel = root.join(slot.id.to_string());
        std::fs::create_dir_all(&channel).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let server = if mode == "silent_channel" {
            let listener =
                std::os::unix::net::UnixListener::bind(channel.join(aq_agent_channel::SOCKET_NAME))
                    .unwrap();
            Some(std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let _ = wait.recv();
                drop(stream);
            }))
        } else {
            None
        };
        let journal = Journal::open(
            &slot.config.state_dir.join("journal"),
            slot.worker.node_id,
            slot.config.capacity.clone(),
        )
        .unwrap();
        let roots = salvage_roots(journal.state().result_history(slot.id).unwrap()).unwrap();
        let client = NativeClient::from_config(&slot.worker).unwrap();
        let retained = retain_unclaimed_after_restart(
            journal,
            slot.id,
            roots,
            slot.config.git_client(&slot.worker).unwrap(),
            &client,
        )
        .await
        .unwrap()
        .unwrap();
        let mut report = UnclaimedStopReport {
            outcome: aq_admission::transport::ProcessOutcome::Failed,
            retained,
            final_message: PostStatus::NoChannel,
        };
        // Returning while the silent channel still holds its stream is the bound.
        complete_report(
            &mut report,
            (mode != "no_channel").then_some(root),
            Some(transcript),
        )
        .await;
        if let Some(server) = server {
            release.send(()).unwrap();
            server.join().unwrap();
        }
        match mode {
            "no_channel" => assert_eq!(report.final_message, PostStatus::NoChannel),
            "no_text" => assert_eq!(report.final_message, PostStatus::NoFinalText),
            "failed_channel" => assert_eq!(report.final_message, PostStatus::ChannelFailed),
            _ => assert!(matches!(
                report.final_message,
                PostStatus::BudgetSpent | PostStatus::ChannelFailed
            )),
        }
        assert!(matches!(
            report.outcome,
            aq_admission::transport::ProcessOutcome::Failed
        ));
        let history = slot.history();
        assert!(
            history.claim.is_none()
                && history.report.is_none()
                && history.source.has_confirmed_retention()
        );
        assert_eq!(
            crate::native::runner::unconfirmed_retention_attempt(&slot.config, slot.worker.node_id)
                .unwrap(),
            None
        );
        slot.shutdown().await;
    }
}
