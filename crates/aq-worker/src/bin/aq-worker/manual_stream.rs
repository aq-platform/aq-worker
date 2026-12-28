//! Streaming tmux attach companion: owns disposable PTYs, never agent lifetime.
//! Hand-started agents are attached through their sandbox's own tmux; queued
//! (sandboxed) attempts through the attempt's session-host tmux, whose pane shows
//! the harness TUI that the node driver relays from the sandbox.
//! Both follow one resize policy, `docs/operations/terminal-stream.md`.
mod connection;
mod discovery;
use connection::relay;
pub(crate) mod pty;
use anyhow::{Context, Result, ensure};
use aq_node_service::{
    config::ServiceConfig, enrollment_file::EnrollmentFile, layout::Layout, link::ServerLink,
};
use aq_sandbox_archive::redact;
use aq_session_protocol::complete_terminal_input;
use aq_worker::{backend::SandboxIdentity, native::runner::ExecutorConfig};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
#[derive(Deserialize)]
struct Local {
    id: Uuid,
    node_id: Uuid,
    status: String,
    desired_running: bool,
    sandbox: Option<SandboxIdentity>,
}
pub async fn run(path: &Path) -> Result<()> {
    let config = ServiceConfig::load(path)?;
    let manual = config.manual.as_ref();
    let layout = Layout::for_service(
        path.parent().context("service configuration directory")?,
        &config,
    );
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(config.state_root.join("manual-terminal-relay.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock).context("terminal relay already running")?;
    let native: aq_worker::native::runner::NativeConfig =
        serde_json::from_slice(&std::fs::read(&config.native_template)?)?;
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = native.executor
    else {
        anyhow::bail!("installed local sandbox absent")
    };
    let mut enrollments = BTreeMap::new();
    for slot in 1..=config.nodes {
        let p = layout.slot_enrollment(slot);
        let e = EnrollmentFile::load(&p)?;
        enrollments.insert(e.node_id, p);
    }
    let root = config.state_root.join("manual-agents");
    let mut relays = discovery::Relays {
        enrollments,
        tasks: BTreeMap::new(),
    };
    let tmux = settings.host.tmux.path.clone();
    let runtime = config.runtime_root();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = interval.tick() => {
                relays.tasks.retain(|_, task| !task.is_finished());
                relays.start_attempts(&runtime, &tmux);
                if let Some(manual) = manual {
                    relays.start_manual(&root, &manual.podman_executable, &settings.host.docker_local.socket)?;
                }
            }
        }
    }
    for (_, task) in relays.tasks {
        task.abort();
    }
    drop(lock);
    Ok(())
}
/// A running queued attempt on this machine: its session-host directory holds the
/// tmux socket, and the driver directory beside it names the attempt.
#[derive(Clone)]
struct Attempt {
    id: Uuid,
    node: Uuid,
    host: PathBuf,
    driver: PathBuf,
    antigravity_tui: bool,
}
impl Attempt {
    /// The session host is up and the driver has not finished.
    fn live(&self) -> bool {
        self.host.join("tmux.sock").exists() && !self.driver.join("exit.json").exists()
    }
    fn tmux(&self, tmux: &Path) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(tmux);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["-N", "-u", "-S"])
            .arg(self.host.join("tmux.sock"))
            .kill_on_drop(true);
        command
    }
    /// A fresh attach has tmux draw the current pane on a disposable, fixed-size PTY.
    /// tmux mouse is on so the dashboard's wheel scrolls the agent's history (copy mode).
    fn viewer(&self, tmux: &Path, read_only: bool) -> tokio::process::Command {
        let mut command = self.tmux(tmux);
        command.args([
            "-T",
            "RGB",
            "set-option",
            "-t",
            "aq",
            "mouse",
            "on",
            ";",
            "attach-session",
            "-E",
            "-f",
            if read_only {
                "ignore-size,read-only"
            } else {
                "ignore-size"
            },
            "-t",
            "aq",
        ]);
        command
    }
    /// The real pane's current dimensions, as tmux reports them.
    async fn pane_size(&self, tmux: &Path) -> Result<(u16, u16)> {
        let output = tokio::time::timeout(
            Duration::from_secs(2),
            self.tmux(tmux)
                .args([
                    "display-message",
                    "-p",
                    "-t",
                    "aq",
                    "#{pane_width} #{pane_height}",
                ])
                .output(),
        )
        .await??;
        ensure!(
            output.status.success(),
            "attempt pane dimensions unavailable"
        );
        let (columns, rows) = std::str::from_utf8(&output.stdout)?
            .trim()
            .split_once(' ')
            .context("attempt pane dimensions missing")?;
        Ok((columns.parse()?, rows.parse()?))
    }
    /// The pane's visible screen for a watch-start snapshot (one tmux command list).
    async fn screen(&self, tmux: &Path) -> Result<aq_manual_session::Screen> {
        let output = tokio::time::timeout(
            Duration::from_secs(2),
            self.tmux(tmux)
                .args(aq_manual_session::Screen::args("aq"))
                .output(),
        )
        .await??;
        ensure!(output.status.success(), "attempt pane screen unavailable");
        aq_manual_session::Screen::parse(&output.stdout)
    }
    fn attach(
        &self,
        tmux: &Path,
        read_only: bool,
        (columns, rows): (u16, u16),
    ) -> Result<pty::Pty> {
        pty::Pty::command(self.viewer(tmux, read_only), columns, rows)
    }
    /// Resize the shared pane itself (viewers attach with `ignore-size`, so only this
    /// call changes it), then confirm what tmux reports.
    async fn resize_pane(&self, tmux: &Path, columns: u16, rows: u16) -> Result<(u16, u16)> {
        let output = tokio::time::timeout(
            Duration::from_secs(2),
            self.tmux(tmux)
                .args(["resize-window", "-t", "aq", "-x"])
                .arg(columns.to_string())
                .arg("-y")
                .arg(rows.to_string())
                .output(),
        )
        .await??;
        ensure!(output.status.success(), "attempt pane resize failed");
        let confirmed = self.pane_size(tmux).await?;
        ensure!(
            confirmed == (columns, rows),
            "attempt pane dimensions not applied"
        );
        Ok(confirmed)
    }
}
/// Every live attempt under the service's runtime root (`<slot>/host/driver-<launch>`).
fn attempts(runtime: &Path) -> Vec<Attempt> {
    let dirs = |path: &Path| {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
    };
    let mut found = Vec::new();
    for host in dirs(runtime).map(|slot| slot.join("host")) {
        for driver in dirs(&host) {
            let launch = driver.file_name().and_then(|name| name.to_str());
            let Some(launch) = launch.and_then(|name| name.strip_prefix("driver-")) else {
                continue;
            };
            let Ok(text) = aq_handoff_note::read_private(&driver.join("driver.json"), 1 << 20)
            else {
                continue;
            };
            let Ok(config) = serde_json::from_slice::<Value>(&text) else {
                continue;
            };
            let id = |name: &str| serde_json::from_value::<Uuid>(config["owner"][name].clone());
            if let (Ok(id), Ok(node)) = (id("attempt_id"), id("node_id")) {
                let attempt = Attempt {
                    id,
                    node,
                    host: host.join(launch),
                    antigravity_tui: discovery::antigravity_tui(&config),
                    driver,
                };
                if attempt.live() {
                    found.push(attempt);
                }
            }
        }
    }
    found
}
/// The pane a relay shows. Both kinds follow one resize policy
/// (`docs/operations/terminal-stream.md`): the pane is the only size authority, and every
/// viewer is a fresh `ignore-size` attach at the pane's confirmed size.
enum Attachment<'a> {
    /// A queued attempt's agent pane in its session host's tmux.
    Attempt {
        attempt: &'a Attempt,
        tmux: &'a Path,
    },
    /// A hand-started session (such as a supervisor) in its sandbox's own tmux.
    Manual { tmux: aq_manual_session::Tmux },
}
impl Attachment<'_> {
    async fn pane_size(&self) -> Result<(u16, u16)> {
        match self {
            Self::Attempt { attempt, tmux } => attempt.pane_size(tmux).await,
            Self::Manual { tmux } => tmux.pane_size(MANUAL_SESSION).await,
        }
    }
    async fn resize_pane(&self, (columns, rows): (u16, u16)) -> Result<(u16, u16)> {
        match self {
            Self::Attempt { attempt, tmux } => attempt.resize_pane(tmux, columns, rows).await,
            Self::Manual { tmux } => tmux.resize_pane(MANUAL_SESSION, columns, rows).await,
        }
    }
    async fn screen(&self) -> Result<aq_manual_session::Screen> {
        match self {
            Self::Attempt { attempt, tmux } => attempt.screen(tmux).await,
            Self::Manual { tmux } => tmux.screen(MANUAL_SESSION).await,
        }
    }
    fn open(&self, size: (u16, u16), read_only: bool) -> Result<pty::Pty> {
        match self {
            Self::Attempt { attempt, tmux } => attempt.attach(tmux, read_only, size),
            Self::Manual { tmux } => tmux.viewer(MANUAL_SESSION, size),
        }
    }
}
/// The tmux session a hand-started sandbox runs its agent in.
const MANUAL_SESSION: &str = "aq";
fn size(v: &Value) -> Result<(u16, u16)> {
    let (c, r) = (
        v["columns"].as_u64().context("terminal columns")?,
        v["rows"].as_u64().context("terminal rows")?,
    );
    ensure!(
        (2..=500).contains(&c) && (1..=300).contains(&r),
        "terminal dimensions"
    );
    Ok((c as u16, r as u16))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    /// A queued attempt is served while its session host's tmux socket exists and its
    /// driver has not finished; the viewer is a plain client of that one session.
    #[test]
    fn live_attempts_are_found_by_their_driver_and_session_host_directories() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("1-2/host");
        let (attempt, node) = (Uuid::from_u128(3), Uuid::from_u128(1));
        for dir in ["driver-launch", "launch", "driver-other"] {
            std::fs::create_dir_all(host.join(dir)).unwrap();
            let private = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(host.join(dir), private).unwrap();
        }
        let config = json!({"owner": {"node_id": node, "boot_id": Uuid::from_u128(2), "attempt_id": attempt}});
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(host.join("driver-launch/driver.json"))
            .and_then(|mut f| std::io::Write::write_all(&mut f, config.to_string().as_bytes()))
            .unwrap();
        assert!(attempts(root.path()).is_empty(), "no session host yet");
        std::fs::write(host.join("launch/tmux.sock"), b"").unwrap();
        let found = attempts(root.path());
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].id, found[0].node), (attempt, node));
        let viewer = found[0].viewer(Path::new("/usr/bin/tmux"), false);
        let args: Vec<_> = viewer.as_std().get_args().map(|a| a.to_owned()).collect();
        assert_eq!(args[3], host.join("launch/tmux.sock"));
        assert_eq!(
            &args[args.len() - 6..],
            ["attach-session", "-E", "-f", "ignore-size", "-t", "aq"]
        );
        std::fs::write(host.join("driver-launch/exit.json"), b"{}").unwrap();
        assert!(
            attempts(root.path()).is_empty(),
            "a finished driver is not served"
        );
    }

    fn frame(kind: &str, connection: Uuid, generation: u64, extra: Value) -> Message {
        let mut v = json!({"kind": kind, "connection_id": connection, "generation": generation});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Message::Text(v.to_string().into())
    }
    const TMUX: &str = "/usr/bin/tmux";
    async fn pane(attempt: &Attempt) -> (u16, u16) {
        attempt.pane_size(Path::new(TMUX)).await.unwrap()
    }
    type Server = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn start_pane(root: &Path) {
        start_pane_running(root, "cat").await
    }
    async fn start_pane_running(root: &Path, command: &str) {
        // `Attempt::tmux` passes -N (never start a server), so start it directly.
        let started = tokio::process::Command::new(TMUX)
            .arg("-S")
            .arg(root.join("tmux.sock"))
            .args([
                "new-session",
                "-d",
                "-s",
                "aq",
                "-x",
                "80",
                "-y",
                "24",
                command,
            ])
            .output()
            .await
            .unwrap();
        assert!(started.status.success());
    }
    /// The session host's own pane settings (`aq-session-host` lifecycle): no status row,
    /// and no client ever sizes the window.
    async fn as_session_host(root: &Path) {
        query(root, &["set-option", "-g", "status", "off"]).await;
        query(
            root,
            &["set-window-option", "-t", "aq", "window-size", "manual"],
        )
        .await;
    }
    async fn query(root: &Path, args: &[&str]) -> String {
        let output = tokio::process::Command::new(TMUX)
            .arg("-S")
            .arg(root.join("tmux.sock"))
            .args(args)
            .output()
            .await
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }
    /// The one viewer tmux has attached draws at exactly the pane's size: the PTY the
    /// relay reported in `ready` and the pane never differ. A replaced viewer is killed
    /// on drop, so tmux may list it briefly: poll until it alone remains.
    async fn assert_viewer_matches_pane(root: &Path, dimensions: (u16, u16)) {
        let format = "#{pane_width}x#{pane_height}";
        let pane = query(root, &["display-message", "-p", "-t", "aq", format]).await;
        assert_eq!(pane.trim(), format!("{}x{}", dimensions.0, dimensions.1));
        let mut clients = String::new();
        for _ in 0..100 {
            let format = "#{client_width}x#{client_height}";
            clients = query(root, &["list-clients", "-F", format]).await;
            if clients == pane {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("viewer {clients:?} differs from pane {pane:?}");
    }
    async fn serve(target: impl FnOnce() -> Attachment<'static> + Send + 'static) -> Server {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let client = tokio::spawn(async move {
            let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            socket
        });
        let (stream, _) = listener.accept().await.unwrap();
        let server = tokio_tungstenite::accept_async(stream).await.unwrap();
        let socket = client.await.unwrap();
        tokio::spawn(async move { relay(socket, Uuid::from_u128(3), target()).await });
        server
    }
    /// The next text frame is an unversioned `ready` with these dimensions.
    async fn expect_ready(server: &mut Server, dimensions: (u16, u16)) {
        let reply = next_ready(server, dimensions).await;
        assert!(reply.get("version").is_none(), "{reply}");
    }
    async fn next_ready(server: &mut Server, dimensions: (u16, u16)) -> Value {
        loop {
            let next = tokio::time::timeout(Duration::from_secs(5), server.next())
                .await
                .unwrap();
            if let Some(Ok(Message::Text(text))) = next {
                let reply: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(reply["kind"], "ready");
                assert_eq!(
                    (reply["columns"].as_u64(), reply["rows"].as_u64()),
                    (Some(dimensions.0.into()), Some(dimensions.1.into()))
                );
                return reply;
            }
        }
    }
    /// The next text frame is a protocol-1 `ready` (aq-server
    /// `protocol/terminal-stream/v1/README.md`) with these dimensions.
    async fn expect_v1_ready(server: &mut Server, connection: Uuid, size: (u16, u16)) -> Value {
        let ready = next_ready(server, size).await;
        let keys: Vec<_> = ready.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            ["columns", "connection_id", "kind", "rows", "version"]
        );
        assert_eq!(ready["version"], 1);
        assert_eq!(ready["connection_id"], json!(connection));
        ready
    }
    /// A v1 watch start: `ready`, then at once (before any binary output) a snapshot
    /// that satisfies the v1 contract. Returns the snapshot's decoded content.
    async fn expect_v1_watch_start(
        server: &mut Server,
        connection: Uuid,
        size: (u16, u16),
        alternate_screen: bool,
    ) -> String {
        let ready = expect_v1_ready(server, connection, size).await;
        let next = tokio::time::timeout(Duration::from_secs(5), server.next()).await;
        let Ok(Some(Ok(Message::Text(text)))) = next else {
            panic!("snapshot must follow ready before any output: {next:?}");
        };
        let snapshot: Value = serde_json::from_str(&text).unwrap();
        let content = validate_v1_snapshot(&snapshot, &ready);
        assert_eq!(snapshot["alternate_screen"], alternate_screen);
        String::from_utf8(content).unwrap()
    }
    /// Every rule of the v1 `snapshot` frame: its fields and types, the size of its
    /// `ready`, a zero-based cursor inside it, and base64 content of at most 65536
    /// decoded bytes. Returns the decoded content.
    fn validate_v1_snapshot(snapshot: &Value, ready: &Value) -> Vec<u8> {
        use base64::Engine;
        let keys: Vec<_> = snapshot.as_object().unwrap().keys().cloned().collect();
        let fields = [
            "alternate_screen",
            "columns",
            "connection_id",
            "content",
            "cursor",
            "kind",
            "rows",
            "truncated",
            "version",
        ];
        assert_eq!(keys, fields, "{snapshot}");
        assert_eq!(snapshot["kind"], "snapshot");
        assert_eq!(snapshot["version"], 1);
        assert_eq!(snapshot["connection_id"], ready["connection_id"]);
        assert_eq!(snapshot["columns"], ready["columns"]);
        assert_eq!(snapshot["rows"], ready["rows"]);
        let cursor = snapshot["cursor"].as_object().unwrap();
        assert_eq!(cursor.len(), 2);
        assert!(cursor["column"].as_u64().unwrap() < ready["columns"].as_u64().unwrap());
        assert!(cursor["row"].as_u64().unwrap() < ready["rows"].as_u64().unwrap());
        assert!(snapshot["alternate_screen"].is_boolean());
        assert!(snapshot["truncated"].is_boolean());
        let content = base64::engine::general_purpose::STANDARD
            .decode(snapshot["content"].as_str().unwrap())
            .unwrap();
        assert!(content.len() <= 65536);
        content
    }
    /// Wait for the program's output to be drawn before taking a watch-start snapshot.
    async fn await_content(root: &Path, expected: &str) {
        let mut content = String::new();
        for _ in 0..100 {
            content = query(root, &["capture-pane", "-p", "-t", "aq"]).await;
            if content.contains(expected) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("pane never showed {expected:?}: {content:?}");
    }
    /// Polls until tmux reports the pane's alternate screen state.
    async fn await_alternate(root: &Path, on: bool) {
        let expected = if on { "1\n" } else { "0\n" };
        for _ in 0..100 {
            let format = "#{alternate_on}";
            if query(root, &["display-message", "-p", "-t", "aq", format]).await == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("alternate screen never became {on}");
    }
    /// Protocol 1 on an agent pane: `ready` carries the exact size the viewer draws at,
    /// and watch start is followed by a valid snapshot with the alternate screen off and
    /// on. A size change the viewer did not ask for (here a direct `resize-window`)
    /// produces a new `ready` and a fresh viewer at the new size.
    #[tokio::test]
    async fn agent_pane_v1_watch_start_snapshot_and_ready_follows_size() {
        let root = tempfile::tempdir().unwrap();
        let attempt: &'static Attempt = Box::leak(Box::new(Attempt {
            id: Uuid::from_u128(3),
            node: Uuid::from_u128(1),
            host: root.path().to_path_buf(),
            driver: root.path().join("driver"),
            antigravity_tui: false,
        }));
        start_pane_running(root.path(), "printf 'primary'; exec cat").await;
        await_content(root.path(), "primary").await;
        as_session_host(root.path()).await;
        let tmux = Path::new(TMUX);
        let mut server = serve(move || Attachment::Attempt { attempt, tmux }).await;
        let controller = Uuid::from_u128(10);
        let attach = json!({"read_only": false, "protocol": 1});
        server
            .send(frame("attach", controller, 1, attach.clone()))
            .await
            .unwrap();
        let content = expect_v1_watch_start(&mut server, controller, (80, 24), false).await;
        assert!(content.starts_with("primary"), "{content:?}");
        assert_viewer_matches_pane(root.path(), (80, 24)).await;
        // The pane changes size without the viewer asking: a new v1 `ready` follows.
        query(
            root.path(),
            &["resize-window", "-t", "aq", "-x", "100", "-y", "30"],
        )
        .await;
        expect_v1_ready(&mut server, controller, (100, 30)).await;
        assert_viewer_matches_pane(root.path(), (100, 30)).await;
        // The agent switches to the alternate screen; the next watch start shows it.
        let enter = ["send-keys", "-t", "aq", "-l", "\x1b[?1049halt screen"];
        query(root.path(), &enter).await;
        query(root.path(), &["send-keys", "-t", "aq", "Enter"]).await;
        await_alternate(root.path(), true).await;
        await_content(root.path(), "alt screen").await;
        server
            .send(frame("attach", controller, 2, attach))
            .await
            .unwrap();
        let content = expect_v1_watch_start(&mut server, controller, (100, 30), true).await;
        assert!(content.contains("alt screen"), "{content:?}");
        drop(server);
        let _ = query(root.path(), &["kill-server"]).await;
    }
    /// Protocol 1 on a hand-started (supervisor) pane behaves the same: watch start is
    /// a v1 `ready` at the attach size plus a valid snapshot (alternate screen on, with
    /// the cursor where the program left it), and a size change from outside the viewer
    /// produces a new `ready` and redraw at the new size.
    #[tokio::test]
    async fn supervisor_pane_v1_watch_start_snapshot_and_ready_follows_size() {
        let root = tempfile::tempdir().unwrap();
        let program = r"printf '\033[?1049hon alt\033[2;5H'; exec cat";
        start_pane_running(root.path(), program).await;
        await_alternate(root.path(), true).await;
        await_content(root.path(), "on alt").await;
        let tmux = aq_manual_session::Tmux::local(Path::new(TMUX), &root.path().join("tmux.sock"));
        let mut server = serve(move || Attachment::Manual { tmux }).await;
        let viewer = Uuid::from_u128(12);
        let attach = json!({"columns": 100, "rows": 30, "protocol": 1});
        server
            .send(frame("attach", viewer, 1, attach))
            .await
            .unwrap();
        let ready = expect_v1_ready(&mut server, viewer, (100, 30)).await;
        let Some(Ok(Message::Text(text))) = server.next().await else {
            panic!("snapshot must follow ready");
        };
        let snapshot: Value = serde_json::from_str(&text).unwrap();
        let content = validate_v1_snapshot(&snapshot, &ready);
        assert_eq!(snapshot["alternate_screen"], true);
        assert_eq!(snapshot["truncated"], false);
        assert_eq!(snapshot["cursor"], json!({"column": 4, "row": 1}));
        assert!(content.starts_with(b"on alt"));
        assert_viewer_matches_pane(root.path(), (100, 30)).await;
        // A resize through the command channel (`resize-window`) reaches the viewer.
        query(
            root.path(),
            &["resize-window", "-t", "aq", "-x", "90", "-y", "33"],
        )
        .await;
        expect_v1_ready(&mut server, viewer, (90, 33)).await;
        assert_viewer_matches_pane(root.path(), (90, 33)).await;
        drop(server);
        let _ = query(root.path(), &["kill-server"]).await;
    }
    /// Content over 65536 decoded bytes loses whole leading rows and is marked
    /// `truncated`; credential shapes are masked as in live output; the cursor stays
    /// inside the reported size.
    #[test]
    fn v1_snapshot_truncates_leading_rows_and_redacts() {
        let row = format!("{}\n", "x".repeat(99));
        let secret = format!("{}{}", "sk-", "ant-abcdefghijklmnop end\n");
        let content = format!("{}{}last", row.repeat(700), secret);
        let screen = aq_manual_session::Screen {
            cursor: (120, 50),
            alternate_screen: false,
            content: content.into_bytes(),
        };
        let connection = Uuid::from_u128(5);
        let Message::Text(text) = connection::snapshot(connection, (100, 30), screen) else {
            unreachable!()
        };
        let snapshot: Value = serde_json::from_str(&text).unwrap();
        let ready = json!({"connection_id": connection, "columns": 100, "rows": 30});
        let decoded = String::from_utf8(validate_v1_snapshot(&snapshot, &ready)).unwrap();
        assert_eq!(snapshot["truncated"], true);
        assert_eq!(snapshot["cursor"], json!({"column": 99, "row": 29}));
        assert!(decoded.starts_with(&row) && decoded.ends_with("\nlast"));
        let masked = format!("{}{}", "sk-", "ant-****");
        assert!(decoded.contains(&masked) && !decoded.contains("abcdef"));
        assert!(decoded.len() > 65536 - row.len());
    }
    fn resize(connection: Uuid, generation: u64, (columns, rows): (u16, u16)) -> Message {
        let size = json!({"columns": columns, "rows": rows});
        frame("resize", connection, generation, size)
    }
    /// A real tmux agent pane under the resize policy: only the current writable
    /// controller changes its size, and pane and viewer change together. Every attach,
    /// repaint and current resize is answered by one `ready` with the pane's size; stale
    /// connections or generations get no answer and change nothing.
    #[tokio::test]
    async fn agent_pane_and_viewer_resize_together_only_for_the_writable_controller() {
        let root = tempfile::tempdir().unwrap();
        let attempt: &'static Attempt = Box::leak(Box::new(Attempt {
            id: Uuid::from_u128(3),
            node: Uuid::from_u128(1),
            host: root.path().to_path_buf(),
            driver: root.path().join("driver"),
            antigravity_tui: false,
        }));
        start_pane(root.path()).await;
        as_session_host(root.path()).await;
        let tmux = Path::new(TMUX);
        let mut server = serve(move || Attachment::Attempt { attempt, tmux }).await;
        let (controller, watcher) = (Uuid::from_u128(10), Uuid::from_u128(11));
        let writable = json!({"read_only": false});
        let view_only = json!({"read_only": true});
        server
            .send(frame("attach", controller, 1, writable.clone()))
            .await
            .unwrap();
        expect_ready(&mut server, (80, 24)).await;
        assert_viewer_matches_pane(root.path(), (80, 24)).await;
        // The viewer process sets `mouse on` itself, possibly after `ready` is sent: poll for it.
        let mut mouse = String::new();
        for _ in 0..100 {
            mouse = query(root.path(), &["show-options", "-v", "-t", "aq", "mouse"]).await;
            if mouse == "on\n" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(mouse, "on\n", "the viewer's wheel scrolls the pane");
        // Controller resize reaches the real pane and the viewer, and is answered at once.
        server.send(resize(controller, 1, (100, 30))).await.unwrap();
        expect_ready(&mut server, (100, 30)).await;
        assert_viewer_matches_pane(root.path(), (100, 30)).await;
        // Stale generation and an unattached connection change nothing and get no answer:
        // the next `ready` is the repaint's.
        server.send(resize(controller, 0, (120, 40))).await.unwrap();
        server.send(resize(watcher, 1, (130, 50))).await.unwrap();
        server
            .send(frame("repaint", controller, 1, json!({})))
            .await
            .unwrap();
        expect_ready(&mut server, (100, 30)).await;
        assert_eq!(pane(attempt).await, (100, 30));
        // A view-only watcher cannot resize the pane: its resize is answered with the
        // pane's size, so it fits itself to the pane instead.
        server
            .send(frame("attach", watcher, 2, view_only))
            .await
            .unwrap();
        expect_ready(&mut server, (100, 30)).await;
        server.send(resize(watcher, 2, (60, 20))).await.unwrap();
        expect_ready(&mut server, (100, 30)).await;
        assert_viewer_matches_pane(root.path(), (100, 30)).await;
        // The old controller connection was replaced by the watcher: no resize either.
        server.send(resize(controller, 1, (70, 25))).await.unwrap();
        // Reconnect as controller: dimensions are confirmed from the real pane.
        server
            .send(frame("attach", controller, 3, writable))
            .await
            .unwrap();
        expect_ready(&mut server, (100, 30)).await;
        server.send(resize(controller, 3, (90, 33))).await.unwrap();
        expect_ready(&mut server, (90, 33)).await;
        assert_viewer_matches_pane(root.path(), (90, 33)).await;
        drop(server);
        let _ = query(root.path(), &["kill-server"]).await;
    }
    /// A hand-started (supervisor) pane follows the same policy. Its one writable viewer
    /// brings its size on attach; the pane is resized to it first, the viewer attaches at
    /// the confirmed size without a status row, and repaint and resize answer `ready`.
    #[tokio::test]
    async fn supervisor_pane_and_viewer_resize_together() {
        let root = tempfile::tempdir().unwrap();
        start_pane(root.path()).await;
        let tmux = aq_manual_session::Tmux::local(Path::new(TMUX), &root.path().join("tmux.sock"));
        let mut server = serve(move || Attachment::Manual { tmux }).await;
        let viewer = Uuid::from_u128(12);
        let size = json!({"columns": 100, "rows": 30});
        server.send(frame("attach", viewer, 1, size)).await.unwrap();
        expect_ready(&mut server, (100, 30)).await;
        assert_viewer_matches_pane(root.path(), (100, 30)).await;
        let status = query(root.path(), &["show-options", "-v", "-t", "aq", "status"]).await;
        assert_eq!(status, "off\n", "no status row hides a pane row");
        server.send(resize(viewer, 1, (90, 33))).await.unwrap();
        expect_ready(&mut server, (90, 33)).await;
        assert_viewer_matches_pane(root.path(), (90, 33)).await;
        // A stale generation changes nothing; a repaint re-attaches at the pane's size.
        server.send(resize(viewer, 0, (60, 20))).await.unwrap();
        server
            .send(frame("repaint", viewer, 1, json!({})))
            .await
            .unwrap();
        expect_ready(&mut server, (90, 33)).await;
        assert_viewer_matches_pane(root.path(), (90, 33)).await;
        drop(server);
        let _ = query(root.path(), &["kill-server"]).await;
    }
    #[test]
    fn terminal_dimension_bounds_are_two_to_five_hundred_by_one_to_three_hundred() {
        let ok = |c: u64, r: u64| size(&json!({"columns": c, "rows": r})).is_ok();
        assert!(ok(2, 1) && ok(500, 300));
        assert!(!ok(1, 1) && !ok(501, 300) && !ok(2, 0) && !ok(80, 301));
    }
}
