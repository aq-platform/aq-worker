//! Agent turns: the completed model responses in a stopped launch's harness
//! transcript directory (`DriverHarness::transcript_dir`), counted the way each
//! harness's observation mapper (aq-observation-engine `formats`) sees one:
//!
//! - Claude: an `assistant` record with `message.usage`, once per `message.id`.
//!   Claude Code's own `<synthetic>` messages (an API error shown as a reply) are no response.
//! - Codex: an `event_msg` `token_count` with `info`, once per distinct cumulative total.
//! - OpenCode: a `step_finish` event of the `--format json` stream.
//! - Antigravity: a `DONE` `agent_response` `step_update`, once per step.
//!
//! The sandbox writes this directory, so nothing here follows a link or opens
//! anything but a regular file.
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Counts the completed model responses under `dir`. An absent `dir` is
/// `NotFound`: the caller reports the count as unknown, never as zero.
pub fn agent_turns(dir: &Path) -> std::io::Result<u32> {
    let mut seen = BTreeSet::new();
    walk(dir, &mut seen)?;
    Ok(u32::try_from(seen.len()).unwrap_or(u32::MAX))
}

fn walk(dir: &Path, seen: &mut BTreeSet<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&entry.path(), seen)?;
        } else if kind.is_file() {
            count_file(&entry.path(), seen)?;
        }
    }
    Ok(())
}

fn count_file(path: &Path, seen: &mut BTreeSet<String>) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(());
    }
    let name = path.display().to_string();
    for line in BufReader::new(file).split(b'\n') {
        if let Ok(record) = serde_json::from_slice::<serde_json::Value>(&line?)
            && let Some(key) = response_key(&record, &name)
        {
            seen.insert(key);
        }
    }
    Ok(())
}

/// The identity of the completed model response `record` reports, if any.
fn response_key(record: &serde_json::Value, file: &str) -> Option<String> {
    let message = &record["message"];
    if record["type"] == "assistant"
        && message["usage"].is_object()
        && message["model"] != "<synthetic>"
    {
        return Some(format!("claude:{}", message["id"].as_str()?));
    }
    let payload = &record["payload"];
    if record["type"] == "event_msg"
        && payload["type"] == "token_count"
        && !payload["info"].is_null()
    {
        return Some(format!(
            "codex:{file}:{}",
            payload["info"]["total_token_usage"]
        ));
    }
    if record["type"] == "step_finish" {
        return Some(format!("opencode:{file}:{}", record["part"]["id"]));
    }
    let step = &record["step_update"];
    if record["event"] == "step_update"
        && step["step_type"] == "agent_response"
        && step["state"] == "DONE"
    {
        return Some(format!(
            "antigravity:{}/{}",
            step["conversation_id"], step["step_index"]
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn count(relative: &str, records: &[serde_json::Value]) -> u32 {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let body: String = records.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(&file, body).unwrap();
        agent_turns(dir.path()).unwrap()
    }

    #[test]
    fn claude_counts_each_answered_message_once_and_no_synthetic_reply() {
        let user = json!({"type":"user","message":{"role":"user","content":"task"}});
        let block = |id: &str, model: &str| {
            json!({"type":"assistant","message":{"id":id,"model":model,"content":[],
                "usage":{"input_tokens":1,"output_tokens":1}}})
        };
        let file = "session.jsonl";
        assert_eq!(count(file, std::slice::from_ref(&user)), 0);
        assert_eq!(
            count(file, &[user.clone(), block("msg_0", "<synthetic>")]),
            0
        );
        let two_blocks = [
            user,
            block("msg_1", "m"),
            block("msg_1", "m"),
            block("msg_2", "m"),
        ];
        assert_eq!(count(file, &two_blocks), 2);
    }

    #[test]
    fn codex_counts_each_new_cumulative_total() {
        let total = |n: u64| {
            json!({"type":"event_msg","payload":{"type":"token_count",
                "info":{"total_token_usage":{"input_tokens":n,"output_tokens":n}}}})
        };
        let limits = json!({"type":"event_msg","payload":{"type":"token_count","info":null}});
        let meta = json!({"type":"session_meta","payload":{"id":"s"}});
        let file = "2026/12/19/rollout-1.jsonl";
        assert_eq!(count(file, &[meta.clone(), limits.clone()]), 0);
        assert_eq!(
            count(file, &[meta, limits, total(5), total(5), total(9)]),
            2
        );
    }

    #[test]
    fn opencode_counts_each_finished_step() {
        let start = json!({"type":"step_start","part":{"id":"prt_1","type":"step-start"}});
        let error = json!({"type":"error","error":{"name":"APIError"}});
        let finish = |id: &str| json!({"type":"step_finish","part":{"id":id,"type":"step-finish"}});
        assert_eq!(count("run.jsonl", &[start.clone(), error]), 0);
        assert_eq!(
            count("run.jsonl", &[start, finish("prt_2"), finish("prt_3")]),
            2
        );
    }

    #[test]
    fn antigravity_counts_each_done_response_step() {
        let step = |index: u64, kind: &str, state: &str| {
            json!({"event":"step_update","step_update":{"conversation_id":"c","step_index":index,
                "step_type":kind,"state":state}})
        };
        let input = step(0, "user_input", "DONE");
        let file = "antigravity.jsonl";
        assert_eq!(
            count(file, &[input.clone(), step(1, "agent_response", "ERROR")]),
            0
        );
        let answered = [
            input,
            step(1, "agent_response", "ACTIVE"),
            step(1, "agent_response", "DONE"),
            step(2, "tool", "DONE"),
            step(3, "agent_response", "DONE"),
        ];
        assert_eq!(count(file, &answered), 2);
    }

    #[test]
    fn an_absent_directory_is_unknown_and_links_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let missing = agent_turns(&dir.path().join("absent")).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        let outside = tempfile::tempdir().unwrap();
        let record = json!({"type":"step_finish","part":{"id":"prt_1"}});
        std::fs::write(outside.path().join("run.jsonl"), format!("{record}\n")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("dir")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("run.jsonl"),
            dir.path().join("file.jsonl"),
        )
        .unwrap();
        assert_eq!(agent_turns(dir.path()).unwrap(), 0);
    }
}
