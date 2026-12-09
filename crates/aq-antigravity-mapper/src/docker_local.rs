//! The fixed Antigravity docker-local recipe and in-container runner.
use crate::{AntigravityPaths, EXECUTABLE, is_capability, validate_settings};
use anyhow::{Context, Result, ensure};
use aq_observation_engine::AgyError;
use aq_session_protocol::{ArtifactRef, Digest, HarnessSettings, ModelSettings, Text};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, copy_bidirectional},
    net::{TcpListener, UnixStream},
    process::Command,
    task::JoinSet,
};

pub const TRANSCRIPT_DIR: &str = "/aq/events/antigravity";
pub use aq_observation_engine::ANTIGRAVITY_TRANSCRIPT_FILE as TRANSCRIPT_FILE;
pub const SOCKET: &str = "gemini.sock";
pub const AUTHORITY: &str = "127.0.0.1:18775";
pub const RUNNER: &str = "exec /opt/aq/bin/aq-worker antigravity-sandbox";
pub const PROFILE: &str = "antigravity-1.5.25-docker-local-result-local-v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AntigravityDockerHost {
    pub executable: PathBuf,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AntigravityDockerSettings {
    pub adapter: ArtifactRef,
    pub environment: ArtifactRef,
    pub composite_definition: PathBuf,
    pub executable: PathBuf,
}

impl AntigravityDockerHost {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.executable.to_str() == Some(EXECUTABLE),
            "Antigravity executable must be the pinned template path"
        );
        Ok(())
    }
}

/// The canonical public Definition body emitted by `aq-worker ms1-definitions`.
pub fn recipe_body() -> String {
    let mut value = json!({
        "schema_version": 1,
        "profile": PROFILE,
        "cli_version": crate::ANTIGRAVITY_CLI_VERSION,
        "confinement": "container",
        "runner_digest": Digest::of(RUNNER.as_bytes()),
        "login_delivery": "runner_held_gemini_api_key_v1",
        "result_claim": "node_driver_stream_json_final_message_v1",
        "terminal": "headless_stream_json_v1",
        "workspace": "copy_in_copy_out_v1",
    });
    value.sort_all_objects();
    value.to_string()
}

pub fn recipe_artifact() -> ArtifactRef {
    ArtifactRef {
        id: Text::new("aq.antigravity-docker-local-result-local-recipe").expect("static id"),
        version: Text::new("1").expect("static version"),
        digest: Digest::of(recipe_body().as_bytes()),
    }
}

pub fn material<T>(materials: &[T]) -> Result<&T> {
    let [material] = materials else {
        anyhow::bail!("Antigravity docker-local requires one exact Google API key lease");
    };
    Ok(material)
}

pub fn validate_manifest(manifest: &aq_session_protocol::LaunchManifest) -> Result<()> {
    ensure!(
        !manifest.terminal.input_enabled,
        "Antigravity docker-local requires headless terminal policy"
    );
    validate_settings(&manifest.harness, &manifest.model, true)
}

pub fn arguments(
    harness: &HarnessSettings,
    model: &ModelSettings,
    container: bool,
) -> Result<Vec<String>> {
    validate_settings(harness, model, container)?;
    crate::arguments(model, paths())
}

fn paths() -> AntigravityPaths<'static> {
    AntigravityPaths {
        workspace: Path::new("/aq/work"),
        private_home: Path::new("/aq/home/antigravity"),
        settings_dir: Path::new("/aq/antigravity-settings"),
    }
}

pub async fn run() -> Result<i32> {
    let root = Path::new("/aq");
    let p = paths();
    fs::create_dir_all(p.private_home.parent().context("Antigravity home parent")?)?;
    run_at(root, p, Path::new(TRANSCRIPT_DIR), AUTHORITY).await
}

/// Runner implementation shared with the fake-CLI test. The production entry
/// point supplies only the fixed, template-owned paths.
pub async fn run_at(
    root: &Path,
    paths: AntigravityPaths<'_>,
    transcript: &Path,
    authority: &str,
) -> Result<i32> {
    let input = root.join("in");
    let output = root.join("out");
    let material = root.join("private/material");
    let meta = fs::symlink_metadata(&material)?;
    ensure!(
        meta.is_file()
            && meta.mode() & 0o7777 == 0o600
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.len() == 74,
        "Antigravity proxy capability file refused"
    );
    let capability = fs::read_to_string(&material)?;
    fs::remove_file(&material)?;
    ensure!(
        is_capability(&capability),
        "Antigravity proxy capability refused"
    );
    crate::home::install(paths)?;
    fs::create_dir_all(&output)?;
    let listener = TcpListener::bind(authority).await?;
    let bridge = tokio::spawn(bridge(listener, transcript.join(SOCKET)));
    let result = run_cli(&input, &output, paths, transcript, authority, &capability).await;
    bridge.abort();
    result
}

async fn bridge(listener: TcpListener, socket: PathBuf) -> Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < 16 => {
                let (mut client, _) = accepted?;
                let socket = socket.clone();
                connections.spawn(async move {
                    let mut proxy = UnixStream::connect(socket).await?;
                    copy_bidirectional(&mut client, &mut proxy).await
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn run_cli(
    input: &Path,
    output: &Path,
    paths: AntigravityPaths<'_>,
    transcript: &Path,
    authority: &str,
    capability: &str,
) -> Result<i32> {
    let executable = fs::read_to_string(input.join("executable"))?;
    let args = fs::read_to_string(input.join("args"))?;
    let env = fs::read_to_string(input.join("env"))?;
    let staged: BTreeMap<_, _> = env
        .lines()
        .map(|line| {
            line.split_once('=')
                .context("Antigravity environment shape")
        })
        .collect::<Result<_>>()?;
    validate_environment(staged.keys().copied())?;
    let origin = format!("http://{authority}");
    let mut env: BTreeMap<String, String> = staged
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    let path = env.remove("PATH");
    env.extend(crate::environment(paths.private_home, &origin, capability)?);
    if let Some(path) = path {
        env.insert("PATH".into(), path);
    }
    let prompt = fs::read_to_string(input.join("prompt"))?;
    let mut stream = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(transcript.join(TRANSCRIPT_FILE))?;
    let mut child = Command::new(executable)
        .args(args.lines())
        .env_clear()
        .envs(env)
        .current_dir(paths.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start Antigravity CLI")?;
    let mut stdin = child.stdin.take().context("Antigravity stdin")?;
    let mut stdout = BufReader::new(child.stdout.take().context("Antigravity stdout")?).lines();
    let mut stderr = BufReader::new(child.stderr.take().context("Antigravity stderr")?).lines();
    let send = async move {
        let line = json!({"event":"user","message":{"content":prompt}});
        let result = stdin.write_all(format!("{line}\n").as_bytes()).await;
        match result {
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            Err(error) => Err(error),
            Ok(()) => stdin.shutdown().await,
        }
    };
    let record = async {
        let mut terminal = None;
        while let Some(line) = stdout.next_line().await? {
            // Keep the terminal event until stderr drains so AGY_ERROR arrives with it.
            let event = serde_json::from_str::<Value>(&line).ok();
            if let Some(event) = event.filter(|e| e["event"] == "result") {
                terminal = Some(event);
            } else {
                writeln!(stream, "{line}")?;
            }
        }
        Ok::<_, std::io::Error>(terminal)
    };
    let diagnostics = async {
        let mut error = None;
        while let Some(line) = stderr.next_line().await? {
            if let Some(status) = AgyError::from_stderr(line.as_bytes()) {
                error = Some(status);
            }
        }
        Ok::<_, std::io::Error>(error)
    };
    let (_, terminal, error, status) = tokio::try_join!(send, record, diagnostics, child.wait())?;
    let rc = status.code().unwrap_or(1);
    if let Some(mut event) = terminal {
        if let Some(error) = error {
            event["aq_agy_error"] = serde_json::to_value(error)?;
        }
        writeln!(stream, "{event}")?;
        if rc == 0
            && event["result"]["status"] == "SUCCESS"
            && let Some(response) = event["result"]["response"].as_str()
        {
            fs::write(
                output.join("stop.tmp"),
                json!({"last_assistant_message":response}).to_string(),
            )?;
            fs::rename(output.join("stop.tmp"), output.join("stop.json"))?;
        }
    }
    Ok(rc)
}

pub fn validate_environment<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<()> {
    for name in names {
        ensure!(
            !crate::FORBIDDEN_ENVIRONMENT
                .iter()
                .any(|entry| match entry.strip_suffix('*') {
                    Some(prefix) => name.starts_with(prefix),
                    None => name == *entry,
                }),
            "forbidden Antigravity environment variable {name}"
        );
    }
    Ok(())
}
