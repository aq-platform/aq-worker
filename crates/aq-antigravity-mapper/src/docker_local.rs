//! The fixed Antigravity docker-local recipe and in-container runner.
use crate::{
    AntigravityPaths, EXECUTABLE, gemini_proxy, is_capability, login, login_egress,
    validate_settings,
};
use anyhow::{Context, Result, ensure};
use aq_observation_engine::AgyError;
use aq_session_protocol::{ArtifactRef, Digest, HarnessSettings, ModelSettings, Text};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::SocketAddrV4,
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
use zeroize::Zeroizing;

pub const TRANSCRIPT_DIR: &str = "/aq/events/antigravity";
pub use aq_observation_engine::ANTIGRAVITY_TRANSCRIPT_FILE as TRANSCRIPT_FILE;
pub const SOCKET: &str = "gemini.sock";
pub const AUTHORITY: &str = "127.0.0.1:18775";
pub const RUNNER: &str = "exec /opt/aq/bin/aq-worker antigravity-sandbox";
pub const PROFILE: &str = "antigravity-docker-local-result-local-v1";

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

/// The recipe version: [`aq_harness_catalog::BUNDLE_RECIPE_VERSION`] with `provider_records`.
#[cfg(not(feature = "provider_records"))]
pub const RECIPE_VERSION: &str = "1";
#[cfg(feature = "provider_records")]
pub const RECIPE_VERSION: &str = aq_harness_catalog::BUNDLE_RECIPE_VERSION;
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
    #[cfg(feature = "provider_records")]
    aq_harness_catalog::bundle_recipe_body(&mut value);
    value.sort_all_objects();
    value.to_string()
}

pub fn recipe_artifact() -> ArtifactRef {
    ArtifactRef {
        id: Text::new("aq.antigravity-docker-local-result-local-recipe").expect("static id"),
        version: Text::new(RECIPE_VERSION).expect("static version"),
        digest: Digest::of(recipe_body().as_bytes()),
    }
}

pub fn material<T>(materials: &[T]) -> Result<&T> {
    let [material] = materials else {
        anyhow::bail!("Antigravity docker-local requires one exact Google credential lease");
    };
    Ok(material)
}

pub fn read_credential(bytes: Zeroizing<Vec<u8>>) -> Result<Zeroizing<Vec<u8>>> {
    if login::is_login(&bytes) {
        login::Login::parse(&bytes)?;
        Ok(bytes)
    } else {
        Ok(Zeroizing::new(
            gemini_proxy::parse_key(&bytes)?.as_bytes().to_vec(),
        ))
    }
}

pub fn credential_lease(
    token: &[u8],
    lease: impl FnOnce() -> Result<Option<aq_agent_channel::login::LoginLease>>,
) -> Result<Option<aq_agent_channel::login::LoginLease>> {
    if login::is_login(token) {
        return Ok(Some(
            lease()?.context("Antigravity requires a versioned Google login lease")?,
        ));
    }
    Ok(None)
}

pub enum Forwarding {
    Login(login_egress::LoginEgress),
    ApiKey(gemini_proxy::GeminiApiProxy),
}

impl Forwarding {
    pub fn start(
        transcript: Option<&(PathBuf, String)>,
        material_path: &str,
        material_uid: u32,
        material: &mut Zeroizing<Vec<u8>>,
        secrets: &mut Vec<Zeroizing<Vec<u8>>>,
    ) -> Result<Self> {
        let (directory, target) = transcript.context("Antigravity transcript mount absent")?;
        ensure!(
            target == TRANSCRIPT_DIR
                && material_path == "/aq/private/material"
                && material_uid == 0,
            "Antigravity requires the fixed transcript mount and private material path"
        );
        if login::is_login(material) {
            return Ok(Self::Login(login_egress::LoginEgress::start(directory)?));
        }
        let proxy = gemini_proxy::GeminiApiProxy::unix(material, directory, AUTHORITY)?;
        *material = Zeroizing::new(proxy.local_capability().as_bytes().to_vec());
        secrets.push(material.clone());
        Ok(Self::ApiKey(proxy))
    }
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
        private_home: Path::new(login::HOME),
        settings_dir: Path::new("/aq/antigravity-settings"),
    }
}

pub async fn run() -> Result<i32> {
    let root = Path::new("/aq");
    let p = paths();
    fs::create_dir_all(p.private_home.parent().context("Antigravity home parent")?)?;
    run_at(root, p, Path::new(TRANSCRIPT_DIR), AUTHORITY, 443).await
}

/// Runner implementation shared with the fake-CLI test. The production entry
/// point supplies only the fixed, template-owned paths.
pub async fn run_at(
    root: &Path,
    paths: AntigravityPaths<'_>,
    transcript: &Path,
    authority: &str,
    https_port: u16,
) -> Result<i32> {
    let input = root.join("in");
    let output = root.join("out");
    let material = root.join("private/material");
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&material)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.mode() & 0o7777 == 0o600
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.len() <= login::MAX_BYTES as u64,
        "Antigravity private material file refused"
    );
    let mut bytes = Zeroizing::new(Vec::new());
    fs::remove_file(&material)?;
    file.take(login::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let (login, capability) = if login::is_login(&bytes) {
        (Some(login::Login::parse(&bytes)?), None)
    } else {
        let capability = std::str::from_utf8(&bytes)
            .ok()
            .filter(|value| is_capability(value))
            .context("Antigravity proxy capability refused")?;
        (None, Some(capability))
    };
    crate::home::install_with_login(paths, login.as_ref().map(|_| bytes.as_slice()))?;
    fs::create_dir_all(&output)?;
    let mut bridges = JoinSet::new();
    if login.is_some() {
        for (index, (_, ip)) in login_egress::ENDPOINTS.into_iter().enumerate() {
            let listener = TcpListener::bind(SocketAddrV4::new(ip, https_port)).await?;
            bridges.spawn(bridge(
                listener,
                transcript.join(login_egress::SOCKET),
                Some(index as u8),
            ));
        }
    } else {
        let listener = TcpListener::bind(authority).await?;
        bridges.spawn(bridge(listener, transcript.join(SOCKET), None));
    }
    run_cli(
        &input, &output, paths, transcript, authority, capability, login,
    )
    .await
}

async fn bridge(listener: TcpListener, socket: PathBuf, login_route: Option<u8>) -> Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < 16 => {
                let (mut client, _) = accepted?;
                let socket = socket.clone();
                connections.spawn(async move {
                    let mut proxy = UnixStream::connect(socket).await?;
                    if let Some(route) = login_route {
                        proxy.write_u8(route).await?;
                    }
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
    capability: Option<&str>,
    login: Option<login::Login>,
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
    if let Some(capability) = capability {
        env.extend(crate::environment(paths.private_home, &origin, capability)?);
    } else {
        env.extend(crate::base_environment(paths.private_home)?);
        env.retain(|name, _| !name.to_ascii_lowercase().ends_with("_proxy"));
    }
    if let Some(path) = path {
        env.insert("PATH".into(), path);
    }
    let prompt = fs::read_to_string(input.join("prompt"))?;
    let mut stream = Transcript::new(transcript, login.is_some())?;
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
                stream.line(&line)?;
            }
        }
        Ok::<_, std::io::Error>(terminal)
    };
    let diagnostics = async {
        let mut error = None;
        while let Some(line) = stderr.next_line().await? {
            eprintln!("{line}");
            if let Some(status) = AgyError::from_stderr(line.as_bytes()) {
                error = Some(status);
            }
        }
        Ok::<_, std::io::Error>(error)
    };
    let (_, terminal, error, status) = tokio::try_join!(send, record, diagnostics, child.wait())?;
    let rc = status.code().unwrap_or(1);
    let mut terminal = terminal;
    if let Some(event) = terminal.as_mut() {
        if let Some(error) = error {
            event["aq_agy_error"] = serde_json::to_value(error)?;
        }
        stream.line(&event.to_string())?;
    }
    let published = stream.publish(transcript, paths.private_home, login);
    if let Some(event) = terminal {
        let result = &event["result"];
        let marker = if result["status"] == "SUCCESS" {
            let Some(response) = result["response"].as_str().filter(|_| published.is_ok()) else {
                return published.map(|()| rc);
            };
            json!({"last_assistant_message":response})
        } else {
            // The driver redacts this private marker even if the transcript was withheld.
            let message = [
                result["error"]["message"].as_str(),
                result["error"].as_str(),
                result["message"].as_str(),
                result["response"].as_str(),
            ]
            .into_iter()
            .flatten()
            .find(|s| !s.trim().is_empty());
            json!({"hook_event_name":"StopFailure", "error_message":message})
        };
        fs::write(output.join("stop.tmp"), marker.to_string())?;
        fs::rename(output.join("stop.tmp"), output.join("stop.json"))?;
    }
    published?;
    Ok(rc)
}

enum Transcript {
    Live(fs::File),
    // Keep login output private until the final on-disk tokens can be checked.
    Pending(Zeroizing<String>),
}

impl Transcript {
    fn open(directory: &Path) -> std::io::Result<fs::File> {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(TRANSCRIPT_FILE))
    }

    fn new(directory: &Path, login: bool) -> Result<Self> {
        if login {
            Ok(Self::Pending(Zeroizing::default()))
        } else {
            Ok(Self::Live(Self::open(directory)?))
        }
    }

    fn line(&mut self, line: &str) -> std::io::Result<()> {
        match self {
            Self::Live(file) => writeln!(file, "{line}"),
            Self::Pending(buf) => {
                if buf.len() + line.len() + 1 > 8 * 1024 * 1024 {
                    return Err(std::io::Error::other(
                        "Antigravity login transcript exceeded 8 MiB",
                    ));
                }
                buf.push_str(line);
                buf.push('\n');
                Ok(())
            }
        }
    }

    fn publish(self, directory: &Path, home: &Path, original: Option<login::Login>) -> Result<()> {
        if let (Self::Pending(buf), Some(original)) = (self, original) {
            let current = crate::home::read_login(home)?;
            let tokens = [original.tokens(), current.tokens()].concat();
            ensure!(
                !tokens.iter().any(|token| buf.contains(token))
                    && !buf
                        .lines()
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .any(|value| json_holds_token(&value, &tokens)),
                "Antigravity transcript withheld because it contained a login secret"
            );
            Self::open(directory)?.write_all(buf.as_bytes())?;
        }
        Ok(())
    }
}

fn json_holds_token(value: &Value, tokens: &[&str]) -> bool {
    match value {
        Value::String(text) => tokens.iter().any(|token| text.contains(token)),
        Value::Array(items) => items.iter().any(|item| json_holds_token(item, tokens)),
        Value::Object(fields) => fields.iter().any(|(name, value)| {
            tokens.iter().any(|token| name.contains(token)) || json_holds_token(value, tokens)
        }),
        _ => false,
    }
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
