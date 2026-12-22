//! `aq environment try` (aq-server spec 0017 §6.2): the node pushes the
//! agent's workspace and the channel forwards the pushed commit.
use super::*;
use crate::{CheckpointError, TRY_PATH};

/// `(method, path, body)` of each request the stub saw.
type Forwarded = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;

async fn recorder() -> (String, Forwarded) {
    let seen: Forwarded = Arc::default();
    let log = seen.clone();
    let app = Router::new().fallback(move |method: axum::http::Method, uri: Uri, body: Bytes| {
        let log = log.clone();
        async move {
            log.lock()
                .unwrap()
                .push((method.to_string(), uri.path().into(), body.to_vec()));
            Json(serde_json::json!({"job_id": Uuid::from_u128(1)}))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, seen)
}

async fn open(origin: &str, root: &std::path::Path) -> AgentChannel {
    AgentChannel::open(
        config(root, origin, now() + 600_000),
        scripted(600_000, u64::MAX),
    )
    .await
    .unwrap()
}

async fn send(socket: &std::path::Path, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: aq\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    let status = text[9..12].parse().unwrap();
    (status, text.split_once("\r\n\r\n").unwrap().1.to_owned())
}

const PUSHED: &str = "0123456789abcdef0123456789abcdef01234567";

/// A checkpoint that answers `outcome` and counts its calls.
fn fake(outcome: Result<&'static str, CheckpointError>) -> (crate::Checkpoint, Arc<AtomicU64>) {
    let calls = Arc::new(AtomicU64::new(0));
    let counted = calls.clone();
    let checkpoint: crate::Checkpoint = Arc::new(move |_guard, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        let outcome = outcome.clone().map(str::to_owned);
        Box::pin(async move { outcome })
    });
    (checkpoint, calls)
}

fn json(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).unwrap()
}

#[test]
fn try_pushes_the_workspace_and_forwards_the_pushed_commit() {
    use aq_node_git::test_support::{self as git, Central};
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = Arc::new(git::config(state.path()).node(git::remote(&central)));
    let (attempt, path) = (Uuid::from_u128(7), git::at(state.path(), 7));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let grant = central.grant("e1", None);
        node.start(attempt, path.clone(), grant).await.unwrap();
        let (origin, seen) = recorder().await;
        let root = tempfile::tempdir().unwrap();
        let channel = open(&origin, root.path()).await;
        let checkpoint: crate::Checkpoint = Arc::new(move |guard, _| {
            let (node, path) = (node.clone(), path.clone());
            Box::pin(async move {
                let live =
                    |tree: &std::path::Path| Ok(std::fs::write(tree.join("b.txt"), "live\n")?);
                let pushed = node.checkpoint(path, None, None, live, guard);
                pushed.await.map_err(|_| CheckpointError::PushFailed)
            })
        });
        channel.set_checkpoint(checkpoint);

        let body = r#"{"api_version":1,"name":"rust","run":"cargo test"}"#;
        let (status, answer) = send(&channel.socket_path(), "POST", TRY_PATH, body).await;
        assert_eq!(status, 200, "{answer}");
        let forwarded = seen.lock().unwrap().clone();
        let [(method, at, sent)] = &forwarded[..] else {
            panic!("{forwarded:?}")
        };
        assert_eq!((method.as_str(), at.as_str()), ("POST", TRY_PATH));
        let sent = json(sent);
        let commit = sent["commit"].as_str().unwrap();
        let try_ref = format!("refs/heads/aq-try/{attempt}");
        assert_eq!(central.head(&try_ref).as_deref(), Some(commit));
        let file = format!("{commit}:b.txt");
        assert_eq!(git::git(&central.remote(), &["show", &file]), "live");
        assert_eq!(
            sent,
            serde_json::json!({"api_version":1,"name":"rust","run":"cargo test","commit":commit})
        );
        assert_eq!(central.head("refs/heads/aq/e1"), None, "never the task ref");
    });
}

#[tokio::test]
async fn an_agent_supplied_commit_is_overwritten() {
    let (origin, seen) = recorder().await;
    let root = tempfile::tempdir().unwrap();
    let channel = open(&origin, root.path()).await;
    let socket = channel.socket_path();
    let agent = format!(
        r#"{{"api_version":1,"name":"rust","commit":"{}"}}"#,
        "f".repeat(40)
    );
    // Without a checkpoint the agent's value is dropped: the server answers
    // `workspace_not_pushed`.
    assert_eq!(send(&socket, "POST", TRY_PATH, &agent).await.0, 200);
    let (checkpoint, calls) = fake(Ok(PUSHED));
    channel.set_checkpoint(checkpoint);
    assert_eq!(send(&socket, "POST", TRY_PATH, &agent).await.0, 200);
    let bodies: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, b)| json(b))
        .collect();
    assert_eq!(
        bodies,
        [
            serde_json::json!({"api_version":1,"name":"rust"}),
            serde_json::json!({"api_version":1,"name":"rust","commit":PUSHED}),
        ]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_managed_recording_cannot_attest_an_environment_try() {
    let (origin, seen) = recorder().await;
    let root = tempfile::tempdir().unwrap();
    let channel = open(&origin, root.path()).await;
    let socket = channel.socket_path();
    let (checkpoint, calls) = fake(Ok(PUSHED));
    channel.set_recorder(checkpoint);
    assert_eq!(
        send(
            &socket,
            "POST",
            crate::COMMIT_PATH,
            r#"{"message":"no authority","merge":"main"}"#
        )
        .await
        .0,
        403
    );
    let (status, answer) = send(&socket, "POST", crate::COMMIT_PATH, r#"{"message":"red"}"#).await;
    assert_eq!(status, 200);
    assert_eq!(json(answer.as_bytes())["commit"], PUSHED);
    assert!(seen.lock().unwrap().is_empty());
    let attempt = format!(r#"{{"api_version":1,"name":"rust","commit":"{PUSHED}"}}"#);
    assert_eq!(send(&socket, "POST", TRY_PATH, &attempt).await.0, 200);
    assert_eq!(
        json(&seen.lock().unwrap()[0].2),
        serde_json::json!({"api_version":1,"name":"rust"})
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_failed_checkpoint_push_is_reported_and_not_forwarded() {
    let (origin, seen) = recorder().await;
    let root = tempfile::tempdir().unwrap();
    let channel = open(&origin, root.path()).await;
    let socket = channel.socket_path();
    let body = r#"{"api_version":1,"name":"rust"}"#;
    for (outcome, status, code) in [
        (
            Err(CheckpointError::PushFailed),
            502,
            "checkpoint_push_failed",
        ),
        (Err(CheckpointError::Refused), 422, "checkpoint_refused"),
        // A checkpoint answer that is not a full object id is never forwarded.
        (Ok("HEAD"), 502, "checkpoint_push_failed"),
    ] {
        channel.set_checkpoint(fake(outcome).0);
        let (got, answer) = send(&socket, "POST", TRY_PATH, body).await;
        assert_eq!(got, status, "{answer}");
        let refusal = json(answer.as_bytes());
        assert_eq!(
            (refusal["code"].as_str(), refusal["effect"].as_str()),
            (Some(code), Some("not_applied"))
        );
        let message = refusal["message"].as_str().unwrap();
        assert!(
            !message.contains(&origin) && !message.contains("aqa_"),
            "{message}"
        );
    }
    // A body that is not a JSON object is refused before any push.
    let (checkpoint, calls) = fake(Ok(PUSHED));
    channel.set_checkpoint(checkpoint);
    assert_eq!(send(&socket, "POST", TRY_PATH, "[1]").await.0, 400);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(seen.lock().unwrap().is_empty(), "nothing was forwarded");
}

#[tokio::test]
async fn other_agent_routes_are_forwarded_unchanged() {
    let (origin, seen) = recorder().await;
    let root = tempfile::tempdir().unwrap();
    let channel = open(&origin, root.path()).await;
    let socket = channel.socket_path();
    let (checkpoint, calls) = fake(Ok(PUSHED));
    channel.set_checkpoint(checkpoint);
    let surface = r#"{"params":{"name":"rust","commit":"agent"}}"#;
    let job = format!("{TRY_PATH}/{}", Uuid::from_u128(1));
    for (method, path, body) in [
        ("POST", "/api/v1/commands/environment.try", surface),
        ("GET", job.as_str(), ""),
        ("POST", "/v1/agent/context", r#"{"commit":"agent"}"#),
    ] {
        assert_eq!(send(&socket, method, path, body).await.0, 200, "{path}");
    }
    let seen = seen.lock().unwrap().clone();
    let bodies: Vec<_> = seen
        .iter()
        .map(|(m, p, b)| (m.as_str(), p.as_str(), b.as_slice()))
        .collect();
    assert_eq!(
        bodies,
        [
            (
                "POST",
                "/api/v1/commands/environment.try",
                surface.as_bytes()
            ),
            ("GET", job.as_str(), &b""[..]),
            ("POST", "/v1/agent/context", &br#"{"commit":"agent"}"#[..]),
        ]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// One snapshot per attempt: a try while another still holds the guard is
/// refused before its checkpoint runs (no Docker read), and the first one
/// completes. The guard ends with the work, not with the waiting request.
#[tokio::test]
async fn a_second_concurrent_try_is_refused_and_the_first_completes() {
    let (origin, seen) = recorder().await;
    let root = tempfile::tempdir().unwrap();
    let channel = open(&origin, root.path()).await;
    let socket = channel.socket_path();
    let (calls, release) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (counted, waited) = (calls.clone(), release.clone());
    channel.set_checkpoint(Arc::new(move |guard, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        let waited = waited.clone();
        Box::pin(async move {
            waited.notified().await;
            drop(guard);
            Ok(PUSHED.to_owned())
        })
    }));
    let body = r#"{"api_version":1,"name":"rust"}"#;
    let first = tokio::spawn({
        let socket = socket.clone();
        async move { send(&socket, "POST", TRY_PATH, body).await }
    });
    while calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (status, answer) = send(&socket, "POST", TRY_PATH, body).await;
    assert_eq!(status, 502, "{answer}");
    let refusal = json(answer.as_bytes());
    assert_eq!(refusal["code"], "checkpoint_push_failed");
    assert!(
        refusal["message"]
            .as_str()
            .unwrap()
            .contains("already in progress")
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the second try did no work"
    );
    release.notify_one();
    assert_eq!(first.await.unwrap().0, 200);
    let bodies: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, b)| json(b))
        .collect();
    assert_eq!(
        bodies,
        [serde_json::json!({"api_version":1,"name":"rust","commit":PUSHED})]
    );
    // The guard is free again once the first try's work ended.
    let next = tokio::spawn(async move { send(&socket, "POST", TRY_PATH, body).await });
    while calls.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    release.notify_one();
    assert_eq!(next.await.unwrap().0, 200);
}

#[tokio::test]
async fn an_encoded_environments_path_is_refused() {
    let (origin, seen) = recorder().await;
    let root = tempfile::tempdir().unwrap();
    let channel = open(&origin, root.path()).await;
    let socket = channel.socket_path();
    let (checkpoint, calls) = fake(Ok(PUSHED));
    channel.set_checkpoint(checkpoint);
    let agent = r#"{"api_version":1,"name":"rust","commit":"agent"}"#;
    for (method, path) in [
        ("POST", "/v1/agent/environments/tr%79"),
        ("POST", "/v1/agent/environments/%74ry"),
        ("GET", "/v1/agent/environments/try/%31"),
    ] {
        let (status, answer) = send(&socket, method, path, agent).await;
        assert_eq!(status, 403, "{path}: {answer}");
        assert_eq!(json(answer.as_bytes())["code"], "channel_refused");
    }
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// Runs the fixture's regression test in `dir`: its exit status and stderr.
fn run_test(dir: &std::path::Path) -> (bool, String) {
    let out = std::process::Command::new("sh")
        .arg("test.sh")
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8(out.stderr).unwrap())
}

/// A test-first attempt through the channel's commit route: the base has a
/// bug, the agent records the regression test alone (failing), then fixes the
/// bug and its turn ends with that edit outstanding. The delivered task ref is
/// the passing revision, the recorded failing one its parent and the base its
/// grandparent; both outcomes rerun from a fresh clone of central aq-git.
/// Repeating the record and the publication changes nothing.
#[test]
fn a_recorded_failing_test_is_published_as_the_parent_of_the_passing_result() {
    use aq_node_git::test_support::{self as git, Central};
    let central = Central::start();
    let main = central.head("refs/heads/main").unwrap();
    let buggy = "add() { echo $(($1 - $2)); }\n";
    let base = central.commit("refs/heads/main", &main, "calc.sh", buggy);
    let test = ". ./calc.sh\ngot=$(add 2 3)\n[ \"$got\" = 5 ] || { echo \"add 2 3: expected 5, got $got\" >&2; exit 1; }\n";
    let fixed = "add() { echo $(($1 + $2)); }\n";
    let state = tempfile::tempdir().unwrap();
    let node = Arc::new(git::config(state.path()).node(git::remote(&central)));
    let (attempt, path) = (Uuid::from_u128(8), git::at(state.path(), 8));
    // The sandbox's live /aq/work, as the snapshot reads it.
    let live: Arc<Mutex<Vec<(&str, &str)>>> = Arc::new(Mutex::new(vec![("calc.sh", buggy)]));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (recorded, delivered) = runtime.block_on(async {
        let grant = central.grant("r1", None);
        assert_eq!(grant.base, base);
        node.start(attempt, path.clone(), grant).await.unwrap();
        let (origin, seen) = recorder().await;
        let root = tempfile::tempdir().unwrap();
        let channel = open(&origin, root.path()).await;
        let (snapshot, held) = (node.clone(), live.clone());
        let worktree = path.clone();
        channel.set_checkpoint(Arc::new(move |guard, record| {
            let (node, path) = (snapshot.clone(), worktree.clone());
            let files = held.lock().unwrap().clone();
            Box::pin(async move {
                let fill = move |tree: &std::path::Path| {
                    for (name, text) in files {
                        std::fs::write(tree.join(name), text)?;
                    }
                    Ok(())
                };
                let recorded = node.checkpoint(
                    path,
                    record.map(|r| (r.message, r.merge)),
                    None,
                    fill,
                    guard,
                );
                recorded.await.map_err(|_| CheckpointError::PushFailed)
            })
        }));
        let socket = channel.socket_path();
        live.lock().unwrap().push(("test.sh", test));
        let body = r#"{"message":"Add failing test for add"}"#;
        let (status, answer) = send(&socket, "POST", crate::COMMIT_PATH, body).await;
        assert_eq!(status, 200, "{answer}");
        let recorded = json(answer.as_bytes())["commit"]
            .as_str()
            .unwrap()
            .to_owned();
        // A repeat of the same tree records nothing new.
        let (status, again) = send(&socket, "POST", crate::COMMIT_PATH, body).await;
        assert_eq!(
            (status, json(again.as_bytes())["commit"].as_str()),
            (200, Some(recorded.as_str()))
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "aq-server never sees a recorded commit"
        );
        // The record answers before its push, which runs in the background.
        node.pushed(&path).await;
        assert_eq!(
            central.head("refs/heads/aq/r1").as_ref(),
            Some(&recorded),
            "a recorded commit reaches the task branch during the attempt"
        );
        assert_eq!(git::git(&path, &["rev-parse", "HEAD"]), recorded);

        // The fix stays an outstanding edit until the turn ends; the copy-back
        // writes the final tree into the worktree and the result is published.
        live.lock().unwrap()[0].1 = fixed;
        for (name, text) in live.lock().unwrap().iter() {
            std::fs::write(path.join(name), text).unwrap();
        }
        let finish = || node.finish_as(path.clone(), "AQ attempt 8".into(), None);
        let (_, aq_node_git::Pushed::Pushed { commit, .. }) = finish().await.unwrap() else {
            panic!("the push conflicted")
        };
        let (_, replayed) = finish().await.unwrap();
        assert_eq!(
            replayed,
            aq_node_git::Pushed::Pushed {
                task_ref: "refs/heads/aq/r1".into(),
                commit: commit.clone()
            },
            "a repeated publication is the same commit"
        );
        channel.stop().await.unwrap();
        (recorded, commit)
    });
    assert_eq!(central.head("refs/heads/aq/r1").as_ref(), Some(&delivered));
    let remote = central.remote();
    let at = |args: &[&str]| git::git(&remote, args);
    assert_eq!(at(&["rev-parse", &format!("{delivered}^")]), recorded);
    assert_eq!(at(&["rev-parse", &format!("{recorded}^")]), base);
    assert_eq!(
        at(&["log", "-1", "--format=%s", &recorded]),
        "Add failing test for add"
    );
    assert_eq!(at(&["diff", "--name-only", &base, &recorded]), "test.sh");
    assert_eq!(
        at(&["diff", "--name-only", &recorded, &delivered]),
        "calc.sh"
    );

    // Independent reruns from a fresh clone of the delivered history.
    let check = tempfile::tempdir().unwrap();
    let source = remote.to_str().unwrap();
    git::git(
        check.path(),
        &["clone", "--quiet", "--no-checkout", source, "c"],
    );
    let clone = check.path().join("c");
    git::git(&clone, &["fetch", "--quiet", "origin", "refs/heads/aq/r1"]);
    assert_eq!(git::git(&clone, &["rev-parse", "FETCH_HEAD"]), delivered);
    git::git(
        &clone,
        &["merge-base", "--is-ancestor", &recorded, "FETCH_HEAD"],
    );
    git::git(&clone, &["checkout", "--quiet", "--detach", &recorded]);
    let (passed, stderr) = run_test(&clone);
    assert!(
        !passed && stderr.contains("add 2 3: expected 5, got -1"),
        "{stderr}"
    );
    git::git(&clone, &["checkout", "--quiet", "--detach", &delivered]);
    assert_eq!(run_test(&clone), (true, String::new()));
}

#[tokio::test]
async fn a_commit_request_is_refused_without_a_node_or_with_a_bad_message() {
    let (origin, seen) = recorder().await;
    let root = tempfile::tempdir().unwrap();
    let channel = open(&origin, root.path()).await;
    let socket = channel.socket_path();
    let path = crate::COMMIT_PATH;
    let (status, answer) = send(&socket, "POST", path, r#"{"message":"m"}"#).await;
    assert_eq!(
        (status, json(answer.as_bytes())["code"].as_str()),
        (403, Some("channel_refused"))
    );
    let (checkpoint, calls) = fake(Ok(PUSHED));
    channel.set_checkpoint(checkpoint);
    let credential = format!(r#"{{"message":"aqa_{}"}}"#, "Q".repeat(43));
    let long = format!(
        r#"{{"message":"{}"}}"#,
        "m".repeat(crate::MAX_COMMIT_MESSAGE + 1)
    );
    for (body, status) in [
        (r#"{"message":" "}"#, 403),
        (r#"{"message":"a\u0000b"}"#, 403),
        (credential.as_str(), 403),
        (long.as_str(), 403),
        (r#"{"message":"m","commit":"x"}"#, 400),
        ("[1]", 400),
    ] {
        assert_eq!(send(&socket, "POST", path, body).await.0, status, "{body}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no snapshot ran");
    for (outcome, status, code, effect) in [
        (
            Err(CheckpointError::Refused),
            422,
            "commit_refused",
            "not_applied",
        ),
        (
            Err(CheckpointError::PushFailed),
            502,
            "commit_failed",
            "unknown",
        ),
        (
            Err(CheckpointError::Failed("snapshot_bound_exceeded")),
            502,
            "commit_failed",
            "not_applied",
        ),
        (Ok("HEAD"), 502, "commit_failed", "unknown"),
    ] {
        channel.set_checkpoint(fake(outcome).0);
        let (got, answer) = send(&socket, "POST", path, r#"{"message":"m"}"#).await;
        let answer = json(answer.as_bytes());
        assert_eq!(
            (got, answer["code"].as_str(), answer["effect"].as_str()),
            (status, Some(code), Some(effect))
        );
        assert!(Uuid::parse_str(answer["request_id"].as_str().unwrap()).is_ok());
        assert!(answer["cause_code"].as_str().is_some());
    }
    for landed in [Some(true), Some(false), None] {
        channel.set_checkpoint(
            fake(Err(CheckpointError::RecordFailed {
                cause: "record_ref_update_failed",
                commit: Some(PUSHED.into()),
                head: landed.map(|applied| {
                    if applied {
                        PUSHED.into()
                    } else {
                        "0".repeat(40)
                    }
                }),
                landed,
            }))
            .0,
        );
        let (status, answer) = send(&socket, "POST", path, r#"{"message":"m"}"#).await;
        let answer = json(answer.as_bytes());
        assert_eq!(status, 502);
        assert!(Uuid::parse_str(answer["request_id"].as_str().unwrap()).is_ok());
        assert_eq!(answer["cause_code"], "record_ref_update_failed");
        assert_eq!(answer["landed"], serde_json::json!(landed));
        assert_eq!(
            answer["effect"],
            match landed {
                Some(true) => "applied",
                Some(false) => "not_applied",
                None => "unknown",
            }
        );
    }
    assert!(seen.lock().unwrap().is_empty(), "nothing was forwarded");
    let note = aq_node_git::COMMIT_NOTE;
    assert!(
        note.contains(crate::COMMIT_PATH)
            && note.contains(crate::AQ_CHANNEL.trim_start_matches("unix:"))
    );
}

#[tokio::test]
async fn merge_requests_use_the_local_recorder_and_report_refused_paths() {
    let (origin, seen) = recorder().await;
    let root = tempfile::tempdir().unwrap();
    let channel = open(&origin, root.path()).await;
    let socket = channel.socket_path();
    channel.set_checkpoint(Arc::new(|_, request| {
        let request = request.unwrap();
        assert_eq!(request.merge.as_deref(), Some("main"));
        assert_eq!(request.message, "Merge main");
        Box::pin(async { Err(CheckpointError::MergeRefused("resolve a.txt".into())) })
    }));
    let (status, body) = send(
        &socket,
        "POST",
        crate::COMMIT_PATH,
        r#"{"message":"Merge main","merge":"main"}"#,
    )
    .await;
    assert_eq!(status, 422);
    let response = json(body.as_bytes());
    assert_eq!(response["code"], "merge_refused");
    assert_eq!(response["message"], "resolve a.txt");
    assert_eq!(response["effect"], "not_applied");
    assert!(seen.lock().unwrap().is_empty());
}

/// `POST /v1/agent/workspace/fetch`: the channel answers it itself through the
/// node's fetch, which moves the attempt's merge target of `main` to central
/// aq-git's current main; aq-server never sees it. Refusals keep their reason.
#[test]
fn a_fetch_request_moves_main_to_central_main_and_reports_refusals() {
    use aq_node_git::test_support::{self as git, Central};
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = Arc::new(git::config(state.path()).node(git::remote(&central)));
    let (attempt, path) = (Uuid::from_u128(9), git::at(state.path(), 9));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut grant = central.grant("f1", None);
        grant.allow_merge = true;
        node.start(attempt, path.clone(), grant.clone())
            .await
            .unwrap();
        let moved = central.commit("refs/heads/main", &grant.base, "later", "later\n");
        let (origin, seen) = recorder().await;
        let root = tempfile::tempdir().unwrap();
        let channel = open(&origin, root.path()).await;
        let socket = channel.socket_path();
        let fetch = crate::FETCH_PATH;
        let (status, answer) = send(&socket, "POST", fetch, r#"{"ref":"main"}"#).await;
        assert_eq!(
            (status, json(answer.as_bytes())["code"].as_str()),
            (403, Some("channel_refused"))
        );
        let (fetcher, worktree) = (node.clone(), path.clone());
        channel.set_fetcher(Arc::new(move |guard, reference| {
            let (node, path) = (fetcher.clone(), worktree.clone());
            Box::pin(async move {
                let fetched = node.fetch(path, reference, |_, _| Ok(()), guard).await;
                fetched.map_err(
                    |error| match error.downcast_ref::<aq_node_git::FetchRefused>() {
                        Some(why) => CheckpointError::FetchRefused(why.to_string()),
                        None => CheckpointError::PushFailed,
                    },
                )
            })
        }));
        let (status, answer) = send(&socket, "POST", fetch, r#"{"ref":"main"}"#).await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(
            json(answer.as_bytes()),
            serde_json::json!({"ref": "main", "commit": moved, "effect": "applied"})
        );
        let tree = aq_node_git::NodeGit::open(&path).unwrap();
        assert_eq!(tree.merge_target("main"), Some(moved.as_str()));
        let (status, answer) = send(&socket, "POST", fetch, r#"{"ref":"refs/heads/main"}"#).await;
        let answer = json(answer.as_bytes());
        assert_eq!(
            (status, answer["code"].as_str(), answer["effect"].as_str()),
            (422, Some("fetch_refused"), Some("not_applied"))
        );
        for body in [
            r#"{"ref":"main","extra":1}"#,
            r#"{"reference":"main"}"#,
            "[1]",
        ] {
            assert_eq!(send(&socket, "POST", fetch, body).await.0, 400, "{body}");
        }
        channel.set_fetcher(Arc::new(|_, _| {
            Box::pin(async { Err(CheckpointError::PushFailed) })
        }));
        let (status, answer) = send(&socket, "POST", fetch, r#"{"ref":"main"}"#).await;
        assert_eq!(
            (status, json(answer.as_bytes())["code"].as_str()),
            (502, Some("fetch_failed"))
        );
        assert!(seen.lock().unwrap().is_empty(), "nothing was forwarded");
        channel.stop().await.unwrap();
        node.end(path).await.unwrap();
    });
    let note = aq_node_git::MERGE_NOTE;
    let socket = crate::AQ_CHANNEL.trim_start_matches("unix:");
    assert!(note.contains(crate::FETCH_PATH) && note.contains(socket));
    assert!(aq_node_git::COMMIT_NOTE.contains(crate::COMMIT_PATH));
}

/// A task behind main records the merged snapshot on its own branch. Main's
/// new tracked file is included. A lost ref-update reply must be confirmed
/// before reporting effect.
#[test]
fn clean_merge_checkpoint_includes_migrations_and_both_parents() {
    use aq_node_git::test_support::{self as git, Central};
    use std::os::unix::fs::PermissionsExt;
    for fault in ["none", "reply_lost", "confirmation_lost"] {
        let lose_reply = fault != "none";
        let central = Central::start();
        let base = central.head("refs/heads/main").unwrap();
        let base = central.commit(
            "refs/heads/main",
            &base,
            "a.txt",
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n",
        );
        let base_blob = git::git(&central.remote(), &["rev-parse", &format!("{base}:a.txt")]);
        let task = central.commit(
            "refs/heads/aq/merge-route",
            &base,
            "a.txt",
            "TASK\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n",
        );
        let main = central.commit(
            "refs/heads/main",
            &base,
            "a.txt",
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\nMAIN\n",
        );
        let main = central.commit(
            "refs/heads/main",
            &main,
            "migration.sql",
            "-- new migration\n",
        );
        let state = tempfile::tempdir().unwrap();
        let seeded = git::node(state.path());
        seeded
            .seed(&git::remote(&central), Uuid::from_u128(7), &|| false)
            .unwrap();
        let repo = seeded.repository(Uuid::from_u128(7));
        let mut config = git::config(state.path());
        let marker = state.path().join("confirmation-lost");
        if lose_reply {
            let wrapper = state.path().join("git-wrapper");
            let real = git::git_executable();
            std::fs::write(
                &wrapper,
                format!(
                    r#"#!/bin/sh
case " $* " in
  *" update-ref --no-deref HEAD "*)
    '{real}' "$@" || exit
    if [ '{fault}' = confirmation_lost ]; then touch '{marker}'; fi
    exit 1;;
  *" rev-parse --verify HEAD "*) if [ -f '{marker}' ]; then exit 1; fi;;
esac
exec '{real}' "$@"
"#,
                    marker = marker.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
            config.git = wrapper;
        }
        let node = Arc::new(config.node(git::remote(&central)));
        let path = git::at(state.path(), 201);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut grant = central.grant("merge-route", Some(task.clone()));
            grant.base = base.clone();
            grant.allow_merge = true;
            node.start(Uuid::from_u128(201), path.clone(), grant)
                .await
                .unwrap();
            // Both tips have been checked out, but the common ancestor's
            // content is still absent. merge-tree must fetch it with the grant.
            let present = std::process::Command::new(git::git_executable())
                .arg("-C")
                .arg(&repo)
                .args(["cat-file", "-e", &base_blob])
                .env("GIT_NO_LAZY_FETCH", "1")
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(
                !present.success(),
                "ancestor blob was unexpectedly hydrated"
            );
            central.seen.lock().unwrap().clear();
            let (origin, seen) = recorder().await;
            let root = tempfile::tempdir().unwrap();
            let channel = open(&origin, root.path()).await;
            let (recorder, workspace) = (node.clone(), path.clone());
            channel.set_checkpoint(Arc::new(move |guard, record| {
                let (node, path) = (recorder.clone(), workspace.clone());
                Box::pin(async move {
                    node.checkpoint(
                        path,
                        record.map(|r| (r.message, r.merge)),
                        None,
                        |tree| {
                            std::fs::write(
                                tree.join("a.txt"),
                                "TASK\ntwo\nthree\nfour\nfive\nsix\nseven\nMAIN\n",
                            )?;
                            std::fs::write(tree.join("migration.sql"), "-- new migration\n")?;
                            Ok(())
                        },
                        guard,
                    )
                    .await
                    .map_err(|error| {
                        if let Some(failure) = error.downcast_ref::<aq_node_git::RecordFailure>() {
                            CheckpointError::RecordFailed {
                                cause: failure.cause,
                                commit: failure.commit.clone(),
                                head: failure.head.clone(),
                                landed: failure.landed,
                            }
                        } else {
                            panic!("unexpected checkpoint error: {error:#}")
                        }
                    })
                })
            }));
            let socket = channel.socket_path();
            let body = r#"{"message":"Merge main","merge":"main"}"#;
            if lose_reply {
                central.drop_push.store(true, Ordering::SeqCst);
            }
            let (status, answer) = send(&socket, "POST", crate::COMMIT_PATH, body).await;
            let answer = json(answer.as_bytes());
            assert_eq!(status, if lose_reply { 502 } else { 200 }, "{answer}");
            let commit = answer["commit"].as_str().unwrap().to_owned();
            assert_eq!(
                answer["effect"],
                if fault == "confirmation_lost" {
                    "unknown"
                } else {
                    "applied"
                }
            );
            if lose_reply {
                assert!(Uuid::parse_str(answer["request_id"].as_str().unwrap()).is_ok());
                assert_eq!(answer["cause_code"], "record_ref_update_failed");
                assert_eq!(answer["observed_ref"], "HEAD");
                if fault == "confirmation_lost" {
                    assert!(answer["observed_head"].is_null());
                    assert!(answer["landed"].is_null());
                    std::fs::remove_file(&marker).unwrap();
                } else {
                    assert_eq!(answer["observed_head"], commit);
                    assert_eq!(answer["landed"], true);
                }
            }
            let (status, again) = send(&socket, "POST", crate::COMMIT_PATH, body).await;
            assert_eq!(status, 200, "{again}");
            assert_eq!(json(again.as_bytes())["commit"], commit);
            assert_eq!(json(again.as_bytes())["effect"], "applied");
            assert_eq!(
                git::git(&path, &["log", "-1", "--format=%P"]),
                format!("{task} {main}")
            );
            assert_eq!(
                git::git(
                    &path,
                    &[
                        "rev-list",
                        "--count",
                        &format!("{task}..HEAD"),
                        "--first-parent"
                    ]
                ),
                "1"
            );
            node.pushed(&path).await;
            assert_eq!(central.head("refs/heads/aq/merge-route"), Some(commit));
            assert!(!central.drop_push.load(Ordering::SeqCst));
            assert_eq!(
                git::git(
                    &central.remote(),
                    &[
                        "rev-list",
                        "--count",
                        "--first-parent",
                        &format!("{task}..refs/heads/aq/merge-route")
                    ]
                ),
                "1",
                "push recovery preserves exactly one merge commit on the task branch"
            );
            assert_eq!(
                git::git(&path, &["show", "HEAD:migration.sql"]),
                "-- new migration"
            );
            let requests = central.seen.lock().unwrap().clone();
            assert!(
                requests
                    .iter()
                    .any(|line| line.starts_with("POST git-upload-pack")),
                "{requests:?}"
            );
            assert!(
                requests
                    .iter()
                    .all(|line| line
                        .ends_with(&format!("Bearer node-secret {}", Uuid::from_u128(201)))),
                "{requests:?}"
            );
            assert!(seen.lock().unwrap().is_empty());
            channel.stop().await.unwrap();
            node.end(path.clone()).await.unwrap();
        });
    }
}
