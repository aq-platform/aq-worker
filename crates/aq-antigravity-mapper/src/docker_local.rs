//! The fixed Antigravity docker-local recipe and in-container runner.
use crate::{
    AntigravityPaths, EXECUTABLE, gemini_proxy, is_capability, login, login_egress,
    validate_settings,
};
use anyhow::{Context, Result, ensure};
use aq_observation_engine::{ANTIGRAVITY_LOGIN_OBSERVATIONS, AgyError};
use aq_session_protocol::{ArtifactRef, Digest, HarnessSettings, ModelSettings, Text};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{IsTerminal, Read, Write},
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

mod interactive;
mod pty;

pub const INTERACTIVE_PROMPT: &str =
    "Use read_file to read /aq/in/prompt in full and carry out the task in it.";

/// Stop-marker subtype for a native session whose task-file read was not confirmed.
pub const TASK_FILE_UNCONFIRMED: &str = "error_task_file_unconfirmed";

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
    recipe(false)
}
/// The explicit, additional bundle recipe. The original image and bundle
/// references always retain their stream-JSON launch and result behavior.
#[cfg(feature = "provider_records")]
pub fn native_recipe_body() -> String {
    recipe(true)
}

fn recipe(native: bool) -> String {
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
    if native {
        value["terminal"] = json!("native_prompt_interactive_tmux_v1");
        value["result_claim"] = json!("node_driver_session_bound_planner_response_v1");
        value["login_delivery"] = json!("runner_held_google_login_or_gemini_api_key_v1");
        value["transcript"] = json!("attempt_bound_native_session_projection_v1");
    }
    #[cfg(feature = "provider_records")]
    aq_harness_catalog::bundle_recipe_body(&mut value);
    value.sort_all_objects();
    value.to_string()
}

#[cfg(feature = "provider_records")]
pub fn native_recipe_artifact() -> ArtifactRef {
    artifact("3", &native_recipe_body())
}

pub fn recipe_artifact() -> ArtifactRef {
    artifact(RECIPE_VERSION, &recipe_body())
}

fn artifact(version: &str, body: &str) -> ArtifactRef {
    ArtifactRef {
        id: Text::new("aq.antigravity-docker-local-result-local-recipe").expect("static id"),
        version: Text::new(version).expect("static version"),
        digest: Digest::of(body.as_bytes()),
    }
}

/// Use the attempt's verified recipe. Neither model, credentials nor the
/// presence of an installed bundle can upgrade a headless launch.
pub fn launch_arguments(
    selected: &ArtifactRef,
    manifest: &aq_session_protocol::LaunchManifest,
    container: bool,
) -> Result<Vec<String>> {
    #[cfg(feature = "provider_records")]
    if selected == &native_recipe_artifact() {
        return native_arguments(&manifest.harness, &manifest.model, container);
    }
    let catalog = aq_harness_catalog::catalog()
        .harness("antigravity")
        .context("missing Antigravity catalog")?;
    let matches = |r: &aq_harness_catalog::ArtifactRef| {
        selected.id.as_str() == r.id
            && selected.version.as_str() == r.version
            && selected.digest.as_str() == r.digest
    };
    ensure!(
        matches(&catalog.recipe)
            || cfg!(feature = "provider_records") && matches(&catalog.bundle_recipe),
        "unsupported Antigravity recipe"
    );
    arguments(&manifest.harness, &manifest.model, container)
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
        "Antigravity docker-local requires disabled manifest input; owner tmux access is separate"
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

pub fn native_arguments(
    harness: &HarnessSettings,
    model: &ModelSettings,
    container: bool,
) -> Result<Vec<String>> {
    validate_settings(harness, model, container)?;
    interactive::arguments(paths(), model.model.as_str())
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
    let args = fs::read_to_string(input.join("args"))?;
    let native = interactive::model(&args, paths)?;
    crate::home::install_with_login(
        paths,
        login.as_ref().map(|_| bytes.as_slice()),
        native.is_some(),
    )?;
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
        (&input, &args, native),
        &output,
        paths,
        transcript,
        authority,
        capability,
        login,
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
    (input, args, native): (&Path, &str, Option<&str>),
    output: &Path,
    paths: AntigravityPaths<'_>,
    transcript: &Path,
    authority: &str,
    capability: Option<&str>,
    login: Option<login::Login>,
) -> Result<i32> {
    let executable = fs::read_to_string(input.join("executable"))?;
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
    let mut stream = Transcript::new(transcript, paths.private_home, login.as_ref())?;
    let mut command = Command::new(executable);
    command
        .args(args.lines())
        .env_clear()
        .envs(env)
        .current_dir(paths.workspace);
    let (status, terminal) = if let Some(model) = native {
        ensure!(
            input == Path::new("/aq/in"),
            "unexpected Antigravity task location"
        );
        let prompt = fs::File::open(input.join("prompt"))?.metadata()?;
        ensure!(
            prompt.is_file() && prompt.len() > 0,
            "missing Antigravity task"
        );
        interactive::run(
            command,
            paths,
            model,
            login.as_ref(),
            capability,
            &mut stream,
        )
        .await?
    } else {
        let prompt = fs::read_to_string(input.join("prompt"))?;
        headless(command, prompt, paths, login.as_ref(), &mut stream).await?
    };
    finish(
        output,
        transcript,
        stream,
        status.code().unwrap_or(1),
        terminal,
    )
}

async fn headless(
    mut command: Command,
    prompt: String,
    paths: AntigravityPaths<'_>,
    login: Option<&login::Login>,
    stream: &mut Transcript<'_>,
) -> Result<(std::process::ExitStatus, Option<Value>)> {
    let mut child = command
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
        let pane = std::io::stdout();
        let mut progress = pane.is_terminal().then(TerminalProgress::default);
        while let Some(line) = stdout.next_line().await? {
            // Keep the terminal event until stderr drains so AGY_ERROR arrives with it.
            let event = serde_json::from_str::<Value>(&line).ok();
            if event.as_ref().is_some_and(|e| e["event"] == "result") {
                terminal = event;
                progress = None;
            } else {
                stream.line(&line, event.as_ref())?;
                if let (Some(progress), Some(event)) = (&mut progress, event.as_ref())
                    && let Some(message) = progress.update(event)
                    && login
                        .is_none_or(|original| safe_line(paths.private_home, original, &message))
                {
                    // A disconnected pane cannot change the process outcome.
                    let _ = writeln!(pane.lock(), "{message}");
                }
            }
        }
        Ok::<_, std::io::Error>(terminal)
    };
    let diagnostics = async {
        let mut error = None;
        while let Some(line) = stderr.next_line().await? {
            if login.is_none_or(|original| safe_line(paths.private_home, original, &line)) {
                eprintln!("{line}");
            }
            if let Some(status) = AgyError::from_stderr(line.as_bytes()) {
                error = Some(status);
            }
        }
        Ok::<_, std::io::Error>(error)
    };
    let (_, terminal, error, status) = tokio::try_join!(send, record, diagnostics, child.wait())?;
    let mut terminal = terminal;
    if let (Some(event), Some(error)) = (terminal.as_mut(), error) {
        event["aq_agy_error"] = serde_json::to_value(error)?;
    }
    Ok((status, terminal))
}

fn finish(
    output: &Path,
    transcript: &Path,
    mut stream: Transcript<'_>,
    rc: i32,
    terminal: Option<Value>,
) -> Result<i32> {
    if let Some(event) = &terminal {
        stream.line(&event.to_string(), Some(event))?;
    }
    let published = stream.publish(transcript);
    if terminal.is_none() && rc != 0 {
        // Preserve the driver's stderr diagnostic path for CLI process failures.
        return published.map(|()| rc);
    }
    let result = terminal.as_ref().map(|event| &event["result"]);
    let response = result
        .filter(|result| result["status"] == "SUCCESS")
        .and_then(|result| result["response"].as_str())
        .filter(|response| !response.trim().is_empty());
    let marker = if let Some(response) = response {
        // Never publish assistant text when the login transcript was withheld.
        published?;
        json!({"last_assistant_message":response})
    } else {
        let message = result.and_then(|result| {
            [
                result["error"]["message"].as_str(),
                result["error"].as_str(),
                result["message"].as_str(),
                result["response"].as_str(),
            ]
            .into_iter()
            .flatten()
            .find(|s| !s.trim().is_empty())
        });
        // An early exit cannot substitute for a verified terminal message.
        // A normalized typed failure survives stop_stream and driver diagnostics.
        let missing = result.is_none_or(|result| result["status"] == "SUCCESS");
        let subtype = if missing {
            "error_missing_final_message"
        } else if terminal
            .as_ref()
            .is_some_and(|e| e["aq_subtype"] == TASK_FILE_UNCONFIRMED)
        {
            TASK_FILE_UNCONFIRMED
        } else {
            "error_antigravity_result"
        };
        let marker = json!({
            "type":"result", "is_error":true,
            "subtype": subtype,
            "result":message.unwrap_or(if missing {
                "Antigravity missing_final_message: CLI ended without a nonblank final response"
            } else {
                "Antigravity unsuccessful terminal result without a diagnostic"
            })
        });
        // The driver redacts this private marker even if the transcript was withheld.
        fs::write(output.join("stop.tmp"), marker.to_string())?;
        fs::rename(output.join("stop.tmp"), output.join("stop.json"))?;
        published?;
        return Ok(if rc == 0 { 1 } else { rc });
    };
    fs::write(output.join("stop.tmp"), marker.to_string())?;
    fs::rename(output.join("stop.tmp"), output.join("stop.json"))?;
    Ok(rc)
}

/// Only worker-authored text and a local counter may reach the terminal.
/// The native index and conversation digest are used for deduplication only.
#[derive(Default)]
struct TerminalProgress {
    conversation: Option<Digest>,
    index: Option<u64>,
    ended: bool,
    count: u32,
}

impl TerminalProgress {
    fn update(&mut self, event: &Value) -> Option<String> {
        let session = |row: &Value| {
            let id = row["conversation_id"].as_str()?;
            (!id.is_empty() && id.len() <= 128).then(|| Digest::of(id.as_bytes()))
        };
        match event["event"].as_str()? {
            "init" if self.conversation.is_none() && event["init"].is_object() => {
                self.conversation = Some(session(event)?);
                return Some("Antigravity started".into());
            }
            "step_update" if self.conversation.is_some() => {}
            _ => return None,
        }
        let step = &event["step_update"];
        if !matches!(
            step["step_type"].as_str()?,
            "agent_response" | "tool" | "checkpoint"
        ) || self.conversation.as_ref()? != &session(step)?
        {
            return None;
        }
        let (ended, state) = match step["state"].as_str()? {
            "ACTIVE" => (false, "in progress"),
            "DONE" => (true, "finished"),
            "ERROR" => (true, "failed"),
            _ => return None,
        };
        let index = step["step_index"].as_u64()?;
        match self.index {
            Some(last) if index < last => return None,
            Some(last) if index == last => {
                if self.ended || !ended {
                    return None;
                }
            }
            _ => {
                self.index = Some(index);
                self.count = self.count.saturating_add(1);
            }
        }
        self.ended = ended;
        // At most two lines for each of the first eight steps and then each
        // power of two. Repeated text deltas never generate more output.
        (self.count <= 8 || self.count.is_power_of_two())
            .then(|| format!("Antigravity step {} {state}", self.count))
    }
}

enum Transcript<'a> {
    Live(fs::File),
    // Keep login output private until the final on-disk tokens can be checked.
    Pending {
        buf: Zeroizing<String>,
        observations: fs::File,
        deferred: Option<usize>,
        original: &'a login::Login,
        home: &'a Path,
    },
}

impl<'a> Transcript<'a> {
    fn diagnostic(&self, mut message: String) -> String {
        if let Self::Pending { original, home, .. } = self {
            let Ok(current) = crate::home::read_login(home) else {
                return "Antigravity Stop diagnostic withheld: cannot verify current login".into();
            };
            let mut markers = [original.markers(), current.markers()].concat();
            markers.sort_by_key(|marker| std::cmp::Reverse(marker.len()));
            for marker in markers {
                message = message.replace(marker, "[redacted]");
            }
        }
        message
    }

    fn open(directory: &Path, name: &str) -> std::io::Result<fs::File> {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(name))
    }

    fn new(directory: &Path, home: &'a Path, login: Option<&'a login::Login>) -> Result<Self> {
        if let Some(original) = login {
            Ok(Self::Pending {
                buf: Zeroizing::default(),
                observations: Self::open(directory, ANTIGRAVITY_LOGIN_OBSERVATIONS)?,
                deferred: None,
                original,
                home,
            })
        } else {
            Ok(Self::Live(Self::open(directory, TRANSCRIPT_FILE)?))
        }
    }

    fn line(&mut self, line: &str, event: Option<&Value>) -> std::io::Result<()> {
        match self {
            Self::Live(file) => writeln!(file, "{line}"),
            Self::Pending {
                buf,
                observations,
                deferred,
                original,
                home,
            } => {
                if buf.len() + line.len() + 1 > 8 * 1024 * 1024 {
                    return Err(std::io::Error::other(
                        "Antigravity login transcript exceeded 8 MiB",
                    ));
                }
                let start = buf.len();
                buf.push_str(line);
                buf.push('\n');
                if let Some(record) = event.and_then(observation_record) {
                    // A refresh can temporarily leave an unreadable login. Keep
                    // the cursor in the bounded private buffer until we can
                    // check the entire pending prefix against both logins.
                    let Ok(current) = crate::home::read_login(home) else {
                        deferred.get_or_insert(start);
                        return Ok(());
                    };
                    let markers = [original.markers(), current.markers()].concat();
                    let from = deferred.take().unwrap_or(start);
                    write_observations(observations, &buf[from..start], Some(record), &markers)?;
                }
                Ok(())
            }
        }
    }

    fn publish(self, directory: &Path) -> Result<()> {
        if let Self::Pending {
            buf,
            original,
            home,
            mut observations,
            deferred,
        } = self
        {
            let current = crate::home::read_login(home)?;
            let tokens = [original.markers(), current.markers()].concat();
            if let Some(from) = deferred {
                write_observations(&mut observations, &buf[from..], None, &tokens)?;
            }
            ensure!(
                !tokens.iter().any(|token| buf.contains(token))
                    && !buf
                        .lines()
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .any(|value| json_holds_token(&value, &tokens)),
                "Antigravity transcript withheld because it contained a login secret"
            );
            Self::open(directory, TRANSCRIPT_FILE)?.write_all(buf.as_bytes())?;
        }
        Ok(())
    }
}

fn write_observations(
    file: &mut impl Write,
    deferred: &str,
    latest: Option<String>,
    markers: &[&str],
) -> std::io::Result<()> {
    let earlier = deferred
        .lines()
        .filter_map(|line| observation_record(&serde_json::from_str(line).ok()?));
    for record in earlier.chain(latest) {
        if !markers.iter().any(|marker| record.contains(marker)) {
            writeln!(file, "{record}")?;
        }
    }
    Ok(())
}

// Keep prompt, text deltas, tool arguments/output and all free-form diagnostics
// out of the live file. Only the existing parser interprets steps and charges.
fn observation_record(event: &Value) -> Option<String> {
    fn identifier(value: &Value) -> Option<&str> {
        value.as_str().filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    }
    fn usage(row: &Value) -> Option<Value> {
        let usage = row.get("usage")?.as_object()?;
        let mut counters = json!({});
        for key in [
            "input_tokens",
            "output_tokens",
            "thinking_tokens",
            "cache_read_tokens",
        ] {
            if let Some(n) = usage.get(key).and_then(Value::as_u64) {
                counters[key] = n.into();
            }
        }
        Some(counters)
    }

    let record = match event["event"].as_str()? {
        "init" => json!({
            "event":"init", "conversation_id":identifier(&event["conversation_id"])?,
            "init":{"model":identifier(&event["init"]["model"])}
        }),
        "step_update" => {
            let step = &event["step_update"];
            let kind = identifier(&step["step_type"])?;
            let state = identifier(&step["state"])?;
            if state == "ACTIVE" && kind == "agent_response" {
                return None;
            }
            let mut row = json!({
                "conversation_id":identifier(&step["conversation_id"])?,
                "step_index":step["step_index"].as_u64()?,
                "step_type":kind, "state":state, "usage":usage(step),
            });
            if kind == "tool" {
                row["tool_name"] = identifier(&step["tool_name"])
                    .or_else(|| identifier(&step["tool_info"]["name"]))?
                    .into();
            }
            json!({"event":"step_update", "step_update":row})
        }
        "result" => {
            let result = &event["result"];
            let error = &event["aq_agy_error"];
            json!({"event":"result", "result":{
                "conversation_id":identifier(&result["conversation_id"])?,
                "status":identifier(&result["status"])?,
                "finished_reason":identifier(&result["finished_reason"]),
                "usage":usage(result),
            }, "aq_agy_error":{
                "status":identifier(&error["status"]), "retryable":error["retryable"].as_bool()
            }})
        }
        _ => return None,
    };
    Some(record.to_string())
}

// Withhold output when a refresh is in progress and the current file cannot be checked.
fn safe_line(home: &Path, original: &login::Login, line: &str) -> bool {
    crate::home::read_login(home).is_ok_and(|current| {
        original
            .markers()
            .into_iter()
            .chain(current.markers())
            .all(|marker| !line.contains(marker))
    })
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

#[test]
fn login_refresh_drains_private_records_in_order_and_filters_new_markers() {
    let marker = ["generated", "during", "refresh"].join("-");
    let init = json!({"event":"init","conversation_id":"session","init":{"model":"model"}});
    let step = |index, name: &str| {
        json!({
            "event":"step_update", "step_update":{
                "conversation_id":"session", "step_type":"tool", "state":"DONE",
                "step_index":index, "tool_name":name, "tool_info":{"output":marker}
            }
        })
    };
    let deferred = format!("{init}\n{}\n{}\n", step(1, &marker), step(2, "write_file"));
    let latest = observation_record(&step(3, "read_file"));
    let mut file = Vec::new();
    write_observations(&mut file, &deferred, latest, &[&marker]).unwrap();
    let rows = String::from_utf8(file).unwrap();
    assert!(!rows.contains(&marker));
    let rows: Vec<Value> = rows
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0], init);
    assert_eq!(rows[1]["step_update"]["step_index"], 2);
    assert_eq!(rows[2]["step_update"]["step_index"], 3);
}

#[cfg(test)]
mod terminal_tests {
    use super::*;

    #[test]
    fn terminal_progress_uses_only_local_counts_and_fixed_labels() {
        let mut progress = TerminalProgress::default();
        let init = json!({"event":"init","conversation_id":"private-id","init":{"model":"private-model","tools":["private-tool"]}});
        let step = |index: u64, state: &str| {
            json!({
                "event":"step_update", "step_update":{
                    "conversation_id":"private-id","step_type":"tool","step_index":index,
                    "state":state, "text_delta":"private-response", "tool_name":"private-tool",
                    "tool_info":{"parameters":"private-command","output":"private-output"},
                    "usage":{"input_tokens":9999}
                }
            })
        };
        assert!(progress.update(&step(90, "ACTIVE")).is_none());
        assert_eq!(
            progress.update(&init).as_deref(),
            Some("Antigravity started")
        );
        assert!(progress.update(&init).is_none());
        for (key, value) in [
            ("conversation_id", "other-conversation"),
            ("step_type", "unrecognized"),
            ("state", "ACTIVE\nprivate-data"),
            ("step_index", "private-id"),
        ] {
            let mut bad = step(90, "ACTIVE");
            bad["step_update"][key] = value.into();
            assert!(progress.update(&bad).is_none());
        }
        assert_eq!(
            progress.update(&step(90, "ACTIVE")).as_deref(),
            Some("Antigravity step 1 in progress")
        );
        assert!(progress.update(&step(90, "ACTIVE")).is_none());
        assert_eq!(
            progress.update(&step(90, "DONE")).as_deref(),
            Some("Antigravity step 1 finished")
        );
        assert!(progress.update(&step(90, "ERROR")).is_none());
        assert!(progress.update(&step(89, "DONE")).is_none());
        assert_eq!(
            progress.update(&step(u64::MAX, "ERROR")).as_deref(),
            Some("Antigravity step 2 failed")
        );
        assert!(
        progress
            .update(
                &json!({"event":"result","result":{"status":"SUCCESS","response":"private-final"}})
            )
            .is_none()
    );
    }

    #[test]
    fn terminal_progress_samples_long_streams_and_skips_text_deltas() {
        let mut progress = TerminalProgress::default();
        progress.update(&json!({"event":"init","conversation_id":"offline","init":{}}));
        let mut step = json!({"event":"step_update","step_update":{
            "conversation_id":"offline", "step_type":"agent_response","text_delta":"private"
        }});
        let mut lines = Vec::new();
        for index in 1..=1024 {
            step["step_update"]["step_index"] = index.into();
            for state in ["ACTIVE", "ACTIVE", "DONE", "DONE"] {
                step["step_update"]["state"] = state.into();
                lines.extend(progress.update(&step));
            }
        }
        assert_eq!(lines.len(), 2 * (8 + 7));
        assert_eq!(lines.last().unwrap(), "Antigravity step 1024 finished");
        assert!(lines.iter().all(|line| !line.contains("private")));
    }

    #[test]
    fn terminal_progress_replays_the_qualified_workspace_write_stream() {
        let recording = include_str!(
            "../../../docs/implementation/evidence/antigravity-cli-1.5.25/streams/03-tool-write-workspace.stream.jsonl"
        );
        let mut progress = TerminalProgress::default();
        let lines: Vec<_> = recording
            .lines()
            .filter_map(|line| progress.update(&serde_json::from_str(line).unwrap()))
            .collect();
        assert_eq!(
            lines,
            [
                "Antigravity started",
                "Antigravity step 1 finished",
                "Antigravity step 2 in progress",
                "Antigravity step 2 finished",
                "Antigravity step 3 finished",
            ]
        );
    }
}
