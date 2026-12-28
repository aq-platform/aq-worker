//! Native TUI for the catalog-pinned agy CLI. Only this attempt's bound workspace, model,
//! and root conversation can finish the task. The terminal is never parsed.
use super::{AntigravityPaths, INTERACTIVE_PROMPT, Transcript, login, pty};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    process::Command,
    time::timeout,
};
use zeroize::Zeroizing;

mod records;

pub(super) fn arguments(paths: AntigravityPaths<'_>, model: &str) -> Result<Vec<String>> {
    Ok([
        "--prompt-interactive",
        INTERACTIVE_PROMPT,
        // AQ supplies the container boundary. CLI auto mode needs a nested sandbox
        // and can fall back to asking for permission on a mounted task input.
        "--dangerously-skip-permissions",
        "--disable-slash-commands",
        "--model",
        model,
        "--settings",
        paths
            .settings_file()
            .to_str()
            .context("Antigravity settings path UTF-8")?,
    ]
    .map(str::to_owned)
    .into())
}

pub(super) fn model<'a>(args: &'a str, paths: AntigravityPaths<'_>) -> Result<Option<&'a str>> {
    let argv: Vec<_> = args.lines().collect();
    if argv.first() == Some(&"--input-format") {
        return Ok(None);
    }
    let model = argv
        .windows(2)
        .find(|pair| pair[0] == "--model")
        .map(|pair| pair[1])
        .context("Antigravity launch arguments")?;
    ensure!(
        !model.is_empty()
            && model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && argv == arguments(paths, model)?,
        "Antigravity native argument mismatch"
    );
    Ok(Some(model))
}

// No hook payload in argv, files, stderr or the terminal. The existing Debian
// perl-base dependency supplies the Unix socket client. Acknowledge receipt
// before letting the CLI continue and potentially update the transcript.
const COMMAND: &str = r#"/usr/bin/perl -MIO::Socket::UNIX -e 'my $s=IO::Socket::UNIX->new(Peer=>"$ENV{HOME}/.aq-agy.sock") or exit 1; while (read(STDIN,my $b,8192)) { print $s $b or exit 1 } shutdown($s,1); exit(read($s,my $ack,1)==1 ? 0 : 1)'"#;
const LIMIT: u64 = 1024 * 1024;

fn install(home: &Path) -> Result<UnixListener> {
    let listener = UnixListener::bind(home.join(".aq-agy.sock"))?;
    let write = |name: &str, value: Value| -> Result<()> {
        let file = home.join(name);
        fs::create_dir_all(file.parent().context("Antigravity home")?)?;
        let mut out = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(file)?;
        out.write_all(value.to_string().as_bytes())?;
        Ok(())
    };
    // Match the first-run cache produced with optional sharing unchecked.
    // No account settings or consent requests are sent by this runner.
    write(
        ".gemini/antigravity-cli/cache/onboarding.json",
        json!({
            "consumerOnboardingComplete":true,"enterpriseOnboardingComplete":false,"onboardingComplete":true
        }),
    )?;
    let hook = json!([{"type":"command","command":COMMAND}]);
    write(
        ".gemini/config/hooks.json",
        json!({
            "aq":{"SessionStart":hook, "PostInvocation":hook, "Stop":hook, "PostToolUse":[{"matcher":"^read_file$", "hooks":hook}]}
        }),
    )?;
    Ok(listener)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hook {
    hook_event_name: String,
    model_name: String,
    conversation_id: String,
    root_conversation_id: String,
    transcript_path: PathBuf,
    cwd: PathBuf,
    workspace_paths: Vec<PathBuf>,
    last_user_input: String,
    fully_idle: Option<bool>,
    continuation_active: Option<bool>,
    termination_reason: Option<String>,
    error: Option<String>,
    tool_call: Option<Value>,
    result: Option<String>,
    step_idx: Option<u64>,
}

/// Why the native task-file handshake failed. The codes are stable so the
/// scheduler and supervisors can tell the cases apart in the conclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unconfirmed {
    /// No `PostToolUse` hook reported a `read_file` of the task file.
    NotRead,
    /// The CLI reported a read of the task file that failed or had no line data.
    ReadFailed,
    /// A read was reported, but the transcript has no completed `read_file` at that step.
    Unmatched,
}

impl Unconfirmed {
    fn message(self) -> String {
        let (code, detail) = match self {
            Self::NotRead => (
                "task_file_not_read",
                "the model ended its turn without a read_file of /aq/in/prompt",
            ),
            Self::ReadFailed => (
                "task_file_read_failed",
                "read_file of /aq/in/prompt returned an error or no line data",
            ),
            Self::Unmatched => (
                "task_file_read_unmatched",
                "the reported read_file step is not a completed read in the transcript",
            ),
        };
        format!("Antigravity did not confirm reading the task file: {code} ({detail})")
    }
}

impl Hook {
    // This message goes only to the private failure marker/transcript. The
    // driver's existing secret redaction and 256-byte cap apply before it
    // becomes a conclusion. Never copy whole hook payloads or terminal screens.
    fn failure_message(&self) -> String {
        fn field(value: Option<&str>) -> &str {
            match value {
                None => "absent",
                Some("") => "empty",
                Some(text) => text,
            }
        }
        // The hook already has a 1 MiB input bound. Preserve complete values:
        // clipping or stripping controls before redaction could split a secret.
        format!(
            "Antigravity idle Stop failed: termination_reason={}; error={}",
            field(self.termination_reason.as_deref()),
            field(self.error.as_deref()),
        )
    }

    /// `None` when this is not a read of the task file at all.
    fn task_read(&self) -> Option<Result<u64, Unconfirmed>> {
        let tool = self.tool_call.as_ref()?;
        if tool["name"] != "read_file" || tool["args"]["Path"] != "/aq/in/prompt" {
            return None;
        }
        Some(self.read_lines().ok_or(Unconfirmed::ReadFailed))
    }

    fn read_lines(&self) -> Option<u64> {
        if self.error.as_deref() != Some("") {
            return None;
        }
        // DONE alone can also mean a permission denial. Require a native
        // read response with line data, never text copied from a tool call.
        let mut lines = self.result.as_deref()?.lines();
        let range = lines.next()?.strip_prefix("Showing lines ")?;
        let (shown, total) = range.split_once(" of ")?;
        let (first, last) = shown.split_once('-')?;
        let last = last.parse::<u64>().ok()?;
        let total = total.parse::<u64>().ok()?;
        (first == "1" && last > 0 && last <= total && lines.next()?.starts_with("1: "))
            .then_some(self.step_idx?)
    }

    fn validate(&self, paths: AntigravityPaths<'_>, model: &str) -> Result<()> {
        let id = &self.conversation_id;
        ensure!(
            id.len() == 36
                && id.bytes().enumerate().all(|(n, b)| match n {
                    8 | 13 | 18 | 23 => b == b'-',
                    _ => b.is_ascii_hexdigit(),
                })
                && self.model_name == model
                && self.cwd == paths.workspace
                && self.workspace_paths == [paths.workspace]
                && self.transcript_path
                    == paths
                        .private_home
                        .join(".gemini/antigravity-cli/brain")
                        .join(id)
                        .join(".system_generated/logs/transcript_full.jsonl"),
            "Antigravity hook binding refused"
        );
        Ok(())
    }
}

#[derive(Default)]
struct Session {
    id: Option<String>,
    records: records::Cursor,
    /// The strongest task-file read evidence seen so far.
    read: Option<Unconfirmed>,
}

impl Session {
    fn receive(
        &mut self,
        hook: Hook,
        paths: AntigravityPaths<'_>,
        model: &str,
        stream: &mut Transcript<'_>,
    ) -> Result<Option<Value>> {
        if hook.conversation_id != hook.root_conversation_id {
            return Ok(None);
        }
        hook.validate(paths, model)?;
        let id = &hook.conversation_id;
        if self.id.is_none() {
            ensure!(
                hook.hook_event_name == "SessionStart"
                    && hook.last_user_input == INTERACTIVE_PROMPT,
                "Antigravity task start not confirmed"
            );
            self.id = Some(id.clone());
            let init = json!({"event":"init","conversation_id":id,"init":{"model":model}});
            stream.line(&init.to_string(), Some(&init))?;
        } else {
            ensure!(
                self.id.as_ref() == Some(id)
                    && matches!(
                        hook.hook_event_name.as_str(),
                        "PostInvocation" | "PostToolUse" | "Stop"
                    ),
                "Antigravity root conversation changed"
            );
        }
        if hook.hook_event_name == "PostToolUse" {
            match hook.task_read() {
                Some(Ok(index)) => {
                    self.records.expect_read(index);
                    self.read = Some(Unconfirmed::Unmatched);
                }
                Some(Err(failed)) if self.read.is_none() => self.read = Some(failed),
                _ => {}
            }
            return Ok(None);
        }
        let stopped = hook.hook_event_name == "Stop"
            && hook.fully_idle == Some(true)
            && hook.continuation_active == Some(false);
        self.records
            .read(&hook.transcript_path, id, model, stream)?;
        if !stopped {
            return Ok(None);
        }
        let mut result = json!({"conversation_id":id});
        let mut event = json!({"event":"result"});
        if hook.termination_reason.as_deref() != Some("NO_TOOL_CALL")
            || hook.error.as_deref() != Some("")
        {
            result["status"] = "ERROR".into();
            result["message"] = stream.diagnostic(hook.failure_message()).into();
        } else if !self.records.task_read() {
            let reason = self.read.unwrap_or(Unconfirmed::NotRead);
            result["status"] = "ERROR".into();
            result["message"] = reason.message().into();
            event["aq_subtype"] = super::TASK_FILE_UNCONFIRMED.into();
        } else if let Some(answer) = self
            .records
            .take_final(&hook.transcript_path)?
            .filter(|text| !text.trim().is_empty())
        {
            result["status"] = "SUCCESS".into();
            result["response"] = answer.into();
        } else {
            result["status"] = "ERROR".into();
            result["message"] =
                "Antigravity missing_final_message: no completed planner response".into();
        }
        event["result"] = result;
        Ok(Some(event))
    }
}

/// Answer hooks until the root conversation's idle Stop yields a terminal event.
async fn serve(
    listener: &UnixListener,
    paths: AntigravityPaths<'_>,
    model: &str,
    stream: &mut Transcript<'_>,
) -> Result<Value> {
    let mut session = Session::default();
    loop {
        let (mut client, _) = if session.id.is_none() {
            timeout(Duration::from_secs(90), listener.accept())
                .await
                .context("Antigravity initial hook absent")??
        } else {
            listener.accept().await?
        };
        ensure!(
            client.peer_cred()?.uid() == unsafe { libc::geteuid() },
            "Antigravity hook owner"
        );
        let mut bytes = Zeroizing::new(Vec::new());
        timeout(
            Duration::from_secs(5),
            (&mut client).take(LIMIT + 1).read_to_end(&mut bytes),
        )
        .await
        .context("Antigravity hook timed out")??;
        ensure!(bytes.len() as u64 <= LIMIT, "Antigravity hook too large");
        let hook: Hook = serde_json::from_slice(&bytes)
            .ok()
            .context("Antigravity hook shape")?;
        let terminal = session.receive(hook, paths, model, stream)?;
        client.write_all(b"1").await?;
        if let Some(event) = terminal {
            return Ok(event);
        }
    }
}

pub(super) async fn run(
    command: Command,
    paths: AntigravityPaths<'_>,
    model: &str,
    login: Option<&login::Login>,
    capability: Option<&str>,
    stream: &mut Transcript<'_>,
) -> Result<(ExitStatus, Option<Value>)> {
    let listener = install(paths.private_home)?;
    let mut result = None;
    let stop = async {
        result = Some(serve(&listener, paths, model, stream).await?);
        Ok(())
    };
    let status = pty::run(command, paths.private_home, login, capability, stop).await?;
    if let Some(event) = &result {
        if let Some(key) = capability {
            ensure!(
                !super::json_holds_token(event, &[key]),
                "Antigravity result withheld due to a proxy capability"
            );
        }
        if !status.success() && event["result"]["status"] == "SUCCESS" {
            result = None;
        }
    }
    Ok((status, result))
}

#[cfg(test)]
mod tests;
