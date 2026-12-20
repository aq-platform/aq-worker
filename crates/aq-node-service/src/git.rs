//! The worker-side aq-git child, a port of the exchange/stop steps of aq-server's
//! `scripts/ms1-node-run.py`.
use crate::config::AqGitConfig;
use anyhow::{Context, Result, bail, ensure};
use std::{
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::Path,
    process::Stdio,
    time::Duration,
};
#[cfg(test)]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::{
    io::AsyncWriteExt,
    net::UnixStream,
    process::{Child, Command},
};
use uuid::Uuid;

pub struct AqGit {
    child: Option<Child>,
    /// The leader's pid, taken at spawn: `Child::id` is gone once the leader is reaped, and
    /// the group (the engine) may outlive it.
    leader: Option<u32>,
    #[cfg(test)]
    socket: std::path::PathBuf,
}
/// What a SIGKILLed aq-git leaves behind (a crash, or `systemctl kill`): its socket, which a
/// new aq-git cannot bind, and its ownership fence (`incarnation.json` still active), which
/// makes a new aq-git refuse the state with `recovery_blocked`. Both are cleared only when no
/// process holds the state's `owner.lock`: aq-git's guard and engine hold it until they and
/// every descendant are gone.
async fn reclaim(config: &AqGitConfig, git_dir: &Path, socket: &Path) -> Result<()> {
    if let Ok(found) = std::fs::symlink_metadata(socket) {
        ensure!(
            found.file_type().is_socket(),
            "{} is not a socket; refusing to replace it",
            socket.display()
        );
        let probe = tokio::time::timeout(Duration::from_millis(250), UnixStream::connect(socket));
        match probe.await {
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
            Ok(Ok(_)) => bail!("a live aq-git still listens on {}", socket.display()),
            _ => bail!(
                "{} neither accepts nor refuses a connection; kept",
                socket.display()
            ),
        }
        ensure!(
            owner_gone(git_dir).await?,
            "the aq-git state {} is still owned by a live process; its socket {} is kept",
            git_dir.display(),
            socket.display()
        );
        let again = std::fs::symlink_metadata(socket)?;
        ensure!(
            (again.dev(), again.ino()) == (found.dev(), found.ino()),
            "{} changed while it was checked",
            socket.display()
        );
        std::fs::remove_file(socket).with_context(|| format!("remove {}", socket.display()))?;
        tracing::warn!(socket = %socket.display(), "removed the socket of a killed aq-git");
    }
    clear_fence(config, git_dir).await
}
/// True when no process holds `<git_dir>/owner.lock` (or it does not exist). Tried for up to
/// 250 ms: a child forked elsewhere in this process holds a copy of a lock descriptor until it
/// execs.
async fn owner_gone(git_dir: &Path) -> Result<bool> {
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(git_dir.join("owner.lock"));
    let lock = match lock {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        other => other.context("open the aq-git owner lock")?,
    };
    for _ in 0..25 {
        // SAFETY: a non-blocking flock on our own descriptor; released when `lock` drops.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(false)
}
/// Clears the ownership fence of a killed aq-git with `recovery clear-fence`, attesting the
/// free owner lock as the evidence that the old environment stopped.
async fn clear_fence(config: &AqGitConfig, git_dir: &Path) -> Result<()> {
    let Ok(bytes) = std::fs::read(git_dir.join("incarnation.json")) else {
        return Ok(());
    };
    let record: serde_json::Value =
        serde_json::from_slice(&bytes).context("decode aq-git incarnation.json")?;
    if record["active"] != true {
        return Ok(());
    }
    let incarnation = record["id"].as_str().context("aq-git incarnation id")?;
    ensure!(
        owner_gone(git_dir).await?,
        "the aq-git state {} is still owned by a live process",
        git_dir.display()
    );
    let id = Uuid::new_v4().to_string();
    let request = serde_json::json!({
        "protocol_version": 1, "request_id": id, "operation_id": id,
        "operation": "recovery.clear-fence",
        "params": {"expected_incarnation": incarnation, "old_environment_stopped": true,
            "reason": "aq-worker service: the previous aq-git of this slot was killed",
            "evidence": {"owner_lock": "free", "guard_pid": record["guard_pid"],
                "boot_id": record["boot_id"]}}});
    let mut child = Command::new(&config.binary)
        .arg("--state-dir")
        .arg(git_dir)
        .arg("--git-executable")
        .arg(&config.git_executable)
        .args(["--json", "--input", "-", "recovery", "clear-fence"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {}", config.binary.display()))?;
    let mut stdin = child.stdin.take().context("aq-git stdin")?;
    stdin.write_all(&serde_json::to_vec(&request)?).await?;
    drop(stdin);
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .context("aq-git recovery clear-fence did not finish")??;
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    ensure!(
        out.status.success() && reply["ok"] == true,
        "aq-git refused to clear the fence of its killed predecessor ({}): {}",
        out.status,
        brief(&reply["error"])
    );
    tracing::warn!(
        incarnation,
        "cleared the ownership fence of a killed aq-git (no process held its owner lock)"
    );
    Ok(())
}
fn brief(v: &serde_json::Value) -> String {
    v.to_string().chars().take(500).collect()
}
/// Checks the same trust invariants `aq_node_git::client::validate_git_paths` enforces:
/// real socket (not symlink) owned by this user with mode `0600` (no group/other bits),
/// and a private `git_dir` owned by this user. `aq-git` binds and listens before calling
/// `chmod(0600)`, so `AqGit::start` must wait until these checks pass before connecting.
fn socket_ready(socket: &Path, git_dir: &Path) -> Result<()> {
    let link =
        std::fs::symlink_metadata(socket).with_context(|| format!("stat {}", socket.display()))?;
    ensure!(
        !link.file_type().is_symlink(),
        "aq-git socket symlink refused"
    );
    let euid = unsafe { libc::geteuid() };
    ensure!(
        link.file_type().is_socket()
            && link.uid() == euid
            && link.permissions().mode() & 0o077 == 0,
        "untrusted aq-git socket {} (mode {:04o})",
        socket.display(),
        link.permissions().mode() & 0o7777
    );
    let root = std::fs::canonicalize(git_dir)
        .with_context(|| format!("canonicalize {}", git_dir.display()))?;
    let root_meta = std::fs::metadata(&root)?;
    ensure!(
        root_meta.is_dir()
            && root_meta.uid() == euid
            && root_meta.permissions().mode() & 0o077 == 0,
        "aq-git root {} must be private (mode {:04o})",
        root.display(),
        root_meta.permissions().mode() & 0o7777
    );
    Ok(())
}

impl AqGit {
    /// Spawns `<binary> --state-dir <dir>/git --listen <socket> --git-executable <git> serve`
    /// (stdio null, own process group) after `reclaim`, and waits up to 10 s until the socket
    /// is private (`0600`), owned by this user, and accepts a connection.
    pub async fn start(config: &AqGitConfig, state_dir: &Path, socket: &Path) -> Result<Self> {
        let git_dir = state_dir.join("git");
        if std::fs::symlink_metadata(&git_dir)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&git_dir)
                .with_context(|| format!("create {}", git_dir.display()))?;
        }
        reclaim(config, &git_dir, socket).await?;
        let mut command = Command::new(&config.binary);
        let worker = std::process::id() as libc::pid_t;
        // KillMode=process leaves the unit's other processes to us: aq-git ends with the
        // worker. The signal follows the spawning thread, a runtime worker that lives as long.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != worker {
                    libc::raise(libc::SIGTERM);
                }
                Ok(())
            });
        }
        let mut child = command
            .arg("--state-dir")
            .arg(&git_dir)
            .arg("--listen")
            .arg(socket)
            .arg("--git-executable")
            .arg(&config.git_executable)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start {}", config.binary.display()))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut last_error: Option<anyhow::Error> = None;
        loop {
            if let Some(status) = child.try_wait()? {
                bail!(
                    "worker-side aq-git exited ({status}) before it listened on {}",
                    socket.display()
                );
            }
            match socket_ready(socket, &git_dir) {
                Ok(()) => match UnixStream::connect(socket).await {
                    Ok(_) => break,
                    Err(e) => last_error = Some(e.into()),
                },
                Err(e) => last_error = Some(e),
            }
            if tokio::time::Instant::now() > deadline {
                let _ = child.kill().await;
                match last_error {
                    Some(e) => bail!(
                        "worker-side aq-git did not become ready on {}: {e:#}",
                        socket.display()
                    ),
                    None => bail!("worker-side aq-git did not listen"),
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(Self {
            leader: child.id(),
            child: Some(child),
            #[cfg(test)]
            socket: socket.to_path_buf(),
        })
    }
    #[cfg(test)]
    async fn exchange(&self, request: &serde_json::Value) -> Result<serde_json::Value> {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = UnixStream::connect(&self.socket)
                .await
                .context("connect to aq-git")?;
            stream
                .write_all(&[serde_json::to_vec(request)?, b"\n".to_vec()].concat())
                .await?;
            let mut line = Vec::new();
            BufReader::new(stream.take(65537))
                .read_until(b'\n', &mut line)
                .await?;
            ensure!(line.len() <= 65536, "aq-git reply too large");
            serde_json::from_slice(&line).context("decode aq-git reply")
        })
        .await
        .context("aq-git did not answer")?
    }
    /// SIGTERM, wait 10 s, then SIGKILL to its whole process group: aq-git's engine is a
    /// forked child that holds the state's owner lock and the socket.
    pub async fn stop(mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let pid = self.leader;
        if let Some(pid) = child.id() {
            // SAFETY: plain signal to our own child.
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
        let stopped = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        // Whatever remains of the group (an engine that outlived its guard) holds the owner
        // lock and the socket: SIGKILL the whole group, on a graceful exit too.
        kill_group(pid);
        if stopped.is_err() {
            child.kill().await?;
        }
        Ok(())
    }
}
/// SIGKILL to the process group `pid` leads (`process_group(0)`); ESRCH when it is gone.
/// Skipped when the group is already gone (the pid-recycle window is accepted).
fn kill_group(pid: Option<u32>) {
    if let Some(group) = pid.map(|p| -(p as i32)) {
        // SAFETY: probing, then signalling, the group of our own child.
        if unsafe { libc::kill(group, 0) } == 0 {
            unsafe { libc::kill(group, libc::SIGKILL) };
        }
    }
}
/// A dropped `AqGit` (the slot's task was cancelled) takes its whole process group with it, so
/// no engine survives holding the owner lock; `kill_on_drop` alone signals only the leader.
impl Drop for AqGit {
    fn drop(&mut self) {
        if self.child.is_some() {
            kill_group(self.leader);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
