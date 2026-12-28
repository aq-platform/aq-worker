//! The harness the node driver runs in a docker-local sandbox, and the secrets of a
//! Codex or OpenCode ChatGPT login that must never leave it.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Claude is the default and is never written to the driver configuration, so a
/// Claude configuration keeps its bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverHarness {
    #[default]
    Claude,
    Codex,
    #[serde(rename = "opencode")]
    OpenCode,
    Antigravity,
}
/// The deterministic test harness: Claude's docker-local recipe run with the
/// template image's own CLI (a scripted agent in test templates). It has no
/// catalog entry, so no bundle, and a node is offered it only when its native
/// configuration declares it.
pub const FIXTURE_HARNESS: &str = "fixture";
/// The harnesses that run Claude's recipe.
pub fn runs_claude_recipe(harness: &str) -> bool {
    matches!(harness, "claude" | FIXTURE_HARNESS)
}
/// The offered manifest's `harness.harness` to the harness this node launches.
/// Codex and OpenCode need the node's configuration of them; anything else is refused.
pub fn select_harness(
    harness: &str,
    codex: bool,
    opencode: bool,
    antigravity: bool,
) -> Result<DriverHarness> {
    match harness {
        "claude" | FIXTURE_HARNESS => Ok(DriverHarness::Claude),
        "codex" if codex => Ok(DriverHarness::Codex),
        "codex" => anyhow::bail!("this docker-local node has no Codex harness configured"),
        "opencode" if opencode => Ok(DriverHarness::OpenCode),
        "opencode" => anyhow::bail!("this docker-local node has no OpenCode harness configured"),
        "antigravity" if antigravity => Ok(DriverHarness::Antigravity),
        "antigravity" => {
            anyhow::bail!("this docker-local node has no Antigravity harness configured")
        }
        other => anyhow::bail!("docker-local harness {other:?} is not supported"),
    }
}

impl DriverHarness {
    pub fn is_claude(&self) -> bool {
        *self == Self::Claude
    }
    /// The transcript file beside the driver configuration.
    pub fn transcript_file(&self) -> &'static str {
        match self {
            Self::Claude => "claude.jsonl",
            Self::Codex => "codex.jsonl",
            Self::OpenCode => "opencode.jsonl",
            Self::Antigravity => "antigravity.jsonl",
        }
    }
    /// Where the harness writes its session transcripts inside the sandbox: Claude's
    /// project directory of `/aq/work` in its config directory `/aq/home`, Codex's
    /// `sessions` in its `CODEX_HOME` `/aq/home/codex`, and the `--format json` event
    /// stream the OpenCode runner keeps in `events` of its `HOME` `/aq/home/opencode`.
    /// The only part of the private harness home the node mounts.
    pub fn transcript_dir(&self) -> &'static str {
        match self {
            Self::Claude => "/aq/home/projects/-aq-work",
            Self::Codex => "/aq/home/codex/sessions",
            Self::OpenCode => "/aq/home/opencode/events",
            Self::Antigravity => "/aq/events/antigravity",
        }
    }
    /// The leased login file inside the sandbox, which the harness refreshes in place:
    /// Codex's `$CODEX_HOME/auth.json`, OpenCode's `$XDG_DATA_HOME/opencode/auth.json`.
    pub fn login_file(&self) -> Option<&'static str> {
        match self {
            Self::Claude => None,
            Self::Codex => Some("/aq/home/codex/auth.json"),
            Self::OpenCode => Some("/aq/home/opencode/data/opencode/auth.json"),
            Self::Antigravity => Some(aq_agent_channel::login::antigravity::FILE),
        }
    }
    /// The secrets of this harness's login material (the parsed Claude token, or a
    /// shape-checked `auth.json`) that must never leave the sandbox.
    pub fn login_secrets(&self, login: &[u8]) -> Result<Vec<Zeroizing<Vec<u8>>>> {
        match self {
            Self::Antigravity if aq_agent_channel::login::antigravity::is_login(login) => {
                Ok(aq_agent_channel::login::antigravity::Login::parse(login)?.secrets())
            }
            Self::Claude | Self::Antigravity => Ok(vec![Zeroizing::new(login.to_vec())]),
            Self::Codex => codex_login_tokens(login),
            Self::OpenCode => opencode_login_tokens(login),
        }
    }
    /// The harness's name in the conclusion line (`Codex exit 0`).
    pub fn label(&self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::Antigravity => "Antigravity",
        }
    }
}

/// The id, access and refresh tokens of a ChatGPT login document (`auth.json`),
/// each refused wherever it would leave the sandbox. The caller validates the
/// document's shape first.
pub fn codex_login_tokens(auth: &[u8]) -> Result<Vec<Zeroizing<Vec<u8>>>> {
    let parsed: serde_json::Value = serde_json::from_slice(auth).context("Codex login JSON")?;
    let tokens = ["id_token", "access_token", "refresh_token"].map(|name| {
        parsed["tokens"][name]
            .as_str()
            .filter(|t| !t.is_empty())
            .map(|t| Zeroizing::new(t.as_bytes().to_vec()))
            .context("Codex login token absent")
    });
    tokens.into_iter().collect()
}

/// The access and refresh tokens of an OpenCode ChatGPT login (`auth.json`).
/// An empty credential store (`{}`, the Ollama route's material) holds none.
pub fn opencode_login_tokens(auth: &[u8]) -> Result<Vec<Zeroizing<Vec<u8>>>> {
    let parsed: serde_json::Value = serde_json::from_slice(auth).context("OpenCode login JSON")?;
    if parsed == serde_json::json!({}) {
        return Ok(Vec::new());
    }
    let tokens = ["access", "refresh"].map(|name| {
        parsed["openai"][name]
            .as_str()
            .filter(|t| !t.is_empty())
            .map(|t| Zeroizing::new(t.as_bytes().to_vec()))
            .context("OpenCode login token absent")
    });
    tokens.into_iter().collect()
}

/// Where the harness's stop hook leaves the hook JSON of a finished turn.
pub const STOP_MARKER: &str = "/aq/out/stop.json";
/// The stop hook command: the hook JSON (stdin) atomically replaces the marker.
pub const STOP_HOOK: &str = include_str!("claude-stop.sh");
const PROCESS_WAIT_HOOK: &str = include_str!("claude-process-wait.sh");

/// Fixed in-sandbox runner of interactive Claude Code (I4a pattern). Public
/// configuration, no secret. Claude runs on the container's terminal, which the
/// node driver attaches to its pane; the startup dialogs (onboarding, workspace
/// trust, bypass-mode confirmation) are answered in the private home beforehand.
pub const CLAUDE_RUNNER: &str = r#"set -uo pipefail
umask 077
in=/aq/in; out=/aq/out; m=/aq/private/material
mkdir -p "$out"
[ -s "$m" ] || { echo "aq-runner: material missing"; exit 90; }
token="$(cat "$m")"; rm -f "$m"
[ -e "$m" ] && { echo "aq-runner: material not wiped"; exit 91; }
while IFS= read -r kv; do [ -n "$kv" ] && export "$kv"; done < "$in/env"
mkdir -p "$HOME" && cp "$in/settings.json" "$HOME/settings.json" || exit 92
printf '%s' '{"hasCompletedOnboarding":true,"bypassPermissionsModeAccepted":true,"projects":{"/aq/work":{"hasTrustDialogAccepted":true,"hasCompletedProjectOnboarding":true}}}' > "$HOME/.claude.json" || exit 92
set --; while IFS= read -r a; do set -- "$@" "$a"; done < "$in/args"
exe="$(cat "$in/executable")"
prompt="$(cat "$in/prompt")"
[ "${#prompt}" -le 30000 ] || prompt="Your task is in the file $in/prompt. Read all of it now and carry it out."
cd /aq/work || exit 93
echo "aq-runner: claude $("$exe" --version 2>/dev/null) uid=$(id -u) capeff=$(awk '/^CapEff:/ {print $2}' /proc/self/status) nnp=$(awk '/^NoNewPrivs:/ {print $2}' /proc/self/status)"
CLAUDE_CODE_OAUTH_TOKEN="$token" IS_SANDBOX=1 TERM=xterm-256color "$exe" "$@" -- "$prompt"
rc=$?
unset token
echo "$rc" > "$out/rc"
login_file=false; [ -e "$HOME/.credentials.json" ] && login_file=true
echo "aq-runner: claude exit $rc login_file=$login_file"
exit "$rc"
"#;

/// Fixed in-sandbox runner of headless OpenCode (`opencode run --format json --pure`).
/// Public configuration, no secret. The leased login goes to the private home's
/// `$XDG_DATA_HOME/opencode/auth.json` (0600) and the C6a `opencode.json` to
/// `$OPENCODE_CONFIG`; the prompt is on stdin, the JSON events go to the terminal and
/// to the transcript directory. When OpenCode exits 0, its last `text` or `error`
/// event becomes the stop marker (`stop_stream` reads it); otherwise there is none.
pub const OPENCODE_RUNNER: &str = r#"set -uo pipefail
umask 077
in=/aq/in; out=/aq/out; m=/aq/private/material
mkdir -p "$out"
[ -s "$m" ] || { echo "aq-runner: material missing"; exit 90; }
while IFS= read -r kv; do [ -n "$kv" ] && export "$kv"; done < "$in/env"
[ -n "${HOME:-}" ] && [ -n "${XDG_DATA_HOME:-}" ] && [ -n "${OPENCODE_CONFIG:-}" ] || { echo "aq-runner: OpenCode home unset"; exit 92; }
auth="$XDG_DATA_HOME/opencode/auth.json"; events="$HOME/events/run.jsonl"
mkdir -p "$XDG_DATA_HOME/opencode" "$HOME/events" && cp "$in/settings.json" "$OPENCODE_CONFIG" || exit 92
cp "$m" "$auth" && chmod 0600 "$auth" || exit 92
rm -f "$m"
[ -e "$m" ] && { echo "aq-runner: material not wiped"; exit 91; }
set --; while IFS= read -r a; do set -- "$@" "$a"; done < "$in/args"
exe="$(cat "$in/executable")"
cd /aq/work || exit 93
echo "aq-runner: opencode $("$exe" --version 2>/dev/null) uid=$(id -u) capeff=$(awk '/^CapEff:/ {print $2}' /proc/self/status) nnp=$(awk '/^NoNewPrivs:/ {print $2}' /proc/self/status)"
"$exe" "$@" < "$in/prompt" | tee "$events"
rc=${PIPESTATUS[0]}
echo "$rc" > "$out/rc"
if [ "$rc" -eq 0 ]; then
  grep -E '^\{"type":"(text|error)"' "$events" | tail -n 1 > "$out/stop.tmp"
  [ -s "$out/stop.tmp" ] && mv "$out/stop.tmp" "$out/stop.json"
fi
echo "aq-runner: opencode exit $rc"
exit "$rc"
"#;

/// Appended to the startup context inside the sandbox.
pub const RUNNER_NOTE: &str = "\n\nRunner note (docker-local sandbox): AQ_AGENT_RESULT_DIR and AQ_AGENT_RESULT_COMMAND are not available here. Do not write request.json or run the \
result client. The node runner submits your final message as the AQ result claim and ends this session when your turn ends. A background build or test does not resume a finished session. Run checks in the foreground or wait on the original background task ID and read its exit status. Polling process names can match the monitor itself. Continue the task after reading the result. End with exactly one line: Changes: ...; Checks: exact commands \
and outcomes; Limits: ... (write Changes: none when you changed no file), and above it one line Outcome: done, or Outcome: blocked when you could not \
do the task. Your worktree is retained as is: keep build outputs out of it (for a Rust crate add a .gitignore with /target, or run cargo clean).\n";
/// Appended after [`RUNNER_NOTE`]: the one supported way to capture a web page
/// in a docker-local sandbox (the opt-in `playwright` project environment,
/// `.aq/environments/playwright.md`). What to capture comes from the server.
pub const CAPTURE_NOTE: &str = "To capture a web page you built (a screenshot the task asks for): \
only a sandbox built from the playwright project environment has a browser, headless Chromium under /opt/aq-browser; \
elsewhere there is none, and one downloaded at run time cannot start because its system libraries are missing. \
There, serve the page from /aq/work on 127.0.0.1 and run: PLAYWRIGHT_BROWSERS_PATH=/opt/aq-browser/browsers \
/opt/aq-browser/node_modules/.bin/playwright screenshot --full-page http://127.0.0.1:PORT/ /tmp/capture/page.png \
(a PNG). A video needs a Playwright script with recordVideo, which writes WebM, not MP4. Keep captures under /tmp \
unless the task asks you to commit them.\n";
/// Appended when the attempt has an agent channel.
pub const CHANNEL_NOTE: &str = "Reach AQ through the Unix socket in AQ_CHANNEL; no credential is needed or accepted. \
List permitted commands with `curl --fail-with-body --silent --show-error --unix-socket \
\"${AQ_CHANNEL#unix:}\" http://aq/api/v1/commands`. To call a listed command, POST its JSON parameters \
to `http://aq/api/v1/commands/<command>` through the same socket with Content-Type: application/json. \
If the aq CLI is installed, `aq commands` lists the same permitted commands.\n";

/// Instructions for the Claude and Codex harnesses that share the agent channel.
pub const SUSPENSION_NOTE: &str = "\nWhile waiting for an AQ owner question, keep the original question open. \
Between checks for the answer, run `/opt/aq/bin/aq-worker harness-checkpoint --wait-id <AQ wait UUID>` \
with your own summary JSON on stdin. The summary has `text` (progress, next action, and original question or approval identity), \
`context_references` (retained artifact references), and `pending_operation_ids` (unresolved AQ \
effect operation UUIDs). Use empty arrays only when there are no corresponding references or effects. \
Omit secrets. If there is no matching request, continue waiting on the same question. A refused \
submission can mean input raced the checkpoint, so account for new input before trying again. \
An accepted submission keeps the command running until the worker parks the attempt. Do not answer, cancel, recreate, \
or resolve the owner's question.\n";

/// Instructions for the Claude and Codex harnesses that share the agent channel.
pub const SUSPENSION_NOTE: &str = "\nWhile waiting for an AQ owner question, keep the original question open. \
Between checks for the answer, run `/opt/aq/bin/aq-worker harness-checkpoint --wait-id <AQ wait UUID>` \
with your own summary JSON on stdin. The summary has `text` (progress, next action, and original question or approval identity), \
`context_references` (retained artifact references), and `pending_operation_ids` (unresolved AQ \
effect operation UUIDs). Use empty arrays only when there are no corresponding references or effects. \
Omit secrets. If there is no matching request, continue waiting on the same question. A refused \
submission can mean input raced the checkpoint, so account for new input before trying again. \
An accepted submission keeps the command running until the worker parks the attempt. Do not answer, cancel, recreate, \
or resolve the owner's question.\n";

/// The print-mode arguments the unattended Claude recipe starts with.
const CLAUDE_PRINT: [&str; 6] = [
    "-p",
    "--output-format",
    "stream-json",
    "--verbose",
    "--input-format",
    "text",
];
/// Turns the unattended container recipe (print mode, `settings.json` with all
/// hooks disabled) into the interactive TUI for the docker-local sandbox: the
/// print-mode arguments go (the runner gives the prompt as the last argument),
/// the bypass-mode confirmation dialog is answered, and the hooks report the end
/// of the turn and catch Bash monitors that would wait for themselves.
pub fn claude_interactive(arguments: &mut Vec<String>, settings: &[u8]) -> Result<String> {
    anyhow::ensure!(
        arguments.len() > 6 && arguments[..6] == CLAUDE_PRINT,
        "closed Claude print-mode recipe changed"
    );
    arguments.drain(..6);
    arguments.retain(|a| a != "--no-session-persistence");
    let mut value: serde_json::Value = serde_json::from_slice(settings)?;
    let object = value.as_object_mut().context("Claude settings object")?;
    anyhow::ensure!(
        object.remove("disableAllHooks").is_some() && !object.contains_key("hooks"),
        "closed Claude settings changed"
    );
    let hook = serde_json::json!([{ "hooks": [{ "type": "command", "command": STOP_HOOK }] }]);
    object.insert("skipDangerousModePermissionPrompt".into(), true.into());
    object.insert(
        "hooks".into(),
        serde_json::json!({
            "Stop": hook, "StopFailure": hook,
            "PreToolUse": [{"matcher":"Bash","hooks":[{"type":"command","command":PROCESS_WAIT_HOOK}]}]
        }),
    );
    Ok(serde_json::to_string_pretty(&value)?)
}

/// A checked runner may refuse before a CLI starts or reads its login. Report
/// its digest diagnostic through the same driver path that claims other failures.
pub fn checked_stop_stream(
    marker: Option<&[u8]>,
    harness: DriverHarness,
) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(value) =
        marker.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
    else {
        return Ok(None);
    };
    if value["type"] == "aq-harness-bundle-digest-mismatch" {
        let sha =
            |digest: &str| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
        if let (Some(expected), Some(actual)) =
            (value["expected"].as_str(), value["actual"].as_str())
            && sha(expected)
            && sha(actual)
            && expected != actual
        {
            anyhow::bail!(
                "harness bundle {} digest mismatch: expected {expected}, actual {actual}; restore using packaging/worker/restore-harness.py",
                harness.label()
            );
        }
        return Ok(None);
    }
    Ok(stop_marker_stream(&value))
}

/// The final-result stream of an interactive turn, from the stop hook's JSON:
/// Claude's `Stop`/`StopFailure` hook input, Codex's `notify` payload or OpenCode's
/// last `text` or `error` event (`OPENCODE_RUNNER`). One
/// `result` event in the shape `proven_success` and `conclusion` read; a failed
/// turn is an error result. None: no (whole) marker yet.
pub fn stop_stream(marker: &[u8]) -> Option<Vec<u8>> {
    stop_marker_stream(&serde_json::from_slice(marker).ok()?)
}

fn stop_marker_stream(hook: &serde_json::Value) -> Option<Vec<u8>> {
    if hook["type"] == "result" {
        return Some(format!("{hook}\n").into_bytes());
    }
    let opencode = hook["type"]
        .as_str()
        .filter(|t| matches!(*t, "text" | "error"));
    let failed = hook["hook_event_name"] == "StopFailure" || opencode == Some("error");
    let mut line = serde_json::json!({
        "type": "result",
        "subtype": if failed { "error" } else { "success" },
        "is_error": failed,
    });
    let errors = [
        hook["error"]["data"]["message"].as_str(),
        hook["error"]["message"].as_str(),
        hook["error_message"].as_str(),
        hook["error_details"].as_str(),
        hook["error"].as_str(),
    ];
    let assistant = [
        hook["last_assistant_message"].as_str(),
        hook["last-assistant-message"].as_str(),
        hook["part"]["text"]
            .as_str()
            .filter(|_| opencode == Some("text")),
    ];
    let text = errors
        .into_iter()
        .filter(|_| failed)
        .chain(assistant)
        .flatten()
        .find(|s| !s.trim().is_empty());
    // Codex also notifies for its own thread-title turn (`{"title":"..."}`): not the agent's turn.
    let title = |t: &str| {
        serde_json::from_str::<serde_json::Value>(t).is_ok_and(|v| v["title"].is_string())
    };
    if text.is_some_and(title) {
        return None;
    }
    if let Some(text) = text {
        line["result"] = text.into();
    }
    Some(format!("{line}\n").into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{final_text, proven_success};
    #[test]
    fn channel_note_works_without_an_installed_cli() {
        assert!(!CHANNEL_NOTE.contains("/opt/aq/bin/aq"));
        assert!(CHANNEL_NOTE.contains("${AQ_CHANNEL#unix:}"));
        assert!(CHANNEL_NOTE.contains("--unix-socket"));
        assert!(CHANNEL_NOTE.contains("http://aq/api/v1/commands"));
        assert!(CHANNEL_NOTE.contains("Content-Type: application/json"));
    }

    #[test]
    fn rejects_a_self_matching_background_monitor_without_interfering_with_other_waits() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        for (command, expected) in [
            (
                r#"until ! pgrep -f "cargo test -p aq-server --test it_server" >/dev/null; do sleep 5; done; cat result"#,
                2,
            ),
            (
                r#"sed -i 's/before;after/edited/' guide; until ! pgrep -f "cargo clippy" >/dev/null; do sleep 5; done; cat log"#,
                2,
            ),
            (
                "echo edit\nuntil ! pgrep -f 'cargo test'; do sleep 5; done",
                2,
            ),
            (
                r#"echo "document; while pgrep -f 'cargo test'; do sleep 1; done""#,
                0,
            ),
            (
                "cat <<EOF\nwhile pgrep -f 'cargo test'; do sleep 1; done\nEOF",
                0,
            ),
            (
                "echo ok # ; while pgrep -f 'cargo test'; do sleep 1; done",
                0,
            ),
            ("while pgrep -f 'cargo test'; do sleep 1; done", 2),
            ("while pgrep -A -f 'cargo test'; do sleep 1; done", 0),
            ("while pgrep -f '[c]argo test'; do sleep 1; done", 0),
            ("while pgrep -f 'cargo test'; do sleep 1; break; done", 0),
            ("pgrep -f 'cargo test'", 0),
            ("wait $build_pid", 0),
        ] {
            let mut hook = Command::new("sh")
                .args(["-c", PROCESS_WAIT_HOOK])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let input = serde_json::json!({"tool_input":{"command":command}}).to_string();
            hook.stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let result = hook.wait_with_output().unwrap();
            assert_eq!(result.status.code(), Some(expected), "{command}");
            if expected == 2 {
                assert!(
                    String::from_utf8(result.stderr)
                        .unwrap()
                        .contains("original background task")
                );
            }
        }
    }

    #[test]
    fn claude_stop_keeps_pending_checks_in_the_same_session() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("stop.json");
        let script = STOP_HOOK.replace("/aq/out", dir.path().to_str().unwrap());
        let run = |event: &str, text: &str, continued: bool, pending: bool| {
            let tasks = if pending {
                vec![serde_json::json!({"type":"shell","status":"running"})]
            } else {
                vec![]
            };
            let input = serde_json::json!({"hook_event_name":event,"last_assistant_message":text,
                "stop_hook_active":continued,"background_tasks":tasks});
            let mut child = Command::new("sh")
                .args(["-c", &script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.to_string().as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            if marker.exists() {
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&std::fs::read(&marker).unwrap())
                        .unwrap(),
                    input
                );
                std::fs::remove_file(&marker).unwrap();
                return "recorded";
            }
            if out.stdout.is_empty() {
                return "waiting";
            }
            let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(reply["decision"], "block");
            "continue"
        };
        assert_eq!(run("Stop", "Waiting for clippy", false, true), "continue");
        assert_eq!(run("Stop", "Waiting for clippy", true, true), "waiting");
        assert_eq!(run("Stop", "Still incomplete", true, false), "recorded");
        assert_eq!(run("Stop", "Changes: none", false, false), "recorded");
        assert_eq!(run("Stop", "Outcome: blocked", false, true), "recorded");
        assert_eq!(run("StopFailure", "Runner failed", false, true), "recorded");
    }

    #[test]
    fn a_finished_turn_is_the_result_and_a_failed_turn_is_not_a_success() {
        let done = "Done.\nOutcome: done\nChanges: none; Checks: none; Limits: none";
        let claude = serde_json::json!({"hook_event_name":"Stop","stop_hook_active":false,"last_assistant_message":done});
        let stream = stop_stream(claude.to_string().as_bytes()).unwrap();
        assert_eq!(final_text(&stream).as_deref(), Some(done));
        assert_eq!(proven_success(&stream, Some(0), &[]), Ok(()));
        let codex = serde_json::json!({"type":"agent-turn-complete","last-assistant-message":done});
        assert_eq!(stop_stream(codex.to_string().as_bytes()).unwrap(), stream);
        let failed =
            serde_json::json!({"hook_event_name":"StopFailure","last_assistant_message":done});
        let stream = stop_stream(failed.to_string().as_bytes()).unwrap();
        assert_eq!(
            proven_success(&stream, Some(0), &[]),
            Err("final result is not a success")
        );
        assert_eq!(
            stop_stream(b"{\"hook_event_name\":\"St"),
            None,
            "half written"
        );
        let title = serde_json::json!({"type":"agent-turn-complete","last-assistant-message":"{\"title\":\"Append a line\"}"});
        assert_eq!(
            stop_stream(title.to_string().as_bytes()),
            None,
            "the title turn"
        );
    }
    #[test]
    fn opencode_text_event_is_the_result_and_an_error_event_is_not_a_success() {
        let done = "Fixed.\nOutcome: done\nChanges: none; Checks: none; Limits: none";
        let text = serde_json::json!({"type":"text","sessionID":"ses_1","part":{"type":"text","text":done}});
        let stream = stop_stream(text.to_string().as_bytes()).unwrap();
        assert_eq!(final_text(&stream).as_deref(), Some(done));
        assert_eq!(proven_success(&stream, Some(0), &[]), Ok(()));
        let error = serde_json::json!({"type":"error","error":{"name":"APIError"}});
        let stream = stop_stream(error.to_string().as_bytes()).unwrap();
        assert!(proven_success(&stream, Some(0), &[]).is_err());
        // Another event's `part.text` is not a final message.
        let tool = serde_json::json!({"type":"tool_use","part":{"text":done}});
        let stream = stop_stream(tool.to_string().as_bytes()).unwrap();
        assert!(final_text(&stream).is_none());
    }
    #[test]
    fn opencode_login_secrets_are_its_access_and_refresh_tokens() {
        let token = |name: &str| format!("fixture-{name}-{}", "q".repeat(24));
        let auth = serde_json::json!({"openai":{"type":"oauth","access":token("access"),
            "refresh":token("refresh"),"expires":1,"accountId":"acct"}});
        let secrets = DriverHarness::OpenCode
            .login_secrets(auth.to_string().as_bytes())
            .unwrap();
        let secrets: Vec<&[u8]> = secrets.iter().map(|s| s.as_slice()).collect();
        assert_eq!(
            secrets,
            [token("access").as_bytes(), token("refresh").as_bytes()]
        );
        assert!(
            DriverHarness::OpenCode
                .login_secrets(b"{}")
                .unwrap()
                .is_empty()
        );
        assert!(
            DriverHarness::OpenCode
                .login_secrets(br#"{"openai":{}}"#)
                .is_err()
        );
        assert_eq!(
            DriverHarness::OpenCode.login_file(),
            Some("/aq/home/opencode/data/opencode/auth.json")
        );
        let ok = std::process::Command::new("bash")
            .args(["-n", "-c", OPENCODE_RUNNER])
            .status()
            .unwrap();
        assert!(ok.success());
    }
    #[test]
    fn interactive_claude_drops_print_mode_answers_the_dialog_and_hooks_the_turn_end() {
        let mut arguments: Vec<String> = [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "text",
            "--model",
            "m",
            "--permission-mode",
            "bypassPermissions",
            "--setting-sources",
            "user",
            "--settings",
            "/aq/home/settings.json",
            "--strict-mcp-config",
            "--no-session-persistence",
            "--disable-slash-commands",
            "--effort",
            "high",
        ]
        .map(String::from)
        .to_vec();
        let settings = br#"{"permissions":{"defaultMode":"bypassPermissions"},"sandbox":{"enabled":false},"disableAllHooks":true}"#;
        let json = claude_interactive(&mut arguments, settings).unwrap();
        assert_eq!(
            arguments,
            [
                "--model",
                "m",
                "--permission-mode",
                "bypassPermissions",
                "--setting-sources",
                "user",
                "--settings",
                "/aq/home/settings.json",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--effort",
                "high"
            ]
        );
        let s: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(s["permissions"]["defaultMode"], "bypassPermissions");
        assert_eq!(s["skipDangerousModePermissionPrompt"], true);
        assert!(s.get("disableAllHooks").is_none());
        assert_eq!(s["hooks"].as_object().unwrap().len(), 3);
        assert_eq!(s["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(
            s["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            PROCESS_WAIT_HOOK
        );
        for event in ["Stop", "StopFailure"] {
            assert_eq!(s["hooks"][event][0]["hooks"][0]["command"], STOP_HOOK);
        }
        // A recipe that is not the closed print-mode one is refused, not guessed at.
        let mut other = vec!["--model".to_string(); 8];
        assert!(claude_interactive(&mut other, settings).is_err());
        let mut again = arguments.clone();
        assert!(claude_interactive(&mut again, settings).is_err());
    }
    #[test]
    fn claude_runner_is_valid_bash_keeps_the_token_out_of_argv_and_answers_the_dialogs() {
        let ok = std::process::Command::new("bash")
            .args(["-n", "-c", CLAUDE_RUNNER])
            .status()
            .unwrap();
        assert!(ok.success());
        let at = |text: &str| CLAUDE_RUNNER.find(text).unwrap();
        assert!(at("token=\"$(cat \"$m\")\"") < at("rm -f \"$m\""));
        assert!(at("rm -f \"$m\"") < at("CLAUDE_CODE_OAUTH_TOKEN=\"$token\""));
        assert!(at("hasTrustDialogAccepted") < at("CLAUDE_CODE_OAUTH_TOKEN=\"$token\""));
        for absent in [
            "export CLAUDE_CODE_OAUTH_TOKEN",
            "--dangerously-skip-permissions",
            "echo \"$token",
            "stream-json",
            "tee ",
        ] {
            assert!(!CLAUDE_RUNNER.contains(absent), "{absent}");
        }
    }
}
