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
fn compaction_preserves_the_session_and_attributes_usage_to_the_reported_model() -> Result<()> {
    let f = Fixture::new();
    let mut stream = Transcript::new(&f.home, &f.home, None)?;
    let mut session = Session::default();
    let mut receive = |kind| session.receive(f.hook(kind), f.paths(), MODEL, &mut stream);
    receive("SessionStart")?;
    receive("PostToolUse")?;
    f.calls();
    f.add(json!({"step_index":4,"type":"CHECKPOINT","status":"DONE","input_tokens":512039}));
    f.add(
        json!({"step_index":5,"type":"CHECKPOINT","status":"DONE","model":"aux-model",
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
    // No reported model: no attributable counters.
    assert!(checkpoints[0]["step_update"]["usage"].is_null());
    assert_eq!(
        checkpoints[1]["step_update"]["usage"],
        json!({"input_tokens":515884})
    );
    assert_eq!(checkpoints[1]["step_update"]["model"], "aux-model");
    assert_eq!(
        checkpoints[2]["step_update"]["usage"],
        json!({"input_tokens":77})
    );
    assert!(checkpoints[2]["step_update"].get("model").is_none());
    Ok(())
}

#[test]
fn checkpoints_cannot_supply_an_answer_and_another_planner_model_is_not_fatal() -> Result<()> {
    for kind in ["CHECKPOINT", "PLANNER_RESPONSE"] {
        let f = Fixture::new();
        let mut stream = Transcript::new(&f.home, &f.home, None)?;
        let mut session = Session::default();
        let mut receive = |event| session.receive(f.hook(event), f.paths(), MODEL, &mut stream);
        receive("SessionStart")?;
        receive("PostToolUse")?;
        f.calls();
        f.add(
            json!({"step_index":4,"type":kind,"status":"DONE","model":"other-model",
            "input_tokens":9,"content":"summary"}),
        );
        let event = receive("Stop")?.unwrap();
        if kind == "CHECKPOINT" {
            assert_eq!(event["result"]["status"], "ERROR");
            assert!(event["result"].get("response").is_none());
        } else {
            // The step completes the session and its usage is the other model's.
            assert_eq!(event["result"]["response"], "summary");
            let rows = fs::read_to_string(f.home.join(super::super::TRANSCRIPT_FILE))?;
            let step = rows
                .lines()
                .map(serde_json::from_str::<Value>)
                .collect::<serde_json::Result<Vec<_>>>()?
                .into_iter()
                .find(|r| r["step_update"]["step_index"] == 4)
                .unwrap();
            assert_eq!(step["step_update"]["model"], "other-model");
            assert_eq!(step["step_update"]["usage"], json!({"input_tokens":9}));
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
            "error"=>hook.error=Some("provider refused".into()),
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

/// A fake agy: appends transcript records and runs the hook commands installed in
/// `$HOME/.gemini/config/hooks.json` (with their matchers) in the scripted order.
const FAKE_AGY: &str = r#"
use strict; use warnings; use JSON::PP;
my $json = JSON::PP->new->canonical;
open my $h, '<', "$ENV{HOME}/.gemini/config/hooks.json" or die "hooks: $!";
my $hooks = decode_json(do { local $/; <$h> });
open my $script, '<', $ARGV[0] or die "script: $!";
while (my $line = <$script>) {
    my $step = decode_json($line);
    if (exists $step->{append}) {
        open my $t, '>>', $step->{path} or die "transcript: $!";
        print $t $json->encode($step->{append}), "\n";
        close $t or die;
        next;
    }
    my ($event, $payload) = ($step->{hook}, $step->{payload});
    for my $group (values %$hooks) {
        for my $entry (@{$group->{$event} || []}) {
            my @run = ($entry);
            if (exists $entry->{hooks}) {
                next unless ($payload->{toolCall}{name} // '') =~ /$entry->{matcher}/;
                @run = @{$entry->{hooks}};
            }
            for my $hook (@run) {
                open my $p, '|-', 'sh', '-c', $hook->{command} or die "hook: $!";
                print $p $json->encode($payload);
                close $p or die "hook $event refused: $?";
            }
        }
    }
}
"#;

enum Act {
    Append(Value),
    Hook(&'static str, Value),
}

/// Run the fake CLI against the real hook installation and socket server.
async fn fake_cli(f: &Fixture, acts: Vec<Act>) -> Result<(Value, Value)> {
    let listener = install(&f.home)?;
    let script = f.home.join("fake-agy.jsonl");
    let mut lines = String::new();
    for act in acts {
        let step = match act {
            Act::Append(record) => json!({"append":record,"path":f.path}),
            Act::Hook(kind, patch) => {
                let mut payload = serde_json::to_value(f.hook(kind).raw())?;
                for (key, value) in patch.as_object().unwrap() {
                    payload[key] = value.clone();
                }
                json!({"hook":kind,"payload":payload})
            }
        };
        lines.push_str(&format!("{step}\n"));
    }
    fs::write(&script, lines)?;
    let program = f.home.join("fake-agy.pl");
    fs::write(&program, FAKE_AGY)?;
    let mut child = Command::new("/usr/bin/perl")
        .arg(&program)
        .arg(&script)
        .env_clear()
        .env("HOME", &f.home)
        .env("PATH", "/usr/bin:/bin")
        .kill_on_drop(true)
        .spawn()?;
    let mut stream = Transcript::new(&f.home, &f.home, None)?;
    let (event, status) = timeout(Duration::from_secs(30), async {
        tokio::join!(
            serve(&listener, f.paths(), MODEL, &mut stream),
            child.wait()
        )
    })
    .await?;
    let event = event?;
    ensure!(status?.success(), "fake agy failed");
    super::super::finish(&f.home, &f.home, stream, 0, Some(event.clone()))?;
    let marker = serde_json::from_slice(&fs::read(f.home.join("stop.json"))?)?;
    Ok((event, marker))
}

impl Hook {
    /// The wire form the CLI sends on the hook's stdin.
    fn raw(&self) -> Value {
        json!({"hookEventName":self.hook_event_name,"modelName":self.model_name,
            "conversationId":self.conversation_id,"rootConversationId":self.root_conversation_id,
            "transcriptPath":self.transcript_path,"workspacePaths":self.workspace_paths,"cwd":self.cwd,
            "lastUserInput":self.last_user_input,"fullyIdle":self.fully_idle,
            "continuationActive":self.continuation_active,"terminationReason":self.termination_reason,
            "error":self.error,"toolCall":self.tool_call,"result":self.result,"stepIdx":self.step_idx})
    }
}

fn planner_read() -> Value {
    json!({"step_index":1,"type":"PLANNER_RESPONSE","model":MODEL,"status":"DONE",
        "tool_calls":[{"name":"read_file","args":{"Path":"/aq/in/prompt"}}]})
}
fn read_step() -> Value {
    json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"tool-canary"})
}
fn final_step(index: u64) -> Value {
    json!({"step_index":index,"type":"PLANNER_RESPONSE","model":MODEL,"status":"DONE","content":"Final reply"})
}

#[tokio::test]
async fn fake_cli_failed_stop_preserves_reason_in_the_failure_marker() -> Result<()> {
    for (patch, expected) in [
        (
            json!({"terminationReason":"ERROR", "error":"PERMISSION_DENIED: model access refused"}),
            "termination_reason=ERROR; error=PERMISSION_DENIED: model access refused",
        ),
        (
            json!({"error":"UNAVAILABLE: provider unavailable"}),
            "termination_reason=NO_TOOL_CALL; error=UNAVAILABLE: provider unavailable",
        ),
        (
            json!({"terminationReason":"INTERRUPTED", "error":""}),
            "termination_reason=INTERRUPTED; error=empty",
        ),
        (
            json!({"terminationReason":null, "error":null}),
            "termination_reason=absent; error=absent",
        ),
    ] {
        let f = Fixture::new();
        // A launch/provider failure can occur before any task-file read.
        let (event, marker) = fake_cli(
            &f,
            vec![
                Act::Hook("SessionStart", json!({})),
                Act::Hook("Stop", patch),
            ],
        )
        .await?;
        assert_eq!(event["result"]["status"], "ERROR");
        assert_eq!(marker["is_error"], true);
        assert_eq!(marker["subtype"], "error_antigravity_result");
        let message = marker["result"].as_str().unwrap();
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains("task_file_not_read"));
        assert!(marker.get("last_assistant_message").is_none());
    }
    Ok(())
}

#[test]
fn failed_stop_redacts_original_and_refreshed_login_before_publication() -> Result<()> {
    let f = Fixture::new();
    let material = |label: &str| {
        serde_json::to_vec(&json!({
            "auth_method":"consumer", "id_token_email":format!("{label}@example.invalid"),
            "token":{
                "access_token":format!("{label}-access-{}", "x".repeat(32)),
                "refresh_token":format!("{label}-refresh-{}", "y".repeat(32)),
                "token_type":"Bearer", "expiry":"2099-01-01T00:00:00Z"
            }
        }))
        .unwrap()
    };
    let original = login::Login::parse(&material("original"))?;
    let refreshed = material("refreshed");
    let current = login::Login::parse(&refreshed)?;
    let file = f.home.join(login::RELATIVE_FILE);
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&file)?
        .write_all(&refreshed)?;
    let mut stream = Transcript::new(&f.home, &f.home, Some(&original))?;
    let mut session = Session::default();
    session.receive(f.hook("SessionStart"), f.paths(), MODEL, &mut stream)?;
    let markers = [original.markers(), current.markers()].concat();
    let mut stop = f.hook("Stop");
    stop.termination_reason = Some("ERROR".into());
    stop.error = Some(format!("PERMISSION_DENIED: {}", markers.join(" ")));
    let event = session
        .receive(stop, f.paths(), MODEL, &mut stream)?
        .unwrap();
    // A refresh can temporarily leave the login unreadable.
    let saved = f.home.join("saved-login");
    fs::rename(&file, &saved)?;
    assert_eq!(
        stream.diagnostic(markers.join(" ")),
        "Antigravity Stop diagnostic withheld: cannot verify current login"
    );
    fs::rename(saved, &file)?;
    assert_eq!(
        super::super::finish(&f.home, &f.home, stream, 1, Some(event))?,
        1
    );
    let marker = fs::read_to_string(f.home.join("stop.json"))?;
    assert!(marker.contains("PERMISSION_DENIED"));
    assert!(marker.contains("[redacted]"));
    for name in [
        "stop.json",
        super::super::TRANSCRIPT_FILE,
        super::super::ANTIGRAVITY_LOGIN_OBSERVATIONS,
    ] {
        let bytes = fs::read_to_string(f.home.join(name))?;
        assert!(
            markers.iter().all(|marker| !bytes.contains(marker)),
            "{name}"
        );
    }
    let observations =
        fs::read_to_string(f.home.join(super::super::ANTIGRAVITY_LOGIN_OBSERVATIONS))?;
    assert!(!observations.contains("PERMISSION_DENIED"));
    Ok(())
}

#[tokio::test]
async fn fake_cli_confirms_the_task_read_in_either_hook_order() -> Result<()> {
    for late in [false, true] {
        let f = Fixture::new();
        let none = json!({});
        let mut acts = vec![
            Act::Hook("SessionStart", none.clone()),
            Act::Append(planner_read()),
            Act::Append(read_step()),
        ];
        // The CLI may deliver the next PostInvocation, which consumes the
        // flushed tool step, before the PostToolUse hook of that read.
        if late {
            acts.push(Act::Hook("PostInvocation", none.clone()));
        }
        acts.push(Act::Hook("PostToolUse", none.clone()));
        acts.push(Act::Append(final_step(3)));
        acts.push(Act::Hook("PostInvocation", none.clone()));
        acts.push(Act::Hook("Stop", none));
        let (event, marker) = fake_cli(&f, acts).await?;
        assert_eq!(event["result"]["status"], "SUCCESS", "late={late}: {event}");
        assert_eq!(marker, json!({"last_assistant_message":"Final reply"}));
    }
    Ok(())
}

#[tokio::test]
async fn fake_cli_unconfirmed_task_read_has_a_typed_specific_reason() -> Result<()> {
    for (case, code) in [
        ("no_read", "task_file_not_read"),
        ("other_tool", "task_file_not_read"),
        ("read_error", "task_file_read_failed"),
        ("wrong_step", "task_file_read_unmatched"),
    ] {
        let f = Fixture::new();
        let none = json!({});
        let mut acts = vec![Act::Hook("SessionStart", none.clone())];
        let last = match case {
            "no_read" => 1,
            "other_tool" => {
                // e.g. `cat /aq/in/prompt` through run_command: no read_file hook fires.
                acts.push(Act::Append(
                    json!({"step_index":1,"type":"PLANNER_RESPONSE","model":MODEL,
                    "status":"DONE","tool_calls":[{"name":"run_command"}]}),
                ));
                acts.push(Act::Append(read_step()));
                acts.push(Act::Hook(
                    "PostToolUse",
                    json!({"toolCall":{"name":"run_command","args":{}}}),
                ));
                3
            }
            _ => {
                acts.push(Act::Append(planner_read()));
                acts.push(Act::Append(read_step()));
                acts.push(Act::Hook(
                    "PostToolUse",
                    if case == "read_error" {
                        json!({"error":"permission denied"})
                    } else {
                        json!({"stepIdx":1})
                    },
                ));
                3
            }
        };
        acts.push(Act::Append(final_step(last)));
        acts.push(Act::Hook("PostInvocation", none.clone()));
        acts.push(Act::Hook("Stop", none));
        let (event, marker) = fake_cli(&f, acts).await?;
        assert_eq!(event["result"]["status"], "ERROR", "{case}");
        let message = event["result"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("Antigravity did not confirm reading the task file: ")
                && message.contains(code),
            "{case}: {message}"
        );
        assert_eq!(
            marker["subtype"],
            super::super::TASK_FILE_UNCONFIRMED,
            "{case}"
        );
        assert_eq!(marker["is_error"], true);
        assert_eq!(marker["result"], message);
        assert!(
            !marker.to_string().contains("Final reply") && !marker.to_string().contains("canary")
        );
    }
    Ok(())
}
