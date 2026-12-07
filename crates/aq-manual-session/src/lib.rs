//! Interactive CLI sessions without worker slots, scheduling, or container ownership.
mod auth;
pub mod provider;
pub mod pty;
pub mod transport;

use anyhow::{Context, Result, ensure};
pub use auth::{CODEX_AUTH, INSTALL_AUTH, LoginEndpoint, LoginLease, LoginStore};
use std::{
    path::{Path, PathBuf},
    process::Output,
};
use tokio::process::Command;
use uuid::Uuid;

/// A tmux endpoint, either local or reached through the existing Podman exec path.
#[derive(Clone)]
pub struct Tmux {
    executable: PathBuf,
    socket: PathBuf,
    container: Option<(PathBuf, String)>,
}
impl Tmux {
    pub fn local(executable: &Path, socket: &Path) -> Self {
        Self {
            executable: executable.into(),
            socket: socket.into(),
            container: None,
        }
    }
    pub fn container(
        executable: &Path,
        engine_socket: &Path,
        container: &str,
        socket: &str,
    ) -> Self {
        Self {
            executable: executable.into(),
            socket: socket.into(),
            container: Some((engine_socket.into(), container.into())),
        }
    }
    fn command(&self, input: bool, terminal: bool) -> Command {
        let mut command = Command::new(&self.executable);
        if let Some((socket, container)) = &self.container {
            command
                .args(["--remote", "--url"])
                .arg(format!("unix://{}", socket.display()))
                .arg("exec");
            if terminal {
                command.args([
                    "--env",
                    "TERM=xterm-256color",
                    "--env",
                    "COLORTERM=truecolor",
                    "-it",
                ]);
            } else if input {
                command.arg("-i");
            }
            command.arg(container).arg("tmux");
        }
        command.arg("-S").arg(&self.socket).kill_on_drop(true);
        command
    }
    async fn output(&self, args: &[&str]) -> Result<Output> {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.command(false, false).args(args).output(),
        )
        .await
        .context("tmux timed out")?
        .context("start tmux")
    }
    async fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
        if let Some((socket, container)) = &self.container {
            let mut argv = vec!["exec"];
            if input.is_some() {
                argv.push("-i");
            }
            argv.extend([
                container,
                "tmux",
                "-S",
                self.socket.to_str().context("tmux socket UTF-8")?,
            ]);
            argv.extend(args);
            return transport::container_cli(&self.executable, socket, &argv, input).await;
        }
        if let Some(input) = input {
            use tokio::io::AsyncWriteExt;
            let mut child = self
                .command(true, false)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            child
                .stdin
                .take()
                .context("tmux stdin")?
                .write_all(input)
                .await?;
            let output = child.wait_with_output().await?;
            ensure!(output.status.success(), "tmux refused operation");
            return Ok(output.stdout);
        }
        let output = self.output(args).await?;
        ensure!(output.status.success(), "tmux refused operation");
        Ok(output.stdout)
    }
    /// The pane's current dimensions, as tmux reports them.
    pub async fn pane_size(&self, target: &str) -> Result<(u16, u16)> {
        let format = "#{pane_width} #{pane_height}";
        let bytes = self
            .run(&["display-message", "-p", "-t", target, format], None)
            .await?;
        let text = std::str::from_utf8(&bytes)?;
        let (columns, rows) = text.trim().split_once(' ').context("pane dimensions")?;
        Ok((columns.parse()?, rows.parse()?))
    }
    /// Resize the session's window (and so its one pane), then confirm what tmux reports.
    /// Viewers attach with `ignore-size`, so this is the only way a pane changes size.
    pub async fn resize_pane(&self, target: &str, columns: u16, rows: u16) -> Result<(u16, u16)> {
        let (c, r) = (columns.to_string(), rows.to_string());
        self.run(&["resize-window", "-t", target, "-x", &c, "-y", &r], None)
            .await?;
        let confirmed = self.pane_size(target).await?;
        ensure!(confirmed == (columns, rows), "pane dimensions not applied");
        Ok(confirmed)
    }
    /// The pane's visible screen, for a viewer's watch-start snapshot.
    pub async fn screen(&self, target: &str) -> Result<Screen> {
        Screen::parse(&self.run(&Screen::args(target), None).await?)
    }
    /// A disposable viewer: tmux redraws the pane on a fresh PTY of `size`, which the
    /// caller takes from [`Self::pane_size`]. `ignore-size` keeps this client from ever
    /// resizing the pane, so the pane and the viewer change size only together. The
    /// status line is turned off (as the session host does for attempt panes) so the
    /// client shows exactly the pane: a status row would hide one of the pane's rows.
    pub fn viewer(&self, target: &str, (columns, rows): (u16, u16)) -> Result<pty::Pty> {
        let mut command = self.command(false, true);
        command.args(["-u", "set-option", "-t", target, "status", "off", ";"]);
        command.args(["attach-session", "-E", "-f", "ignore-size", "-t", target]);
        pty::Pty::command(command, columns, rows)
    }
    async fn remove_marker(&self, marker: &Path) -> Result<()> {
        if let Some((socket, container)) = &self.container {
            transport::container_cli(
                &self.executable,
                socket,
                &[
                    "exec",
                    container,
                    "rm",
                    "-f",
                    marker.to_str().context("marker UTF-8")?,
                ],
                None,
            )
            .await?;
        } else {
            match std::fs::remove_file(marker) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    async fn marker(&self, marker: &Path) -> Result<Option<Vec<u8>>> {
        if let Some((socket, container)) = &self.container {
            // Missing marker is normal; transport failures must remain errors.
            let script = "if [ -f \"$1\" ]; then cat -- \"$1\"; fi";
            return Ok(Some(
                transport::container_cli(
                    &self.executable,
                    socket,
                    &[
                        "exec",
                        container,
                        "/bin/sh",
                        "-c",
                        script,
                        "sh",
                        marker.to_str().context("marker UTF-8")?,
                    ],
                    None,
                )
                .await?,
            ));
        }
        match std::fs::read(marker) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

/// A pane's visible screen at one instant: tmux runs the state query and the capture as
/// one command list, so no pane output lands between them.
#[derive(Debug, PartialEq, Eq)]
pub struct Screen {
    /// Zero-based `(column, row)`.
    pub cursor: (u16, u16),
    /// tmux `#{alternate_on}`.
    pub alternate_screen: bool,
    /// `capture-pane -p -e`: the visible rows with their colours and attributes.
    pub content: Vec<u8>,
}
impl Screen {
    /// The tmux arguments whose output [`Self::parse`] reads.
    pub fn args(target: &str) -> [&str; 11] {
        [
            "display-message",
            "-p",
            "-t",
            target,
            "#{cursor_x} #{cursor_y} #{alternate_on}",
            ";",
            "capture-pane",
            "-p",
            "-e",
            "-t",
            target,
        ]
    }
    pub fn parse(output: &[u8]) -> Result<Self> {
        let split = output
            .iter()
            .position(|&b| b == b'\n')
            .context("pane screen state missing")?;
        let state = std::str::from_utf8(&output[..split])?;
        let mut fields = state.split(' ');
        let mut number =
            || -> Result<u16> { Ok(fields.next().context("pane screen state field")?.parse()?) };
        let cursor = (number()?, number()?);
        let alternate_screen = match number()? {
            0 => false,
            1 => true,
            _ => anyhow::bail!("pane alternate screen state"),
        };
        Ok(Self {
            cursor,
            alternate_screen,
            content: output[split + 1..].to_vec(),
        })
    }
}

/// The unchanged manual terminal path. Caller records dispatch before calling.
pub async fn paste_input(tmux: &Tmux, target: &str, operation: Uuid, bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() <= 4096, "input bound");
    if let Some(key) = transport::terminal_key(bytes) {
        tmux.run(&["send-keys", "-t", target, key], None).await?;
    } else {
        let name = operation.to_string();
        tmux.run(&["load-buffer", "-b", &name, "-"], Some(bytes))
            .await?;
        tmux.run(
            &["paste-buffer", "-r", "-d", "-b", &name, "-t", target],
            None,
        )
        .await?;
    }
    Ok(())
}

/// One identified tmux session. The caller owns the container and login store.
pub struct Session {
    tmux: Tmux,
    target: String,
    instance: Uuid,
    marker: PathBuf,
}
/// Proof that tmux accepted termination of this instance and then reported it absent.
/// This proves session termination, not container or escaped-descendant termination.
#[derive(Debug)]
pub struct StopProof {
    instance: Uuid,
    target: String,
}
impl StopProof {
    pub fn instance(&self) -> Uuid {
        self.instance
    }
    pub fn target(&self) -> &str {
        &self.target
    }
}
impl Session {
    /// `script` is the prepared provider launch script inside the endpoint's filesystem.
    /// Use a dedicated socket per container; marker must match the installed hooks.
    pub async fn start(
        tmux: Tmux,
        name: &str,
        instance: Uuid,
        script: &Path,
        marker: &Path,
    ) -> Result<Self> {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "invalid session name"
        );
        tmux.remove_marker(marker).await?;
        let script = script
            .to_str()
            .context("script UTF-8")?
            .replace('\'', "'\\''");
        tmux.run(
            &[
                "new-session",
                "-d",
                "-s",
                name,
                "-x",
                "120",
                "-y",
                "40",
                &format!("exec /bin/bash '{script}'"),
                ";",
                "set-option",
                "-t",
                name,
                "@aq_instance",
                &instance.to_string(),
            ],
            None,
        )
        .await?;
        Self::adopt(tmux, name, instance, marker).await
    }
    pub async fn adopt(tmux: Tmux, name: &str, instance: Uuid, marker: &Path) -> Result<Self> {
        let bytes = tmux
            .run(
                &[
                    "display-message",
                    "-p",
                    "-t",
                    name,
                    "#{session_name} #{session_id} #{@aq_instance}",
                ],
                None,
            )
            .await?;
        let text = std::str::from_utf8(&bytes)?.trim();
        let (found_name, identity) = text.split_once(' ').context("session name missing")?;
        ensure!(found_name == name, "session name mismatch");
        let (target, found) = identity
            .split_once(' ')
            .context("session identity missing")?;
        ensure!(
            found == instance.to_string()
                && target.len() > 1
                && target.starts_with('$')
                && target[1..].bytes().all(|b| b.is_ascii_digit()),
            "session instance mismatch"
        );
        Ok(Self {
            tmux,
            target: target.into(),
            instance,
            marker: marker.into(),
        })
    }
    async fn verify(&self) -> Result<()> {
        let bytes = self
            .tmux
            .run(
                &[
                    "display-message",
                    "-p",
                    "-t",
                    &self.target,
                    "#{@aq_instance}",
                ],
                None,
            )
            .await?;
        ensure!(
            std::str::from_utf8(&bytes)?.trim() == self.instance.to_string(),
            "session instance mismatch"
        );
        Ok(())
    }
    pub async fn is_alive(&self) -> Result<bool> {
        let output = self
            .tmux
            .output(&["has-session", "-t", &self.target])
            .await?;
        match output.status.code() {
            Some(0) => {
                self.verify().await?;
                Ok(true)
            }
            Some(1) => Ok(false),
            _ => anyhow::bail!("tmux liveness unavailable"),
        }
    }
    pub async fn is_idle(&self) -> Result<bool> {
        self.verify().await?;
        let Some(bytes) = self.tmux.marker(&self.marker).await? else {
            return Ok(false);
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return Ok(false);
        };
        let event = value["hook_event_name"]
            .as_str()
            .is_some_and(|s| matches!(s, "Stop" | "StopFailure"))
            || value["type"] == "agent-turn-complete";
        Ok(event && aq_handoff_note::harness::stop_stream(&bytes).is_some())
    }
    /// The durable record is created before any input, including Enter. Reusing an
    /// operation after a crash never replays uncertain input. Returns false on replay.
    pub async fn type_line(
        &self,
        operation: Uuid,
        record_directory: &Path,
        line: &str,
    ) -> Result<bool> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        ensure!(
            line.len() <= 4096 && !line.contains(['\n', '\r', '\0', '\x1b']),
            "invalid input line"
        );
        self.verify().await?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(record_directory.join(format!("input-{operation}")));
        let mut file = match file {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        file.write_all(b"dispatched")?;
        file.sync_all()?;
        std::fs::File::open(record_directory)?.sync_all()?;
        self.tmux.remove_marker(&self.marker).await?;
        // Bracketed (-p) when the CLI enabled it. Codex reads fast unbracketed
        // input as a paste burst and turns an Enter after it into a newline.
        let (name, target) = (operation.to_string(), self.target.as_str());
        self.tmux
            .run(&["load-buffer", "-b", &name, "-"], Some(line.as_bytes()))
            .await?;
        let paste = ["paste-buffer", "-p", "-r", "-d", "-b", &name, "-t", target];
        self.tmux.run(&paste, None).await?;
        paste_input(&self.tmux, &self.target, operation, b"\r").await?;
        Ok(true)
    }
    /// Disposable read-only observation; dropping it leaves the session running.
    pub async fn observe(&self, columns: u16, rows: u16) -> Result<Observer> {
        self.verify().await?;
        let mut command = self.tmux.command(false, true);
        command.args([
            "attach-session",
            "-E",
            "-f",
            "ignore-size,read-only",
            "-t",
            &self.target,
        ]);
        Ok(Observer(pty::Pty::command(command, columns, rows)?))
    }
    pub async fn stop(self) -> Result<StopProof> {
        self.verify().await?;
        self.tmux
            .run(&["kill-session", "-t", &self.target], None)
            .await?;
        let output = self
            .tmux
            .output(&["has-session", "-t", &self.target])
            .await?;
        ensure!(output.status.code() == Some(1), "session stop not proven");
        Ok(StopProof {
            instance: self.instance,
            target: self.target,
        })
    }
}
/// Read-only PTY relay. No input or pane-resize capability is exposed.
pub struct Observer(pty::Pty);
impl Observer {
    pub async fn read(&self) -> Result<Vec<u8>> {
        self.0.read().await
    }
}

#[cfg(test)]
mod tests;
