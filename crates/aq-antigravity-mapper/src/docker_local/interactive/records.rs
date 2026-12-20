//! Bounded projection of the pinned native root transcript. Never retain
//! prompts, hidden reasoning, tool arguments, tool output, or transcript dumps.
use super::Transcript;
use anyhow::{Context, Result, ensure};
use aq_session_protocol::Digest;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{BTreeSet, VecDeque},
    ffi::CString,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::{
        fd::FromRawFd,
        unix::fs::{FileExt, MetadataExt},
    },
    path::Path,
};
use zeroize::Zeroizing;

const MAX_LINE: u64 = 8 * 1024 * 1024;
/// Completed `read_file` steps remembered for a late `PostToolUse` hook.
const MAX_READS: usize = 1024;

fn open(path: &Path) -> Result<File> {
    let path = CString::new(path.as_os_str().as_encoded_bytes())?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: the path and zero-initialized open_how live through openat2.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    ensure!(fd >= 0, "cannot open Antigravity transcript");
    let file = unsafe { File::from_raw_fd(fd as i32) };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == unsafe { libc::geteuid() },
        "unsafe Antigravity transcript"
    );
    Ok(file)
}

#[derive(Deserialize)]
struct Call {
    name: String,
}

#[derive(Deserialize)]
struct Step {
    step_index: u64,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    thinking_tokens: Option<u64>,
    tool_calls: Option<Vec<Call>>,
}

impl Step {
    fn usage(&self) -> serde_json::Value {
        let mut usage = json!({});
        for (key, count) in [
            ("input_tokens", self.input_tokens),
            ("output_tokens", self.output_tokens),
            ("cache_read_tokens", self.cache_read_tokens),
            ("thinking_tokens", self.thinking_tokens),
        ] {
            if let Some(n) = count {
                usage[key] = n.into();
            }
        }
        usage
    }
}

#[derive(Default)]
pub(super) struct Cursor {
    identity: Option<(u64, u64)>,
    position: u64,
    index: u64,
    pending: VecDeque<Call>,
    read_index: Option<u64>,
    reads: BTreeSet<u64>,
    task_read: bool,
    answer: Option<(u64, usize, Digest)>,
}

impl Cursor {
    /// The hook and the transcript must agree on the step, in either order:
    /// the CLI can flush the tool step and deliver a later hook first.
    pub(super) fn expect_read(&mut self, index: u64) {
        self.read_index = Some(index);
        if self.reads.contains(&index) {
            self.task_read = true;
        }
    }

    pub(super) fn task_read(&self) -> bool {
        self.task_read
    }

    pub(super) fn read(
        &mut self,
        path: &Path,
        id: &str,
        model: &str,
        stream: &mut Transcript<'_>,
    ) -> Result<()> {
        let mut file = open(path)?;
        let meta = file.metadata()?;
        let identity = (meta.dev(), meta.ino());
        ensure!(
            self.identity.get_or_insert(identity) == &identity && meta.len() >= self.position,
            "Antigravity transcript replaced or truncated"
        );
        file.seek(SeekFrom::Start(self.position))?;
        let mut reader = BufReader::new(file.take(meta.len() - self.position));
        let mut line = Zeroizing::new(Vec::new());
        while self.position < meta.len() {
            line.clear();
            (&mut reader)
                .take(MAX_LINE + 1)
                .read_until(b'\n', &mut line)?;
            ensure!(
                line.len() as u64 <= MAX_LINE && line.last() == Some(&b'\n'),
                "incomplete Antigravity transcript record"
            );
            let step: Step = serde_json::from_slice(&line)
                .ok()
                .context("Antigravity record shape")?;
            ensure!(
                step.step_index == self.index && (self.index != 0 || step.kind == "USER_INPUT"),
                "Antigravity transcript discontinuity"
            );
            self.answer = None;
            let mut row = json!({"conversation_id":id,"step_index":step.step_index,"state":if step.status=="DONE" {"DONE"} else {"ERROR"}});
            // A step of another model (an auxiliary planner, a compaction model) is
            // recorded under the model it reports: its usage is that model's.
            let reported = step.model.as_deref().filter(|m| {
                !m.is_empty()
                    && m.len() <= 128
                    && m.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            });
            if let Some(other) = reported.filter(|m| *m != model) {
                row["model"] = other.into();
            }
            let kind = match step.kind.as_str() {
                "USER_INPUT" => "user_input",
                // Context compaction is progress; its counters need a known model.
                "CHECKPOINT" => {
                    if reported.is_some() {
                        row["usage"] = step.usage();
                    }
                    "checkpoint"
                }
                "PLANNER_RESPONSE" => {
                    if reported.is_some() {
                        row["usage"] = step.usage();
                    }
                    self.pending.extend(step.tool_calls.unwrap_or_default());
                    ensure!(
                        self.pending.len() <= 1024,
                        "too many pending Antigravity tools"
                    );
                    if step.status == "DONE" && self.pending.is_empty() {
                        self.answer = Some((self.position, line.len(), Digest::of(&line)));
                    }
                    "agent_response"
                }
                "ERROR_MESSAGE" => "error_message",
                _ => {
                    if let Some(call) = self.pending.pop_front().filter(|c| {
                        !c.name.is_empty()
                            && c.name.len() <= 128
                            && c.name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    }) {
                        if call.name == "read_file" && step.status == "DONE" {
                            if self.read_index == Some(step.step_index) {
                                self.task_read = true;
                            }
                            if self.reads.len() < MAX_READS {
                                self.reads.insert(step.step_index);
                            }
                        }
                        row["tool_name"] = call.name.into();
                        "tool"
                    } else {
                        "unknown"
                    }
                }
            };
            row["step_type"] = kind.into();
            let event = json!({"event":"step_update","step_update":row});
            stream.line(&event.to_string(), Some(&event))?;
            self.position += line.len() as u64;
            self.index += 1;
        }
        Ok(())
    }

    pub(super) fn take_final(&mut self, path: &Path) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Answer {
            content: Option<String>,
        }
        let Some((offset, length, digest)) = self.answer.take() else {
            return Ok(None);
        };
        let mut line = Zeroizing::new(vec![0; length]);
        let file = open(path)?;
        let meta = file.metadata()?;
        ensure!(
            self.identity == Some((meta.dev(), meta.ino())) && meta.len() == self.position,
            "Antigravity transcript changed at Stop"
        );
        file.read_exact_at(&mut line, offset)?;
        ensure!(
            Digest::of(&line) == digest,
            "Antigravity final record changed"
        );
        let answer: Answer = serde_json::from_slice(&line)
            .ok()
            .context("Antigravity final record shape")?;
        Ok(answer.content)
    }
}
