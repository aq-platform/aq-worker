use super::*;
use std::os::unix::fs::symlink;

const ID: &str = "00000000-1111-4222-8333-444444444444";
const MODEL: &str = "gemini-4-neon-high";
struct Fixture {
    home: PathBuf,
    path: PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}
impl Fixture {
    fn new() -> Self {
        let home = std::env::temp_dir().join(format!("aq-agy-{:x}", rand::random::<u64>()));
        crate::home::create_private_home(&home).unwrap();
        let path = home
            .join(".gemini/antigravity-cli/brain")
            .join(ID)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let f = Self { home, path };
        f.add(
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"prompt-canary"}),
        );
        f
    }
    fn paths(&self) -> AntigravityPaths<'_> {
        AntigravityPaths {
            workspace: Path::new("/aq/work"),
            private_home: &self.home,
            settings_dir: Path::new("/aq/antigravity-settings"),
        }
    }
    fn hook(&self, kind: &str) -> Hook {
        serde_json::from_value(json!({"hookEventName":kind,"modelName":MODEL,"conversationId":ID,"rootConversationId":ID,
            "transcriptPath":self.path,"workspacePaths":["/aq/work"],"cwd":"/aq/work","lastUserInput":INTERACTIVE_PROMPT,
            "fullyIdle":true,"terminationReason":"NO_TOOL_CALL","continuationActive":false,"error":"",
            "toolCall":{"name":"read_file","args":{"Path":"/aq/in/prompt"}},"stepIdx":2,"result":"Showing lines 1-1 of 1\n1: prompt-canary"
        })).unwrap()
    }
    fn add(&self, value: Value) {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap();
        writeln!(file, "{value}").unwrap();
    }
    fn calls(&self) {
        self.add(json!({"step_index":1,"type":"PLANNER_RESPONSE","model":MODEL,"status":"DONE","input_tokens":1200,"output_tokens":40,"cache_read_tokens":0,
            "tool_calls":[{"name":"read_file","args":{"Path":"private-canary"}}]}));
        self.add(json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"tool-canary"}));
        self.add(json!({"step_index":3,"type":"PLANNER_RESPONSE","model":MODEL,"status":"DONE","input_tokens":276,"output_tokens":56,"cache_read_tokens":1024,
            "content":"Final reply","thought":"reasoning-canary"}));
    }
}

#[test]
fn pinned_native_argv_and_legacy_are_distinct() {
    let f = Fixture::new();
    let args = arguments(f.paths(), MODEL).unwrap().join("\n");
    assert_eq!(model(&args, f.paths()).unwrap(), Some(MODEL));
    let skip = "--dangerously-skip-permissions";
    assert_eq!(args.lines().filter(|arg| *arg == skip).count(), 1);
    assert!(!args.lines().any(|arg| arg == "--mode"));
    for replacement in ["", "--mode\naccept-edits", "--mode\nauto"] {
        assert!(model(&args.replace(skip, replacement), f.paths()).is_err());
    }
    assert!(model(&args.replace(INTERACTIVE_PROMPT, "/quit"), f.paths()).is_err());
    assert!(
        model(
            &format!("{args}\n--dangerously-skip-permissions"),
            f.paths()
        )
        .is_err()
    );
    assert!(
        model("--input-format\nstream-json", f.paths())
            .unwrap()
            .is_none()
    );
}

#[test]
fn idle_stop_projects_the_root_once_and_only_publishes_the_last_answer() -> Result<()> {
    let f = Fixture::new();
    let mut stream = Transcript::new(&f.home, &f.home, None)?;
    let mut session = Session::default();
    let mut receive = |hook| session.receive(hook, f.paths(), MODEL, &mut stream);
    assert!(receive(f.hook("SessionStart"))?.is_none());
    assert!(receive(f.hook("PostToolUse"))?.is_none());
    f.calls();
    for kind in ["PostInvocation", "PostInvocation"] {
        assert!(receive(f.hook(kind))?.is_none());
    }
    let mut sub = f.hook("Stop");
    sub.conversation_id = "child".into();
    assert!(receive(sub)?.is_none());
    let mut busy = f.hook("Stop");
    busy.fully_idle = Some(false);
    assert!(receive(busy)?.is_none());
    let mut busy = f.hook("Stop");
    busy.continuation_active = Some(true);
    assert!(receive(busy)?.is_none());
    let final_event = receive(f.hook("Stop"))?.unwrap();
    assert_eq!(final_event["result"]["response"], "Final reply");
    let rows = fs::read_to_string(f.home.join(super::super::TRANSCRIPT_FILE))?;
    assert!(
        !rows.contains("canary")
            && !rows.contains("Final reply")
            && !rows.contains("thinking_tokens")
    );
    assert_eq!(rows.lines().count(), 5);
    assert_eq!(rows.matches("input_tokens").count(), 2);
    assert!(rows.contains("\"cache_read_tokens\":1024"));
    assert_eq!(
        super::super::finish(&f.home, &f.home, stream, 0, Some(final_event))?,
        0
    );
    let marker: Value = serde_json::from_slice(&fs::read(f.home.join("stop.json"))?)?;
    assert_eq!(marker, json!({"last_assistant_message":"Final reply"}));
    Ok(())
}

#[test]
fn compaction_preserves_the_session_and_only_attributes_matching_usage() -> Result<()> {
    let f = Fixture::new();
    let mut stream = Transcript::new(&f.home, &f.home, None)?;
    let mut session = Session::default();
    let mut receive = |kind| session.receive(f.hook(kind), f.paths(), MODEL, &mut stream);
    receive("SessionStart")?;
    receive("PostToolUse")?;
    f.calls();
    f.add(json!({"step_index":4,"type":"CHECKPOINT","status":"DONE","input_tokens":512039}));
    f.add(
        json!({"step_index":5,"type":"CHECKPOINT","status":"DONE","model":"aux-canary",
        "input_tokens":515884,"content":"summary-canary","tool_calls":[{"name":"read_file"}]}),
    );
    receive("PostInvocation")?;
    receive("PostInvocation")?;
    f.add(
        json!({"step_index":6,"type":"CHECKPOINT","status":"DONE","model":MODEL,"input_tokens":77}),
    );
    f.add(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","model":MODEL,"content":"After compaction"}));
    let event = receive("Stop")?.unwrap();
    assert_eq!(event["result"]["response"], "After compaction");
    let rows = fs::read_to_string(f.home.join(super::super::TRANSCRIPT_FILE))?;
    assert!(!rows.contains("canary") && !rows.contains("After compaction"));
    let checkpoints: Vec<_> = rows
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?
        .into_iter()
        .filter(|r| r["step_update"]["step_type"] == "checkpoint")
        .collect();
    assert_eq!(checkpoints.len(), 3);
    assert!(checkpoints[0]["step_update"]["usage"].is_null());
    assert!(checkpoints[1]["step_update"]["usage"].is_null());
    assert_eq!(
        checkpoints[2]["step_update"]["usage"],
        json!({"input_tokens":77})
    );
    Ok(())
}

#[test]
fn checkpoints_cannot_supply_an_answer_or_authorize_a_different_planner() -> Result<()> {
    for kind in ["CHECKPOINT", "PLANNER_RESPONSE"] {
        let f = Fixture::new();
        let mut stream = Transcript::new(&f.home, &f.home, None)?;
        let mut session = Session::default();
        let mut receive = |event| session.receive(f.hook(event), f.paths(), MODEL, &mut stream);
        receive("SessionStart")?;
        receive("PostToolUse")?;
        f.calls();
        f.add(json!({"step_index":4,"type":kind,"status":"DONE","model":"other-canary","content":"summary-canary"}));
        let stop = receive("Stop");
        if kind == "CHECKPOINT" {
            let event = stop?.unwrap();
            assert_eq!(event["result"]["status"], "ERROR");
            assert!(event["result"].get("response").is_none());
        } else {
            let error = stop.unwrap_err().to_string();
            assert!(error.contains("model mismatch") && !error.contains("canary"));
        }
    }
    Ok(())
}

#[test]
fn denied_missing_or_mismatched_read_does_not_complete_a_task() -> Result<()> {
    for case in [
        "absent",
        "error",
        "denied",
        "wrong_path",
        "wrong_index",
        "wrong_tool",
        "wrong_response",
    ] {
        let f = Fixture::new();
        let mut stream = Transcript::new(&f.home, &f.home, None)?;
        let mut session = Session::default();
        let mut receive = |hook| session.receive(hook, f.paths(), MODEL, &mut stream);
        receive(f.hook("SessionStart"))?;
        let mut read = f.hook("PostToolUse");
        match case {
            "error" => read.error = Some("denied".into()),
            "denied" => read.result = Some("Permission denied".into()),
            "wrong_path" => {
                read.tool_call.as_mut().unwrap()["args"]["Path"] = "/aq/work/prompt".into()
            }
            "wrong_index" => read.step_idx = Some(1),
            "wrong_tool" => read.tool_call.as_mut().unwrap()["name"] = "run_command".into(),
            "wrong_response" => read.result = Some("Showing lines 0-0 of 0".into()),
            _ => {}
        }
        if case != "absent" {
            receive(read)?;
        }
        f.calls();
        let event = receive(f.hook("Stop"))?.unwrap();
        assert_eq!(event["result"]["status"], "ERROR", "{case}");
        assert!(!event.to_string().contains("Final reply"));
    }
    Ok(())
}

#[test]
fn refuse_wrong_root_model_paths_and_replaced_transcripts() -> Result<()> {
    let f = Fixture::new();
    let mut stream = Transcript::new(&f.home, &f.home, None)?;
    let mut session = Session::default();
    let mut receive = |hook| session.receive(hook, f.paths(), MODEL, &mut stream);
    assert!(receive(f.hook("Stop")).is_err());
    let mut start = f.hook("SessionStart");
    start.last_user_input = "other user".into();
    assert!(receive(start).is_err());
    receive(f.hook("SessionStart"))?;
    let mut stop = f.hook("Stop");
    stop.transcript_path = f.home.clone();
    assert!(receive(stop).is_err());
    let mut stop = f.hook("Stop");
    stop.model_name = "another".into();
    assert!(receive(stop).is_err());
    let old = f.home.join("old");
    fs::rename(&f.path, &old)?;
    symlink(&old, &f.path)?;
    assert!(receive(f.hook("Stop")).is_err());
    fs::remove_file(&f.path)?;
    fs::copy(old, &f.path)?;
    assert!(receive(f.hook("Stop")).is_err());
    Ok(())
}

#[test]
fn an_early_exit_or_incomplete_planner_step_is_not_success() -> Result<()> {
    let f = Fixture::new();
    let stream = Transcript::new(&f.home, &f.home, None)?;
    assert_eq!(super::super::finish(&f.home, &f.home, stream, 0, None)?, 1);
    let marker: Value = serde_json::from_slice(&fs::read(f.home.join("stop.json"))?)?;
    assert_eq!(marker["is_error"], true);
    assert_eq!(marker["subtype"], "error_missing_final_message");
    for case in ["unfinished", "blank", "error", "interrupted"] {
        let f = Fixture::new();
        let mut stream = Transcript::new(&f.home, &f.home, None)?;
        let mut session = Session::default();
        let mut receive = |hook| session.receive(hook, f.paths(), MODEL, &mut stream);
        receive(f.hook("SessionStart"))?;
        receive(f.hook("PostToolUse"))?;
        f.calls();
        let mut hook = f.hook("Stop");
        match case {
            "unfinished"=>f.add(json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"ACTIVE","model":MODEL,"content":"unverified"})),
            "blank"=>f.add(json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","model":MODEL,"content":" "})),
            "error"=>hook.error=Some("private-canary".into()),
            _=>hook.termination_reason=Some("INTERRUPTED".into())
        }
        let event = receive(hook)?.unwrap();
        assert_eq!(event["result"]["status"], "ERROR");
        assert!(event["result"].get("response").is_none());
        assert!(!event.to_string().contains("canary"));
    }
    Ok(())
}

#[test]
fn stop_revalidates_the_final_record_even_with_same_length_and_inode() -> Result<()> {
    let f = Fixture::new();
    let mut stream = Transcript::new(&f.home, &f.home, None)?;
    let mut session = Session::default();
    let mut receive = |hook| session.receive(hook, f.paths(), MODEL, &mut stream);
    receive(f.hook("SessionStart"))?;
    receive(f.hook("PostToolUse"))?;
    f.calls();
    receive(f.hook("PostInvocation"))?;
    let altered = fs::read_to_string(&f.path)?.replace("Final reply", "Other reply");
    fs::write(&f.path, altered)?;
    assert!(receive(f.hook("Stop")).is_err());
    Ok(())
}
