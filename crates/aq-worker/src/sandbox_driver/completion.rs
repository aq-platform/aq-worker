//! Completion evidence and bounded-wait receipts, private to the node driver.
use super::*;
use std::io::{Read, Seek, SeekFrom, Write};
use tokio::time::Instant;

pub(super) const NOTIFY_GRACE: Duration = Duration::from_secs(30);
pub(crate) const POST_STOP_BOUND: Duration = Duration::from_secs(300);
pub(super) const COPY_BACK_BOUND: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Wait {
    Notify,
    CopyBack,
    OutcomeClaim,
    SourceRetention,
    StopReport,
    ReconcileNative,
    NativeUpload,
}
#[derive(Debug)]
pub struct WaitExceeded(Wait, uuid::Uuid);
impl WaitExceeded {
    /// A stopped completion that must keep its slot held for automatic recovery.
    pub fn source_recovery_attempt(&self) -> Option<uuid::Uuid> {
        matches!(self.0, Wait::SourceRetention).then_some(self.1)
    }
}
impl std::fmt::Display for WaitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            Wait::Notify => "notify_wait_exceeded: stop marker absent at completion bound",
            Wait::CopyBack => "copy_back_wait_exceeded: source remains in preserved sandbox",
            Wait::OutcomeClaim => {
                "outcome_claim_wait_exceeded: stopped source requires reconciliation"
            }
            Wait::SourceRetention => {
                "source_retention_wait_exceeded: stopped source requires reconciliation"
            }
            Wait::StopReport => "stop_report_wait_exceeded: stopped source requires reconciliation",
            Wait::NativeUpload => {
                "native_report_upload_wait_exceeded: exact report remains journaled"
            }
            Wait::ReconcileNative => {
                "reconcile_native_wait_exceeded: stopped source remains in custody"
            }
        })
    }
}
impl std::error::Error for WaitExceeded {}

/// Separate from the native owner's journal: the pane program has no right to
/// take its writer lock. Retain stage receipts beside driver.json for diagnosis.
pub(crate) struct WaitJournal {
    path: PathBuf,
    attempt: uuid::Uuid,
}
impl WaitJournal {
    pub(super) fn new(config: &DriverConfig) -> Self {
        Self::at(
            config.token_file.parent().expect("driver directory"),
            config.owner.attempt_id,
        )
    }
    pub(crate) fn at(directory: &Path, attempt: uuid::Uuid) -> Self {
        Self {
            path: directory.join("wait-journal.jsonl"),
            attempt,
        }
    }
    pub(crate) fn record(&self, wait: Wait, state: &str) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)?;
        let entry = serde_json::json!({"attempt_id": self.attempt, "wait": wait,
            "state": state, "observed_at_ms": now_ms()});
        // The driver and its native owner append independently. Publish each
        // small receipt with one append so their JSON records cannot interleave.
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        file.write_all(&bytes)?;
        file.sync_data()?;
        tracing::info!(attempt_id=%self.attempt, ?wait, state, "completion wait journal");
        Ok(())
    }
    pub(crate) fn exceeded(&self, wait: Wait) -> Result<WaitExceeded> {
        self.record(wait, "bound_exceeded")?;
        Ok(WaitExceeded(wait, self.attempt))
    }
}

/// Only fixed stage/state tags leave the worker; transcript text and paths never do.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionEvidence {
    pub attempt_id: uuid::Uuid,
    pub wait: String,
    pub state: String,
    pub observed_at_ms: u64,
}
/// Read a bounded tail without taking the live journal's writer lock. Keep only
/// the latest receipt per stage, bound to the attempt in the sealed native journal.
pub fn completion_evidence(directory: &Path, attempt: uuid::Uuid) -> Vec<CompletionEvidence> {
    use std::os::unix::fs::OpenOptionsExt;
    let read = || -> Result<Vec<CompletionEvidence>> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join("wait-journal.jsonl"))?;
        ensure!(file.metadata()?.is_file(), "wait journal is not a file");
        let offset = file.metadata()?.len().saturating_sub(16384);
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(16384).read_to_end(&mut bytes)?;
        let mut latest = BTreeMap::new();
        for line in bytes.split(|b| *b == b'\n').skip(usize::from(offset != 0)) {
            let Ok(entry) = serde_json::from_slice::<CompletionEvidence>(line) else {
                continue;
            };
            if entry.attempt_id == attempt
                && serde_json::from_value::<Wait>(serde_json::json!(entry.wait)).is_ok()
                && matches!(
                    entry.state.as_str(),
                    "started" | "completed" | "bound_exceeded" | "failed"
                )
            {
                latest.insert(entry.wait.clone(), entry);
            }
        }
        Ok(latest.into_values().collect())
    };
    read().unwrap_or_default()
}

pub(crate) async fn bounded<T>(
    directory: Option<&Path>,
    attempt: uuid::Uuid,
    wait: Wait,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let journal = directory
        .filter(|dir| dir.is_dir())
        .map(|dir| WaitJournal::at(dir, attempt));
    let record = |state| {
        if let Some(journal) = &journal
            && let Err(error) = journal.record(wait, state)
        {
            tracing::warn!(%attempt, ?wait, %error, "completion receipt unavailable");
        }
    };
    record("started");
    match tokio::time::timeout(POST_STOP_BOUND, future).await {
        Ok(result) => {
            record(if result.is_ok() {
                "completed"
            } else {
                "failed"
            });
            result
        }
        Err(_) => {
            record("bound_exceeded");
            Err(WaitExceeded(wait, attempt).into())
        }
    }
}

/// A stopped source operation may already have queued a blocking Git/fsync
/// effect. Keep its original owner alive if the caller's bound expires. The
/// owner holds the state-root/journal locks until effects quiesce, so automatic
/// recovery retries a busy slot instead of racing writes or releasing custody.
pub(crate) async fn bounded_owned<T: Send + 'static>(
    directory: Option<PathBuf>,
    attempt: uuid::Uuid,
    wait: Wait,
    future: impl std::future::Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let task = tokio::spawn(future);
    bounded(directory.as_deref(), attempt, wait, async move {
        task.await.context("completion owner task failed")?
    })
    .await
}

/// Independent node owner watchdog: also covers a driver blocked in synchronous
/// claim I/O or joining copy-back. The owner stops the driver before recovery,
/// so a copy-back writer is never detached into the next recovery pass.
pub(crate) fn check_driver(directory: &Path, attempt: uuid::Uuid, now: u64) -> Result<()> {
    let entries = completion_evidence(directory, attempt);
    let notify = entries
        .iter()
        .find(|e| e.wait == "notify" && e.state == "completed");
    let exceeded = entries.iter().any(|e| e.state == "bound_exceeded");
    let overdue = notify.is_some_and(|e| {
        now.saturating_sub(e.observed_at_ms) >= POST_STOP_BOUND.as_millis() as u64
    });
    if exceeded || overdue {
        let config = directory.join("driver.json");
        aq_handoff_note::mark_preserved(&config)?;
        aq_handoff_note::write_platform_failure(&config);
        let wait = entries
            .iter()
            .find(|e| e.state == "bound_exceeded")
            .and_then(|e| serde_json::from_value(serde_json::json!(e.wait)).ok())
            .unwrap_or(Wait::OutcomeClaim);
        WaitJournal::at(directory, attempt).record(wait, "bound_exceeded")?;
        return Err(WaitExceeded(wait, attempt).into());
    }
    Ok(())
}

/// Runs beside observation/result polling, rather than behind either one's I/O.
pub(crate) async fn watch_driver(directory: Option<&Path>, attempt: uuid::Uuid) -> anyhow::Error {
    let Some(directory) = directory else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Err(error) = check_driver(directory, attempt, now_ms()) {
            return error;
        }
    }
}

// Match the Stop hook's final-handoff gate. A turn deliberately yielded to a
// pending background build is not a missing marker and may take longer than
// the notify grace. Subsequent user/tool progress resets the completion watch.
fn claude_handoff(value: &serde_json::Value) -> bool {
    value["message"]["content"]
        .as_array()
        .is_some_and(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b["text"].as_str())
                .any(|text| {
                    aq_handoff_note::claim::claimed_changes(text).is_some()
                        || aq_handoff_note::claim::blocked(text)
                })
        })
}

#[derive(Default)]
struct Rollout {
    offset: u64,
    skip_line: bool,
    turn: Option<String>,
    completed: Option<Instant>,
}
/// Incremental reads of this attempt's mounted rollout, never a scan of its
/// login or the terminal. Partial records wait for the next poll. A new turn
/// invalidates the previous completion, so a nudge cannot trip an old timer.
#[derive(Default)]
pub(super) struct TurnWatch(BTreeMap<PathBuf, Rollout>);
impl TurnWatch {
    #[cfg(test)]
    pub(super) fn poll(&mut self, directory: &Path) -> Result<()> {
        self.poll_for(directory, DriverHarness::Codex)
    }
    pub(super) fn poll_for(&mut self, directory: &Path, harness: DriverHarness) -> Result<()> {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                // Claude subagent files do not delimit the main session's turn.
                if harness != DriverHarness::Claude {
                    self.poll_for(&path, harness)?;
                }
            } else if kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
                let rollout = self.0.entry(path.clone()).or_default();
                let mut file = std::fs::File::open(path)?;
                if file.metadata()?.len() < rollout.offset {
                    *rollout = Rollout::default();
                }
                file.seek(SeekFrom::Start(rollout.offset))?;
                let mut bytes = Vec::new();
                file.take(1024 * 1024).read_to_end(&mut bytes)?;
                if let Some(end) = bytes.iter().rposition(|b| *b == b'\n') {
                    for line in bytes[..=end].split_inclusive(|b| *b == b'\n') {
                        if std::mem::take(&mut rollout.skip_line) {
                            continue;
                        }
                        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
                            continue;
                        };
                        if harness == DriverHarness::Claude {
                            match value["type"].as_str() {
                                Some("user") => {
                                    rollout.turn = Some("claude".into());
                                    rollout.completed = None;
                                }
                                Some("assistant") => {
                                    rollout.turn = Some("claude".into());
                                    rollout.completed =
                                        match value["message"]["stop_reason"].as_str() {
                                            Some("end_turn" | "stop_sequence")
                                                if claude_handoff(&value) =>
                                            {
                                                Some(Instant::now())
                                            }
                                            _ => None,
                                        };
                                }
                                _ => {}
                            }
                            continue;
                        }
                        if value["type"] != "event_msg" {
                            continue;
                        }
                        let payload = &value["payload"];
                        let Some(turn) = payload["turn_id"].as_str() else {
                            continue;
                        };
                        match payload["type"].as_str() {
                            Some("task_started") => {
                                rollout.turn = Some(turn.into());
                                rollout.completed = None;
                            }
                            Some("task_complete") if rollout.turn.as_deref() == Some(turn) => {
                                rollout.completed = Some(Instant::now());
                            }
                            _ => {}
                        }
                    }
                    rollout.offset += end as u64 + 1;
                } else if bytes.len() == 1024 * 1024 {
                    // A large tool-output record must not pin the cursor ahead
                    // of the later completion record. Discard it incrementally.
                    rollout.offset += bytes.len() as u64;
                    rollout.skip_line = true;
                }
            }
        }
        Ok(())
    }
    pub(super) fn overdue(&self, now: Instant, grace: Duration) -> bool {
        let mut completed = false;
        for rollout in self.0.values().filter(|r| r.turn.is_some()) {
            match rollout.completed {
                Some(at) if now.duration_since(at) >= grace => completed = true,
                _ => return false,
            }
        }
        completed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn append(path: &Path, kind: &str, turn: &str) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({"type":"event_msg", "payload":{
            "type":kind,"turn_id":turn}})
        )
        .unwrap();
    }
    #[test]
    fn completion_rust_receipts_pass_the_receiver_validator() {
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir().unwrap();
        let attempt = uuid::Uuid::new_v4();
        let journal = WaitJournal::at(dir.path(), attempt);
        for wait in [
            Wait::Notify,
            Wait::CopyBack,
            Wait::OutcomeClaim,
            Wait::SourceRetention,
            Wait::StopReport,
            Wait::ReconcileNative,
            Wait::NativeUpload,
        ] {
            for state in ["started", "completed", "bound_exceeded", "failed"] {
                journal.record(wait, state).unwrap();
            }
        }
        let script = r#"
import importlib.util, json, sys
spec = importlib.util.spec_from_file_location("receiver", sys.argv[1])
receiver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receiver)
entries = [json.loads(line) for line in open(sys.argv[2])]
attempt = entries[0]["attempt_id"]
scope = dict(node_id=attempt, boot_id=attempt, slot=1,
             expected_attempt_id=attempt, expected_generation=1)
value = dict(schema_version=1, node_id=attempt, slot=1, observed_at_ms=1,
             expected_attempt_id=attempt, expected_generation=1,
             hold_code=None, hold_attempt_id=attempt, journal_attempt=dict(
                 boot_id=attempt, journal_revision=0, attempt_id=attempt,
                 generation=1, task_id=attempt, physical_stop_recorded=True,
                 stopped_receipt_digest=None, result_scope_recorded=True,
                 result_receipt_recorded=False, report_intent_recorded=True,
                 result_failure=None), missing_evidence=None, recovery_owner="aq_owner")
assert {entry["wait"] for entry in entries} == {
    "notify", "copy_back", "outcome_claim", "source_retention", "stop_report",
    "reconcile_native", "native_upload"}
for entry in entries:
    value["completion_waits"] = [entry]
    report = receiver.report_hold_evidence(json.dumps(value), scope, ["post_stop_v1"])
    assert report["ok"], report
    assert report["details"]["diagnosis"]["completion_waits"] == [entry]
"#;
        let result = Command::new("python3")
            .args(["-B", "-c", script])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../packaging/service/worker-install-config.py"
            ))
            .arg(dir.path().join("wait-journal.jsonl"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(completion_evidence(dir.path(), attempt).len(), 7);
    }
    #[tokio::test(start_paused = true)]
    async fn completion_requires_a_matching_turn_and_a_full_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let mut watch = TurnWatch::default();
        append(&path, "task_complete", "old");
        watch.poll(dir.path()).unwrap();
        tokio::time::advance(NOTIFY_GRACE).await;
        assert!(!watch.overdue(Instant::now(), NOTIFY_GRACE));
        append(&path, "task_started", "one");
        watch.poll(dir.path()).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&vec![b'x'; 1024 * 1024 + 1]).unwrap();
        file.write_all(b"\n").unwrap();
        append(&path, "task_complete", "one");
        watch.poll(dir.path()).unwrap();
        watch.poll(dir.path()).unwrap();
        assert!(!watch.overdue(Instant::now(), NOTIFY_GRACE));
        tokio::time::advance(NOTIFY_GRACE).await;
        watch.poll(dir.path()).unwrap(); // rereading must not restart the grace
        assert!(watch.overdue(Instant::now(), NOTIFY_GRACE));
        append(&path, "task_started", "two");
        watch.poll(dir.path()).unwrap();
        assert!(!watch.overdue(Instant::now(), NOTIFY_GRACE));
    }
    #[tokio::test(start_paused = true)]
    async fn completion_bounds_retention_and_recovery_without_releasing_source() {
        let dir = tempfile::tempdir().unwrap();
        let attempt = uuid::Uuid::new_v4();
        let source = dir.path().join("source");
        std::fs::write(&source, b"unretained work").unwrap();
        for wait in [
            Wait::StopReport,
            Wait::SourceRetention,
            Wait::ReconcileNative,
        ] {
            let result: Result<()> =
                bounded(Some(dir.path()), attempt, wait, std::future::pending()).await;
            assert!(result.unwrap_err().is::<WaitExceeded>());
            assert_eq!(std::fs::read(&source).unwrap(), b"unretained work");
            let evidence = completion_evidence(dir.path(), attempt);
            assert!(evidence.iter().any(|e| e.wait
                == serde_json::to_value(wait).unwrap().as_str().unwrap()
                && e.state == "bound_exceeded"));
        }
        assert!(completion_evidence(dir.path(), uuid::Uuid::new_v4()).is_empty());
        bounded(Some(dir.path()), attempt, Wait::ReconcileNative, async {
            Ok(())
        })
        .await
        .unwrap();
        assert!(
            completion_evidence(dir.path(), attempt)
                .iter()
                .any(|e| e.wait == "reconcile_native" && e.state == "completed")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn completion_owner_fences_a_driver_stuck_after_stop_before_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let attempt = uuid::Uuid::new_v4();
        let journal = WaitJournal::at(dir.path(), attempt);
        journal.record(Wait::Notify, "completed").unwrap();
        journal.record(Wait::CopyBack, "started").unwrap();
        let stopped_at = completion_evidence(dir.path(), attempt)
            .iter()
            .find(|e| e.wait == "notify")
            .unwrap()
            .observed_at_ms;
        check_driver(dir.path(), attempt, stopped_at).unwrap();
        let error = check_driver(
            dir.path(),
            attempt,
            stopped_at + POST_STOP_BOUND.as_millis() as u64,
        )
        .unwrap_err();
        assert!(error.to_string().starts_with("outcome_claim_wait_exceeded"));
        // A stalled observation/result-poll future cannot suppress the owner watchdog.
        tokio::select! {
            error = watch_driver(Some(dir.path()), attempt) => assert!(error.is::<WaitExceeded>()),
            () = std::future::pending() => unreachable!(),
        }
        assert!(dir.path().join("preserved").exists());
        assert!(aq_handoff_note::platform_failed(
            &dir.path().join("exit.json")
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn completion_claude_tool_use_and_new_user_turn_cancel_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let write = |kind, reason| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&path)
                .unwrap();
            writeln!(
                file,
                "{}",
                serde_json::json!({"type": kind, "message": {"stop_reason": reason,
                    "content": [{"type":"text", "text":"Changes: none"}]}})
            )
            .unwrap();
        };
        let mut watch = TurnWatch::default();
        write("assistant", "tool_use");
        watch.poll_for(dir.path(), DriverHarness::Claude).unwrap();
        tokio::time::advance(NOTIFY_GRACE).await;
        assert!(!watch.overdue(Instant::now(), NOTIFY_GRACE));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{}", serde_json::json!({"type":"assistant", "message":{
            "stop_reason":"end_turn", "content":[{"type":"text", "text":"Waiting for the original build"}]}})).unwrap();
        watch.poll_for(dir.path(), DriverHarness::Claude).unwrap();
        tokio::time::advance(NOTIFY_GRACE).await;
        assert!(!watch.overdue(Instant::now(), NOTIFY_GRACE));
        write("assistant", "end_turn");
        watch.poll_for(dir.path(), DriverHarness::Claude).unwrap();
        assert!(!watch.overdue(Instant::now(), NOTIFY_GRACE));
        tokio::time::advance(NOTIFY_GRACE).await;
        watch.poll_for(dir.path(), DriverHarness::Claude).unwrap();
        assert!(watch.overdue(Instant::now(), NOTIFY_GRACE));
        write("user", "");
        watch.poll_for(dir.path(), DriverHarness::Claude).unwrap();
        assert!(!watch.overdue(Instant::now(), NOTIFY_GRACE));
    }
    #[tokio::test(start_paused = true)]
    async fn completion_timeout_keeps_the_source_owner_until_pending_effects_finish() {
        use std::os::unix::fs::DirBuilderExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("owned");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let held = aq_node_service::session::own_state_root(&root).unwrap();
        let (release, released) = tokio::sync::oneshot::channel();
        let (done, finished) = tokio::sync::oneshot::channel();
        let result: Result<()> = bounded_owned(
            Some(dir.path().to_path_buf()),
            uuid::Uuid::new_v4(),
            Wait::SourceRetention,
            async move {
                let _ = released.await;
                drop(held);
                let _ = done.send(());
                Ok(())
            },
        )
        .await;
        assert!(result.unwrap_err().is::<WaitExceeded>());
        assert!(
            aq_node_service::session::own_state_root(&root).is_err(),
            "recovery cannot copy or release source while its old writer still owns it"
        );
        release.send(()).unwrap();
        finished.await.unwrap();
        assert!(aq_node_service::session::own_state_root(&root).is_ok());
    }
}
