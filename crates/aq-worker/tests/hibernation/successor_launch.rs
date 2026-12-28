// Native successor launch boundary (`hibernation::successor`, used by
// `ClaudeDockerExecutor::execute`): worker-lifecycle/v1 lookup, attachment,
// receipt-addressed retained fetch and the BootstrapAck, all over HTTP. After
// the launch, the worker reads AQ's agent acknowledgment receipt and forwards
// it as the BootstrapAck (`successor::forward_acknowledgment`).
use aq_worker::hibernation::http::HttpRetention;
use aq_worker::hibernation::successor;

const SUCCESSOR_NODE: &str = "successor-node";

struct SuccessorAq {
    successor: Binding,
    offer: Digest,
    handoff: Option<Uuid>,
    wake: Packet,
    peer: ConformancePeer,
    issued: bool,
    retained: BTreeMap<Uuid, Vec<u8>>,
    lookups: usize,
    attaches: usize,
    fetches: usize,
    /// AQ's view of the handed-off continuation (a later generation is stale).
    continuation: ContinuationRef,
    /// The receipt AQ recorded for the agent's `/v1/agent/waits/ack`, if any.
    agent_ack: Option<ArtifactRef>,
    /// A receipt the read answers instead of the recorded one.
    served_ack: Option<ArtifactRef>,
    /// Reads of the acknowledgment receipt, and how many still answer 503.
    ack_reads: usize,
    failing_reads: usize,
    /// Every BootstrapAck posted on /packets, recorded or not.
    bootstrap_acks: Vec<(Uuid, Digest, BootstrapAck)>,
    /// Refuse the next BootstrapAck without recording it.
    refuse_next_ack: bool,
}
type SuccessorShared = std::sync::Arc<std::sync::Mutex<SuccessorAq>>;

fn successor_authenticated(headers: &axum::http::HeaderMap) -> bool {
    headers.get("x-aq-request").is_some_and(|v| v == "1")
        && headers
            .get("authorization")
            .is_some_and(|v| v == format!("Bearer {SUCCESSOR_NODE}").as_str())
}

fn successor_router(shared: SuccessorShared) -> axum::Router {
    use axum::{
        Json, Router,
        body::Bytes,
        extract::{Path, Query, State},
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::{get, post},
    };
    async fn lookup(
        State(shared): State<SuccessorShared>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Result<Json<Value>, StatusCode> {
        if !successor_authenticated(&headers) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let mut aq = shared.lock().unwrap();
        aq.lookups += 1;
        let expected = serde_json::json!({
            "successor": aq.successor,
            "fresh_offer_digest": aq.offer,
        });
        if body != expected {
            return Err(StatusCode::CONFLICT);
        }
        Ok(Json(serde_json::json!({ "continuation_id": aq.handoff })))
    }
    async fn attach(
        State(shared): State<SuccessorShared>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Result<Json<Packet>, StatusCode> {
        if !successor_authenticated(&headers) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let mut aq = shared.lock().unwrap();
        aq.attaches += 1;
        let expected = serde_json::json!({
            "continuation_id": aq.handoff.ok_or(StatusCode::NOT_FOUND)?,
            "successor": aq.successor,
            "fresh_offer_digest": aq.offer,
        });
        if body != expected {
            return Err(StatusCode::CONFLICT);
        }
        if !aq.issued {
            let wake = aq.wake.clone();
            aq.peer.receive(&wake).unwrap();
            aq.issued = true;
        }
        Ok(Json(aq.wake.clone()))
    }
    async fn retained(
        State(shared): State<SuccessorShared>,
        Path(id): Path<Uuid>,
        headers: HeaderMap,
        Query(q): Query<BTreeMap<String, String>>,
    ) -> axum::response::Response {
        if !successor_authenticated(&headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let mut aq = shared.lock().unwrap();
        if q["attempt_id"] != aq.successor.attempt_id.to_string() {
            return StatusCode::FORBIDDEN.into_response();
        }
        aq.fetches += 1;
        let Some(bytes) = aq.retained.get(&id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let offset = q["offset"].parse::<usize>().unwrap();
        let end = (offset + q["limit"].parse::<usize>().unwrap()).min(bytes.len());
        (
            [
                ("content-type", "application/octet-stream".to_owned()),
                ("cache-control", "no-store".to_owned()),
                ("x-aq-artifact-bytes", bytes.len().to_string()),
                ("x-aq-artifact-offset", offset.to_string()),
            ],
            bytes[offset..end].to_vec(),
        )
            .into_response()
    }
    async fn packets(
        State(shared): State<SuccessorShared>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<Json<Receipt>, StatusCode> {
        if !successor_authenticated(&headers) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let packet = decode(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
        let mut aq = shared.lock().unwrap();
        if let Message::BootstrapAck(ack) = &packet.body.message {
            let posted = (
                packet.body.message_id,
                packet.body_digest.clone(),
                ack.clone(),
            );
            aq.bootstrap_acks.push(posted);
            if std::mem::take(&mut aq.refuse_next_ack) {
                return Err(StatusCode::CONFLICT);
            }
            // AQ records only an ack carrying the receipt it recorded.
            if aq.agent_ack.as_ref() != Some(&ack.acknowledgment_receipt) {
                return Err(StatusCode::CONFLICT);
            }
        }
        aq.peer
            .receive(&packet)
            .map(Json)
            .map_err(|_| StatusCode::CONFLICT)
    }
    // worker-lifecycle/v1 "Read the agent acknowledgment receipt".
    async fn acknowledgment(
        State(shared): State<SuccessorShared>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Result<Json<Value>, StatusCode> {
        if !successor_authenticated(&headers) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let mut aq = shared.lock().unwrap();
        aq.ack_reads += 1;
        if aq.failing_reads > 0 {
            aq.failing_reads -= 1;
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if body.as_object().map(|o| o.len()) != Some(2) {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let successor: Binding = serde_json::from_value(body["successor"].clone())
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        let continuation: ContinuationRef = serde_json::from_value(body["continuation"].clone())
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        if successor != aq.successor {
            return Err(StatusCode::FORBIDDEN);
        }
        if aq.handoff != Some(continuation.continuation_id) {
            return Err(StatusCode::NOT_FOUND);
        }
        if continuation != aq.continuation {
            return Err(StatusCode::CONFLICT);
        }
        let receipt = match (&aq.served_ack, aq.issued) {
            (Some(served), true) => Some(served.clone()),
            (None, true) => aq.agent_ack.clone(),
            (_, false) => None,
        };
        Ok(Json(serde_json::json!({ "acknowledgment_receipt": receipt })))
    }
    Router::new()
        .route(
            "/v1/worker/lifecycle/continuation/acknowledgment",
            post(acknowledgment),
        )
        .route("/v1/worker/lifecycle/continuation/lookup", post(lookup))
        .route("/v1/worker/lifecycle/continuation", post(attach))
        .route("/v1/execution/artifacts/retained/{receipt_id}", get(retained))
        .route("/v1/worker/lifecycle/packets", post(packets))
        .with_state(shared)
}

struct SuccessorFixture {
    rt: tokio::runtime::Runtime,
    shared: SuccessorShared,
    base: String,
    attachment: ContinuationAttachment,
    state: tempfile::TempDir,
}
impl SuccessorFixture {
    /// Node A parks; AQ hands its claim to `successor()` when `handoff`.
    fn new(handoff: bool) -> Self {
        let a = node();
        dirty_workspace(&a.layout);
        let (parked, retention, _aq, _ports) = hibernate(&a);
        drop(a);
        let wake = continuation_packet(&parked);
        let attachment = attachment_of(&wake);
        let retained = retention
            .committed
            .values()
            .chain(retention.agent.values())
            .map(|(receipt, bytes)| (receipt.receipt_id, bytes.clone()))
            .collect();
        let shared: SuccessorShared = std::sync::Arc::new(std::sync::Mutex::new(SuccessorAq {
            successor: successor(),
            offer: attachment.fresh_offer_digest.clone(),
            handoff: handoff.then_some(attachment.continuation.continuation_id),
            wake,
            peer: ConformancePeer::new(successor(), caps()).unwrap(),
            issued: false,
            retained,
            lookups: 0,
            attaches: 0,
            fetches: 0,
            continuation: attachment.continuation.clone(),
            agent_ack: None,
            served_ack: None,
            ack_reads: 0,
            failing_reads: 0,
            bootstrap_acks: Vec::new(),
            refuse_next_ack: false,
        }));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = successor_router(shared.clone());
        rt.spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            rt,
            shared,
            base,
            attachment,
            state: tempfile::tempdir().unwrap(),
        }
    }

    fn dir(&self) -> PathBuf {
        self.state.path().join("continuation").join("successor")
    }

    /// What the Claude docker-local executor runs before its launch boundary,
    /// with the production retention adapter.
    fn before_launch(&self, offer: &Digest) -> Result<Option<Woken>> {
        let client =
            aq_worker::hibernation::http::LifecycleClient::new(&self.base, SUCCESSOR_NODE, None)
                .unwrap();
        let base = self.base.clone();
        self.rt.block_on(successor::before_launch(
            &client,
            &successor(),
            offer,
            self.dir(),
            move || {
                let worker = aq_worker::config::WorkerConfig {
                    server_url: base.clone(),
                    node_id: Uuid::from_u128(0x9),
                    credential: SUCCESSOR_NODE.into(),
                    cf_client_id: None,
                    cf_client_secret: None,
                };
                Ok(HttpRetention::new(
                    HttpLifecycleApi::new(&base, SUCCESSOR_NODE)?,
                    aq_worker::artifact_client::ArtifactClient::from_config(&worker)?,
                    successor(),
                ))
            },
        ))
    }

    fn client(&self) -> aq_worker::hibernation::http::LifecycleClient {
        aq_worker::hibernation::http::LifecycleClient::new(&self.base, SUCCESSOR_NODE, None)
            .unwrap()
    }

    /// What the executor runs beside the launched session, polling quickly.
    fn forward(&self, grant: &Binding) -> Result<Option<OperationsGate>> {
        self.rt.block_on(successor::forward_acknowledgment_every(
            &self.client(),
            grant,
            self.dir(),
            std::time::Duration::from_millis(5),
        ))
    }

    fn gate(&self) -> OperationsGate {
        ContinuationBootstrap::new(self.dir(), successor(), successor::layout(&self.dir()))
            .gate()
            .unwrap()
    }

    /// Reads and posted BootstrapAcks so far.
    fn acks(&self) -> (usize, Vec<(Uuid, Digest)>) {
        let aq = self.shared.lock().unwrap();
        let posted = aq.bootstrap_acks.iter();
        (
            aq.ack_reads,
            posted.map(|(id, digest, _)| (*id, digest.clone())).collect(),
        )
    }

    fn counts(&self) -> (usize, usize, usize) {
        let aq = self.shared.lock().unwrap();
        (aq.lookups, aq.attaches, aq.fetches)
    }
}

#[test]
fn successor_launch_discovers_attaches_hydrates_then_acknowledges() {
    let fixture = SuccessorFixture::new(true);
    let offer = fixture.attachment.fresh_offer_digest.clone();
    let woken = fixture
        .before_launch(&offer)
        .unwrap()
        .expect("a handed-off successor continues");
    // Lookup, then attachment, then both retained artifacts, before launch.
    assert_eq!(fixture.counts(), (1, 1, 2));
    let layout = successor::layout(&fixture.dir());
    assert_eq!(
        std::fs::read_to_string(layout.workspace().join("untracked.txt")).unwrap(),
        "new work\n"
    );
    let bootstrap: Value = serde_json::from_slice(
        &std::fs::read(layout.work_root.join(BOOTSTRAP_FILE)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        bootstrap["admission_id"],
        serde_json::json!(fixture.attachment.admission_id)
    );
    assert_eq!(woken.gate, OperationsGate::AwaitingBootstrapAck);

    // The launch is journaled once: a replayed boundary rehydrates nothing.
    let again = fixture.before_launch(&offer).unwrap().unwrap();
    assert_eq!(again.attachment_digest, woken.attachment_digest);
    assert_eq!(fixture.counts(), (2, 2, 2));

    // The session's acknowledgment opens operations only on AQ's receipt.
    let mut aq = HttpLifecycleApi::new(&fixture.base, SUCCESSOR_NODE).unwrap();
    let mut boot =
        ContinuationBootstrap::new(fixture.dir(), successor(), successor::layout(&fixture.dir()));
    assert_eq!(boot.gate().unwrap(), OperationsGate::AwaitingBootstrapAck);
    let ack = ack_for(&woken, &fixture.attachment);
    fixture.shared.lock().unwrap().agent_ack = Some(ack.acknowledgment_receipt.clone());
    let gate = boot
        .acknowledge(&ack, &mut aq)
        .unwrap();
    assert_eq!(gate, OperationsGate::Open);
    assert!(fixture.shared.lock().unwrap().peer.bootstrap_acknowledged());
}

#[test]
fn ordinary_admitted_launch_has_no_continuation() {
    let fixture = SuccessorFixture::new(false);
    let offer = fixture.attachment.fresh_offer_digest.clone();
    assert!(fixture.before_launch(&offer).unwrap().is_none());
    assert_eq!(fixture.counts(), (1, 0, 0));
    assert!(!fixture.dir().exists(), "no continuation state is created");
    // Nothing to forward: no receipt read, no BootstrapAck, still no state.
    assert_eq!(fixture.forward(&successor()).unwrap(), None);
    assert_eq!(fixture.acks(), (0, vec![]));
    assert!(!fixture.dir().exists());
}

#[test]
fn successor_launch_refuses_when_discovery_or_hydration_fails() {
    // Discovery: AQ refuses the lookup (another offer digest), so no attach.
    let fixture = SuccessorFixture::new(true);
    let err = fixture
        .before_launch(&Digest::of(b"another offer"))
        .unwrap_err();
    assert!(format!("{err:#}").contains("launch refused"), "{err:#}");
    assert_eq!(
        err.downcast_ref::<LifecycleStatus>().map(|s| s.0.as_u16()),
        Some(409)
    );
    assert_eq!(fixture.counts(), (1, 0, 0));
    assert!(!fixture.dir().exists());

    // Hydration: the retained source no longer matches its receipt.
    let source = fixture
        .attachment
        .retained
        .iter()
        .find(|r| r.role == ArtifactRole::Source)
        .unwrap()
        .receipt_id;
    fixture
        .shared
        .lock()
        .unwrap()
        .retained
        .get_mut(&source)
        .unwrap()[0] ^= 0xff;
    let offer = fixture.attachment.fresh_offer_digest.clone();
    let err = fixture.before_launch(&offer).unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("continuation bootstrap failed; launch refused")
            && text.contains("digest mismatch"),
        "{text}"
    );
    let layout = successor::layout(&fixture.dir());
    assert!(!layout.work_root.join(BOOTSTRAP_FILE).exists());
    assert!(!layout.workspace().exists());
    assert_eq!(
        ContinuationBootstrap::new(fixture.dir(), successor(), layout)
            .gate()
            .unwrap(),
        OperationsGate::AwaitingBootstrapAck
    );
}

/// A fresh checkout of the retained commit, as the worker prepares one for the
/// successor grant: the predecessor's committed state only, clean.
fn fresh_checkout(retained: &Path, into: &Path) -> String {
    let out = Command::new("git")
        .args(["clone", "-q"])
        .arg(retained)
        .arg(into)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    git(into, &["rev-parse", "HEAD"]).trim().to_owned()
}

fn worktree_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    all_files(root)
        .into_iter()
        .filter_map(|path| {
            let rel = path.strip_prefix(root).unwrap().to_str().unwrap().to_owned();
            (!rel.starts_with(".git/")).then(|| (rel, std::fs::read(&path).unwrap()))
        })
        .collect()
}

/// Names in `git ls-tree` of the checkout's HEAD.
fn committed_paths(checkout: &Path) -> BTreeSet<String> {
    git(checkout, &["ls-tree", "-r", "--name-only", "HEAD"])
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn successor_launch_installs_hydrated_source_as_the_prepared_workspace() {
    let fixture = SuccessorFixture::new(true);
    let offer = fixture.attachment.fresh_offer_digest.clone();
    fixture.before_launch(&offer).unwrap().unwrap();
    let layout = successor::layout(&fixture.dir());
    let checkout = fixture.state.path().join("worktree");
    let head = fresh_checkout(&layout.workspace(), &checkout);
    // The fresh checkout is the predecessor's committed state only.
    assert_eq!(
        std::fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
        "committed\n"
    );
    assert!(!checkout.join("untracked.txt").exists());
    // A retained source from an earlier in-workspace install holds stale
    // instructions of its own: they are never installed.
    let stale = layout.workspace().join(BOOTSTRAP_FILE);
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, b"stale instructions").unwrap();
    let directory = std::fs::metadata(&checkout).unwrap();
    let attempt = fixture.attachment.successor.attempt_id;
    let instructions = std::fs::read(layout.work_root.join(BOOTSTRAP_FILE)).unwrap();

    successor::install(&fixture.dir(), &checkout, attempt, Path::new("git")).unwrap();
    let files = worktree_files(&checkout);
    assert_eq!(files["tracked.txt"], b"committed\ndirty edit\n");
    assert_eq!(files["untracked.txt"], b"new work\n");
    // The bootstrap instructions are beside the checkout, never in it.
    assert!(!checkout.join("aq-continuation").exists(), "{:?}", files.keys());
    assert!(!files.keys().any(|path| path.contains("aq-continuation")));
    let input = successor::bootstrap_input(&checkout, attempt);
    assert!(!input.starts_with(&checkout), "{}", input.display());
    assert_eq!(std::fs::read(&input).unwrap(), instructions);
    // The pane driver uploads exactly them to the documented sandbox path.
    assert_eq!(
        successor::SANDBOX_BOOTSTRAP_FILE,
        "/aq/in/continuation/bootstrap.json"
    );
    let entries = successor::bootstrap_input_entries(&checkout, attempt).unwrap();
    let uploaded: Vec<_> = entries.iter().map(|entry| entry.path().to_owned()).collect();
    assert_eq!(uploaded, ["continuation", "continuation/bootstrap.json"]);
    assert!(matches!(
        &entries[1],
        aq_sandbox_archive::tar::TreeEntry::File { data, .. } if *data == instructions
    ));
    // Another attempt beside the same checkout gets none.
    assert!(
        successor::bootstrap_input_entries(&checkout, Uuid::new_v4())
            .unwrap()
            .is_empty()
    );
    // Same checkout, same HEAD; the retained work stays uncommitted on it.
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&checkout).unwrap().ino(), directory.ino());
    assert_eq!(git(&checkout, &["rev-parse", "HEAD"]).trim(), head);
    let status = git(&checkout, &["status", "--porcelain", "--untracked-files=all"]);
    assert_eq!(
        status.lines().collect::<BTreeSet<_>>(),
        BTreeSet::from([" M tracked.txt", "?? untracked.txt"]),
        "{status}"
    );
    // A replayed launch boundary installs the same tree again.
    successor::install(&fixture.dir(), &checkout, attempt, Path::new("git")).unwrap();
    assert_eq!(worktree_files(&checkout), files);
    // A whole-tree add and commit of the session's workspace never carries them.
    std::fs::write(checkout.join("session.txt"), "session edit\n").unwrap();
    git(&checkout, &["add", "-A"]);
    git(&checkout, &["commit", "-q", "-m", "whole tree"]);
    assert_eq!(
        committed_paths(&checkout),
        BTreeSet::from(["session.txt", "tracked.txt", "untracked.txt"].map(String::from))
    );
}

#[test]
fn successor_launch_refuses_a_retained_commit_off_the_granted_head() {
    let fixture = SuccessorFixture::new(true);
    let offer = fixture.attachment.fresh_offer_digest.clone();
    fixture.before_launch(&offer).unwrap().unwrap();
    let layout = successor::layout(&fixture.dir());
    let attempt = fixture.attachment.successor.attempt_id;
    // The grant's branch moved on: its head is not the retained commit.
    let checkout = fixture.state.path().join("worktree");
    fresh_checkout(&layout.workspace(), &checkout);
    std::fs::write(checkout.join("other.txt"), "another writer\n").unwrap();
    git(&checkout, &["add", "other.txt"]);
    git(&checkout, &["commit", "-q", "-m", "other"]);
    let before = worktree_files(&checkout);

    let err = successor::install(&fixture.dir(), &checkout, attempt, Path::new("git"))
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("is not the granted checkout head") && text.contains("launch refused"),
        "{text}"
    );
    // Nothing was written: no retained work, no bootstrap instructions.
    assert_eq!(worktree_files(&checkout), before);
    assert!(!checkout.join(BOOTSTRAP_FILE).exists());
    assert!(!successor::bootstrap_input(&checkout, attempt).exists());
    assert!(
        successor::bootstrap_input_entries(&checkout, attempt)
            .unwrap()
            .is_empty()
    );

    // A prepared workspace that is not a Git checkout is refused the same way.
    let plain = fixture.state.path().join("plain");
    std::fs::create_dir(&plain).unwrap();
    let err = successor::install(&fixture.dir(), &plain, attempt, Path::new("git")).unwrap_err();
    assert!(format!("{err:#}").contains("not a Git checkout"), "{err:#}");
    assert!(std::fs::read_dir(&plain).unwrap().next().is_none());
    assert!(!successor::bootstrap_input(&plain, attempt).exists());
}

#[test]
fn successor_launch_refuses_an_installed_tree_that_differs_from_the_hydrated_one() {
    let fixture = SuccessorFixture::new(true);
    let offer = fixture.attachment.fresh_offer_digest.clone();
    fixture.before_launch(&offer).unwrap().unwrap();
    let layout = successor::layout(&fixture.dir());
    let attempt = fixture.attachment.successor.attempt_id;
    let checkout = fixture.state.path().join("worktree");
    fresh_checkout(&layout.workspace(), &checkout);
    // The checkout ignores `escape`, so the tree application leaves the
    // retained source's link out of the workspace instead of following it.
    std::fs::write(checkout.join(".git/info/exclude"), "escape\n").unwrap();
    std::os::unix::fs::symlink("/etc", layout.workspace().join("escape")).unwrap();

    let err = successor::install(&fixture.dir(), &checkout, attempt, Path::new("git"))
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("differs from the hydrated retained source"),
        "{err:#}"
    );
    assert!(!successor::bootstrap_input(&checkout, attempt).exists());
}

/// The receipt AQ answers in aq-server's worker-lifecycle/v1 fixtures
/// (`continuation_acknowledgment`, copied from c4076798).
fn recorded_agent_ack() -> ArtifactRef {
    let fixtures: Value =
        serde_json::from_str(include_str!("server_lifecycle_fixtures.json")).unwrap();
    serde_json::from_value(fixtures["continuation_acknowledgment"]["acknowledgment_receipt"].clone())
        .unwrap()
}

fn refusal(error: &anyhow::Error) -> Option<u16> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<LifecycleStatus>())
        .map(|status| status.0.as_u16())
}

#[test]
fn successor_launch_forwards_the_agent_acknowledgment_receipt_and_opens_the_gate() {
    let fixture = SuccessorFixture::new(true);
    let offer = fixture.attachment.fresh_offer_digest.clone();
    let woken = fixture.before_launch(&offer).unwrap().unwrap();
    assert_eq!(fixture.gate(), OperationsGate::AwaitingBootstrapAck);
    fixture.shared.lock().unwrap().failing_reads = 1;

    // Beside the running session: the read answers 503, then null until the
    // agent acknowledges AQ directly; nothing is sent meanwhile.
    let (client, dir) = (fixture.client(), fixture.dir());
    let forwarding = fixture.rt.spawn(async move {
        successor::forward_acknowledgment_every(
            &client,
            &successor(),
            dir,
            std::time::Duration::from_millis(5),
        )
        .await
    });
    while fixture.acks().0 < 3 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(fixture.acks().1.is_empty());
    assert_eq!(fixture.gate(), OperationsGate::AwaitingBootstrapAck);
    // The agent's /v1/agent/waits/ack: AQ records its receipt.
    fixture.shared.lock().unwrap().agent_ack = Some(recorded_agent_ack());
    let gate = fixture.rt.block_on(forwarding).unwrap().unwrap();
    assert_eq!(gate, Some(OperationsGate::Open));

    // Exactly one BootstrapAck, under the journaled message id, carrying the
    // receipt unchanged for exactly the journaled attachment.
    let (reads, posted) = fixture.acks();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].0, woken.ack_message_id);
    let mut expected = ack_for(&woken, &fixture.attachment);
    expected.acknowledgment_receipt = recorded_agent_ack();
    assert_eq!(fixture.shared.lock().unwrap().bootstrap_acks[0].2, expected);
    assert!(fixture.shared.lock().unwrap().peer.bootstrap_acknowledged());
    assert_eq!(fixture.gate(), OperationsGate::Open);

    // Forwarding again (a later start) is open from the journal alone.
    assert_eq!(
        fixture.forward(&successor()).unwrap(),
        Some(OperationsGate::Open)
    );
    assert_eq!(fixture.acks(), (reads, posted));
}

#[test]
fn successor_gate_stays_closed_for_a_stale_or_foreign_receipt() {
    type Change = fn(&mut SuccessorAq, &ContinuationAttachment);
    let cases: [(&str, Change, Option<u16>, usize); 4] = [
        // AQ moved the continuation to a later generation: 409, no receipt.
        (
            "stale continuation",
            |aq, _| aq.continuation.generation += 1,
            Some(409),
            0,
        ),
        // AQ's authority binding is another one than the journaled grant: 403.
        (
            "foreign successor binding",
            |aq, _| aq.successor.attempt_generation += 1,
            Some(403),
            0,
        ),
        // AQ attached another attachment: the ack's attachment digest is stale.
        (
            "wrong attachment digest",
            |aq, attachment| {
                let mut other = attachment.clone();
                other.fresh_offer_digest = Digest::of(b"another attachment");
                let other = Packet::seal(
                    Uuid::from_u128(0x77),
                    Message::Continuation(Box::new(other)),
                )
                .unwrap();
                aq.peer.receive(&other).unwrap();
                aq.issued = true;
            },
            Some(409),
            1,
        ),
        // The read answers a receipt AQ never recorded for this attachment.
        (
            "foreign receipt",
            |aq, _| aq.served_ack = Some(artifact("foreign-agent-ack")),
            Some(409),
            1,
        ),
    ];
    for (case, change, status, sent) in cases {
        let fixture = SuccessorFixture::new(true);
        let offer = fixture.attachment.fresh_offer_digest.clone();
        {
            let mut aq = fixture.shared.lock().unwrap();
            aq.agent_ack = Some(recorded_agent_ack());
            if case == "wrong attachment digest" {
                change(&mut aq, &fixture.attachment);
            }
        }
        fixture.before_launch(&offer).unwrap().unwrap();
        if case != "wrong attachment digest" {
            change(&mut fixture.shared.lock().unwrap(), &fixture.attachment);
        }
        let err = fixture.forward(&successor()).unwrap_err();
        assert_eq!(refusal(&err), status, "{case}: {err:#}");
        assert!(format!("{err:#}").contains("operations stay closed"), "{case}: {err:#}");
        assert_eq!(fixture.acks().1.len(), sent, "{case}");
        assert_eq!(fixture.gate(), OperationsGate::AwaitingBootstrapAck, "{case}");
        assert!(
            !fixture.shared.lock().unwrap().peer.bootstrap_acknowledged(),
            "{case}"
        );
    }

    // A grant other than the journaled successor reads and sends nothing.
    let fixture = SuccessorFixture::new(true);
    let offer = fixture.attachment.fresh_offer_digest.clone();
    fixture.shared.lock().unwrap().agent_ack = Some(recorded_agent_ack());
    fixture.before_launch(&offer).unwrap().unwrap();
    let err = fixture.forward(&predecessor()).unwrap_err();
    assert!(format!("{err:#}").contains("another grant"), "{err:#}");
    assert_eq!(fixture.acks(), (0, vec![]));
    assert_eq!(fixture.gate(), OperationsGate::AwaitingBootstrapAck);
}

#[test]
fn successor_restart_after_the_journaled_ack_sends_no_different_ack() {
    let fixture = SuccessorFixture::new(true);
    let offer = fixture.attachment.fresh_offer_digest.clone();
    let woken = fixture.before_launch(&offer).unwrap().unwrap();
    {
        let mut aq = fixture.shared.lock().unwrap();
        aq.agent_ack = Some(recorded_agent_ack());
        aq.refuse_next_ack = true;
    }
    // The ack is journaled and posted, but not recorded: the worker stops here.
    fixture.forward(&successor()).unwrap_err();
    let (reads, posted) = fixture.acks();
    assert_eq!((reads, posted.len()), (1, 1));
    assert_eq!(fixture.gate(), OperationsGate::AwaitingBootstrapAck);

    // After the restart a read would answer another receipt; the worker resends
    // the journaled ack instead, without reading again.
    fixture.shared.lock().unwrap().served_ack = Some(artifact("later-agent-ack"));
    assert_eq!(
        fixture.forward(&successor()).unwrap(),
        Some(OperationsGate::Open)
    );
    let (after, resent) = fixture.acks();
    assert_eq!(after, reads, "no new receipt read after the restart");
    assert_eq!(resent, vec![posted[0].clone(), posted[0].clone()]);
    assert_eq!(resent[0].0, woken.ack_message_id);
    assert!(fixture.shared.lock().unwrap().peer.bootstrap_acknowledged());
    assert_eq!(fixture.gate(), OperationsGate::Open);
}
