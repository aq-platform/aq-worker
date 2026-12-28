use super::*;

/// A child process writes the file, so this process never holds a writable
/// descriptor to it. A concurrent test's fork would inherit one and make the
/// exec fail with ETXTBSY until that child execs.
pub(crate) fn write_executable(path: &Path, script: &[u8]) {
    use std::io::Write;
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$0\" && chmod 700 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(script).unwrap();
    assert!(child.wait().unwrap().success());
}

fn fake(root: &Path) -> Tmux {
    let executable = root.join("tmux");
    write_executable(
        &executable,
        br##"#!/usr/bin/python3
import json, pathlib, sys
root = pathlib.Path(__file__).parent
args = sys.argv[3:]
statefile = root / 'state'
state = json.loads(statefile.read_text()) if statefile.exists() else {}
command = args[0]
with (root / 'calls').open('a') as log:
    log.write(json.dumps(args) + '\n')
if command == 'new-session':
    if state.get('alive'): sys.exit(1)
    state = {'alive': True, 'instance': args[-1], 'input': ''}
elif command == 'display-message':
    if not state.get('alive'): sys.exit(1)
    print(('supervisor $7 ' if args[-1].startswith('#{session_name}') else '') + state['instance'])
elif command == 'has-session':
    sys.exit(0 if state.get('alive') else 1)
elif command == 'load-buffer':
    operation = args[args.index('-b') + 1]
    assert (root / ('input-' + operation)).read_text() == 'dispatched'
    state['buffer'] = sys.stdin.read()
elif command == 'paste-buffer':
    assert '-p' in args, 'typed lines are bracketed pastes'
    state['input'] += state.pop('buffer')
elif command == 'send-keys':
    assert args[-1] == 'Enter'
    state['input'] += '\n'
elif command == 'kill-session':
    if not (root / 'refuse-stop').exists(): state['alive'] = False
else:
    sys.exit(2)
statefile.write_text(json.dumps(state))
"##,
    );
    Tmux::local(&executable, &root.join("socket"))
}

#[tokio::test]
async fn fake_tmux_start_type_idle_adopt_stop_with_proof() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let tmux = fake(root);
    let marker = root.join("stop.json");
    let instance = Uuid::new_v4();
    let session = Session::start(
        tmux.clone(),
        "supervisor",
        instance,
        Path::new("/aq/in/agent.sh"),
        &marker,
    )
    .await
    .unwrap();
    assert!(session.is_alive().await.unwrap());
    assert!(!session.is_idle().await.unwrap());
    assert!(
        Session::adopt(tmux.clone(), "supervisor", Uuid::new_v4(), &marker)
            .await
            .is_err()
    );
    let operation = Uuid::new_v4();
    assert!(
        session
            .type_line(operation, root, "literal ; $(text)")
            .await
            .unwrap()
    );
    // An ESC could end the bracketed paste early.
    assert!(
        session
            .type_line(Uuid::new_v4(), root, "\x1b[201~")
            .await
            .is_err()
    );
    assert!(
        !session
            .type_line(operation, root, "must not repeat")
            .await
            .unwrap()
    );
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("state")).unwrap()).unwrap();
    assert_eq!(state["input"], "literal ; $(text)\n");
    for event in [
        serde_json::json!({"hook_event_name":"Stop","last_assistant_message":"ready"}),
        serde_json::json!({"hook_event_name":"StopFailure","last_assistant_message":"failed"}),
        serde_json::json!({"type":"agent-turn-complete","last-assistant-message":"ready"}),
    ] {
        std::fs::write(&marker, event.to_string()).unwrap();
        assert!(session.is_idle().await.unwrap());
    }
    std::fs::write(&marker, "{partial").unwrap();
    assert!(!session.is_idle().await.unwrap());
    std::fs::write(
        &marker,
        r#"{"type":"agent-turn-complete","last-assistant-message":"{\"title\":\"title\"}"}"#,
    )
    .unwrap();
    assert!(!session.is_idle().await.unwrap());
    assert!(
        session
            .type_line(Uuid::new_v4(), root, "next")
            .await
            .unwrap()
    );
    assert!(!session.is_idle().await.unwrap());
    let adopted = Session::adopt(tmux.clone(), "supervisor", instance, &marker)
        .await
        .unwrap();
    let proof = adopted.stop().await.unwrap();
    assert_eq!(proof.instance(), instance);
    assert_eq!(proof.target(), "$7");
    assert!(!session.is_alive().await.unwrap());
    assert!(
        Session::adopt(tmux, "supervisor", instance, &marker)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn stop_requires_absence_and_dispatch_failure_is_never_replayed() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let tmux = fake(path);
    let marker = path.join("stop.json");
    let instance = Uuid::new_v4();
    let session = Session::start(
        tmux.clone(),
        "supervisor",
        instance,
        Path::new("/agent.sh"),
        &marker,
    )
    .await
    .unwrap();
    // A marker removal failure happens after durable record, before typing.
    std::fs::create_dir(&marker).unwrap();
    let operation = Uuid::new_v4();
    assert!(
        session
            .type_line(operation, path, "uncertain")
            .await
            .is_err()
    );
    std::fs::remove_dir(&marker).unwrap();
    assert!(
        !session
            .type_line(operation, path, "uncertain")
            .await
            .unwrap()
    );
    std::fs::write(path.join("refuse-stop"), "").unwrap();
    assert!(session.stop().await.is_err());
    assert!(
        Session::adopt(tmux.clone(), "supervisor", instance, &marker)
            .await
            .unwrap()
            .is_alive()
            .await
            .unwrap()
    );
    std::fs::remove_file(path.join("refuse-stop")).unwrap();
    Session::adopt(tmux, "supervisor", instance, &marker)
        .await
        .unwrap()
        .stop()
        .await
        .unwrap();
}

#[test]
fn supervised_recipes_keep_manual_launch_and_add_both_provider_markers() {
    for script in [
        provider::supervised_script(false),
        provider::supervised_script(true),
    ] {
        assert!(
            std::process::Command::new("bash")
                .args(["-n", "-c", &script])
                .status()
                .unwrap()
                .success()
        );
    }
    let claude = provider::supervised_script(false);
    assert!(claude.contains("StopFailure"));
    assert!(claude.contains("acceptEdits"));
    let config =
        provider::supervised_codex_config(&serde_json::json!({"model":"test","reasoning":"high"}))
            .unwrap();
    assert!(config.contains("notify = ["));
    assert!(config.contains("forced_login_method = \"chatgpt\""));
    assert!(config.contains("check_for_update_on_startup = false"));
}

#[test]
fn idle_hooks_atomically_write_claude_and_codex_payloads() {
    use std::{io::Write, process::Stdio};
    let root = tempfile::tempdir().unwrap();
    for codex in [false, true] {
        let payload = if codex {
            serde_json::json!({"type":"agent-turn-complete","last-assistant-message":"ready"})
        } else {
            serde_json::json!({"hook_event_name":"Stop","last_assistant_message":"ready"})
        }
        .to_string();
        let hook = if codex {
            provider::CODEX_NOTIFY
        } else {
            provider::IDLE_HOOK
        }
        .replace("/aq/out", root.path().to_str().unwrap());
        let mut command = std::process::Command::new("sh");
        command.args(["-c", &hook, "notify"]);
        if codex {
            command.arg(&payload);
        }
        let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
        if !codex {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
        }
        assert!(child.wait().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(root.path().join("stop.json")).unwrap(),
            payload
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn local_tmux_session_can_be_observed_read_only_and_stopped() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let script = path.join("agent.sh");
    std::fs::write(&script, "printf 'ready-for-input\\n'\nexec cat\n").unwrap();
    let tmux = Tmux::local(Path::new("/usr/bin/tmux"), &path.join("tmux.sock"));
    let instance = Uuid::new_v4();
    let session = Session::start(
        tmux.clone(),
        "supervisor",
        instance,
        &script,
        &path.join("stop.json"),
    )
    .await
    .unwrap();
    assert!(
        Session::adopt(tmux.clone(), "super", instance, &path.join("stop.json"))
            .await
            .is_err()
    );
    let observer = session.observe(80, 24).await.unwrap();
    let mut output = Vec::new();
    while !output
        .windows(b"ready-for-input".len())
        .any(|w| w == b"ready-for-input")
    {
        output.extend(
            tokio::time::timeout(std::time::Duration::from_secs(5), observer.read())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    drop(observer);
    assert!(session.is_alive().await.unwrap());
    let proof = session.stop().await.unwrap();
    assert_eq!(proof.instance(), instance);
}
