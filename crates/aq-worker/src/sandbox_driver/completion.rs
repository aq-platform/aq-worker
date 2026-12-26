//! Completion evidence and bounded-wait receipts, private to the node driver.
use super::*;
use std::io::{Read, Seek, SeekFrom, Write};
use tokio::time::Instant;

pub(super) const NOTIFY_GRACE: Duration = Duration::from_secs(30);
pub(super) const COPY_BACK_BOUND: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Wait {
    Notify,
    CopyBack,
}
#[derive(Debug)]
pub(super) struct WaitExceeded(Wait);
impl std::fmt::Display for WaitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            Wait::Notify => "notify_wait_exceeded: stop marker absent at completion bound",
            Wait::CopyBack => "copy_back_wait_exceeded: source remains in preserved sandbox",
        })
    }
}
impl std::error::Error for WaitExceeded {}

/// Separate from the native owner's journal: the pane program has no right to
/// take its writer lock. Retain stage receipts beside driver.json for diagnosis.
pub(super) struct WaitJournal {
    path: PathBuf,
    attempt: uuid::Uuid,
}
impl WaitJournal {
    pub(super) fn new(config: &DriverConfig) -> Self {
        Self {
            path: config.token_file.with_file_name("wait-journal.jsonl"),
            attempt: config.owner.attempt_id,
        }
    }
    pub(super) fn record(&self, wait: Wait, state: &str) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)?;
        let entry = serde_json::json!({"attempt_id": self.attempt, "wait": wait,
            "state": state, "observed_at_ms": now_ms()});
        writeln!(file, "{entry}")?;
        file.sync_data()?;
        tracing::info!(attempt_id=%self.attempt, ?wait, state, "completion wait journal");
        Ok(())
    }
    pub(super) fn exceeded(&self, wait: Wait) -> Result<WaitExceeded> {
        self.record(wait, "bound_exceeded")?;
        Ok(WaitExceeded(wait))
    }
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
    pub(super) fn poll(&mut self, directory: &Path) -> Result<()> {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                self.poll(&path)?;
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
}
