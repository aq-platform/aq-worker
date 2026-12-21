//! Best-effort reading of stopped native transcripts. This is comment evidence,
//! never a result claim or proof of process success.
use super::*;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::OpenOptionsExt;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PostStatus {
    Posted,
    NoChannel,
    NoFinalText,
    TranscriptUnavailable,
    TranscriptLimit,
    SecretInFinalText,
    ChannelFailed,
    BudgetSpent,
}

/// The scan and post share POST_BUDGET. Limits also bound memory and directory
/// traversal if the sandbox left a very large transcript. Links are never followed.
pub fn post_from_transcript(root: Option<&Path>, attempt: Uuid, directory: &Path) -> PostStatus {
    let Some(root) = root else {
        return PostStatus::NoChannel;
    };
    let deadline = Instant::now() + POST_BUDGET;
    let text = match transcript_text(directory, deadline) {
        Ok(Some(text)) => text,
        Ok(None) => return PostStatus::NoFinalText,
        Err(status) => return status,
    };
    if crate::holds_secret(text.as_bytes(), &[])
        || aq_agent_channel::holds_claude_token_shape(text.as_bytes())
    {
        return PostStatus::SecretInFinalText;
    }
    match super::post_before(root, attempt, &text, deadline) {
        Ok(()) => PostStatus::Posted,
        Err(_) if Instant::now() >= deadline => PostStatus::BudgetSpent,
        Err(_) => PostStatus::ChannelFailed,
    }
}

fn transcript_text(directory: &Path, deadline: Instant) -> Result<Option<String>, PostStatus> {
    let mut pending = vec![directory.to_owned()];
    let mut entries = 0;
    let mut directories = Vec::new();
    let mut remaining = 16 * 1024 * 1024;
    let mut latest: Option<(String, String)> = None;
    while let Some(path) = pending.pop() {
        if Instant::now() >= deadline {
            return Err(PostStatus::BudgetSpent);
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|_| PostStatus::TranscriptUnavailable)?;
        let metadata = file
            .metadata()
            .map_err(|_| PostStatus::TranscriptUnavailable)?;
        if metadata.is_dir() {
            // Enumerate through the opened directory, so replacement by a symlink
            // cannot redirect this read outside the transcript tree.
            use std::os::fd::AsRawFd;
            for entry in std::fs::read_dir(format!("/proc/self/fd/{}", file.as_raw_fd()))
                .map_err(|_| PostStatus::TranscriptUnavailable)?
            {
                entries += 1;
                if entries > 4096 {
                    return Err(PostStatus::TranscriptLimit);
                }
                let entry = entry.map_err(|_| PostStatus::TranscriptUnavailable)?;
                let kind = entry
                    .file_type()
                    .map_err(|_| PostStatus::TranscriptUnavailable)?;
                if kind.is_dir() || kind.is_file() {
                    pending.push(entry.path());
                }
            }
            pending.sort_by(|a, b| b.cmp(a));
            directories.push(file); // pin parents for the queued /proc/self/fd paths
        } else if metadata.is_file() {
            let mut reader = BufReader::new(file);
            loop {
                if Instant::now() >= deadline {
                    return Err(PostStatus::BudgetSpent);
                }
                let mut line = Vec::new();
                let n = reader
                    .by_ref()
                    .take(remaining.min(256 * 1024) as u64)
                    .read_until(b'\n', &mut line)
                    .map_err(|_| PostStatus::TranscriptUnavailable)?;
                if n == 0 {
                    break;
                }
                remaining -= n;
                if remaining == 0 || (line.last() != Some(&b'\n') && n == 256 * 1024) {
                    return Err(PostStatus::TranscriptLimit);
                }
                if let Ok(record) = serde_json::from_slice::<serde_json::Value>(&line)
                    && let Some(text) = final_record(&record)
                {
                    let stamp = record["timestamp"].as_str().unwrap_or("").to_owned();
                    if latest.as_ref().is_none_or(|(old, _)| stamp >= *old) {
                        latest = Some((stamp, text));
                    }
                }
            }
        }
    }
    Ok(latest.map(|(_, text)| text))
}

fn final_record(record: &serde_json::Value) -> Option<String> {
    if record["isSidechain"] == true {
        return None;
    }
    let payload = &record["payload"];
    let text = if record["type"] == "result" {
        record["result"].as_str()?.to_owned()
    } else if record["type"] == "assistant" && record["message"]["model"] != "<synthetic>" {
        record["message"]["content"]
            .as_array()?
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect()
    } else if record["type"] == "event_msg" && payload["type"] == "task_complete" {
        payload["last_agent_message"].as_str()?.to_owned()
    } else if record["type"] == "event_msg"
        && payload["type"] == "item_completed"
        && payload["item"]["type"] == "AgentMessage"
        && payload["item"]["phase"] == "final_answer"
    {
        payload["item"]["content"]
            .as_array()?
            .iter()
            .filter(|part| part["type"] == "Text")
            .filter_map(|part| part["text"].as_str())
            .collect()
    } else if record["type"] == "event_msg" && payload["type"] == "agent_message" {
        payload["message"].as_str()?.to_owned()
    } else if record["type"] == "response_item"
        && payload["type"] == "message"
        && payload["role"] == "assistant"
        && payload["phase"] == "final_answer"
    {
        payload["content"]
            .as_array()?
            .iter()
            .filter(|part| part["type"] == "output_text")
            .filter_map(|part| part["text"].as_str())
            .collect()
    } else {
        return None;
    };
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn transcript(dir: &Path, harness: &str, text: &str) {
        let record = match harness {
            "claude_docker" => {
                json!({"type":"assistant","message":{"model":"claude","content":[{"type":"text","text":text}]}})
            }
            "codex" => {
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":text}]}})
            }
            _ => unreachable!(),
        };
        std::fs::write(dir.join("session.jsonl"), format!("{record}\n")).unwrap();
    }

    #[test]
    fn current_codex_native_transcript_retains_the_final_agent_message() {
        let dir = tempfile::tempdir().unwrap();
        let native = include_str!("../../../aq-worker/tests/fixtures/codex-real-0.177.3.jsonl");
        std::fs::write(dir.path().join("session.jsonl"), native).unwrap();
        assert_eq!(
            transcript_text(dir.path(), Instant::now() + POST_BUDGET)
                .unwrap()
                .as_deref(),
            Some("[content removed]")
        );
        let item = json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","phase":"final_answer","content":[{"type":"Text","text":"done"}]}}});
        assert_eq!(final_record(&item).as_deref(), Some("done"));
    }

    #[test]
    fn absent_channel_text_and_failing_channel_have_specific_statuses() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        assert_eq!(
            post_from_transcript(None, id, dir.path()),
            PostStatus::NoChannel
        );
        assert_eq!(
            post_from_transcript(Some(dir.path()), id, dir.path()),
            PostStatus::NoFinalText
        );
        transcript(dir.path(), "codex", "done");
        assert_eq!(
            post_from_transcript(Some(dir.path()), id, dir.path()),
            PostStatus::ChannelFailed
        );
        assert_eq!(
            post_from_transcript(Some(dir.path()), id, &dir.path().join("missing")),
            PostStatus::TranscriptUnavailable
        );
        let text = format!("{}{}", aq_agent_channel::CREDENTIAL_PREFIX, "Z".repeat(64));
        transcript(dir.path(), "claude_docker", &text);
        assert_eq!(
            post_from_transcript(Some(dir.path()), id, dir.path()),
            PostStatus::SecretInFinalText
        );
    }

    #[test]
    fn transcript_links_and_nonfinal_codex_records_are_not_messages() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        transcript(outside.path(), "codex", "not from this session");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        std::fs::write(dir.path().join("session.jsonl"), format!("{}\n", json!({"type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"still working"}]}}))).unwrap();
        assert_eq!(
            transcript_text(dir.path(), Instant::now() + POST_BUDGET).unwrap(),
            None
        );
    }
}
