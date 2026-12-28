//! Launching an explicitly selected local aq-git service.
use crate::client::{GitClient, validate_git_paths};
use anyhow::{Context, Result, ensure};
use std::{path::Path, time::Duration};
use uuid::Uuid;

/// Spawn aq-git with inherited permissions and terminate it if its supervisor dies.
/// The caller must validate the executable pin and paths before launching, then
/// validate endpoint readiness and own termination/reaping of the returned child.
pub fn spawn_service(
    executable: &Path,
    git_executable: &Path,
    root: &Path,
    socket: &Path,
) -> std::io::Result<std::process::Child> {
    let mut command = std::process::Command::new(executable);
    use std::os::unix::process::CommandExt;
    let runtime_pid = std::process::id() as libc::pid_t;
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != runtime_pid {
                libc::raise(libc::SIGTERM);
            }
            Ok(())
        });
    }
    command
        .arg("--state-dir")
        .arg(root)
        .arg("--listen")
        .arg(socket)
        .arg("--git-executable")
        .arg(git_executable)
        .arg("serve")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}

/// Explicit operator-selected executable pin. No service starts implicitly during polling.
pub struct GitService {
    child: std::process::Child,
    pub client: GitClient,
}

fn wait_for_service(
    child: &mut std::process::Child,
    socket: &Path,
    root: &Path,
) -> Result<GitClient> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    wait_for_service_with(child, socket, root, || {
        ensure!(
            std::time::Instant::now() < deadline,
            "aq-git service readiness deadline"
        );
        std::thread::sleep(Duration::from_millis(5));
        Ok(())
    })
}

fn wait_for_service_with(
    child: &mut std::process::Child,
    socket: &Path,
    root: &Path,
    mut wait: impl FnMut() -> Result<()>,
) -> Result<GitClient> {
    loop {
        ensure!(
            child.try_wait()?.is_none(),
            "aq-git service failed startup; inspect fence/configuration"
        );
        match validate_git_paths(socket, root) {
            Ok(_) => match GitClient::new(socket, root) {
                Ok(client) => return Ok(client),
                // A private socket may already be bound while listen is still
                // pending. Retry only endpoint availability, never a rejected
                // capability response or another protocol/transport failure.
                Err(error)
                    if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                        )
                    }) =>
                {
                    wait().with_context(|| format!("aq-git endpoint not ready: {error}"))?
                }
                Err(error) => return Err(error),
            },
            // aq-git binds before chmod(0600). Existence alone is not readiness;
            // never connect until all of the usual trust checks succeed.
            Err(error) => wait().with_context(|| format!("aq-git endpoint not ready: {error}"))?,
        }
    }
}

#[cfg(test)]
mod service_startup;

impl GitService {
    pub fn start(executable: &Path, expected_sha256: &str, root: &Path) -> Result<Self> {
        Self::start_with_git(executable, expected_sha256, root, Path::new("/usr/bin/git"))
    }
    pub fn start_with_git(
        executable: &Path,
        expected_sha256: &str,
        root: &Path,
        git_executable: &Path,
    ) -> Result<Self> {
        use sha2::{Digest, Sha256};
        ensure!(
            git_executable.is_absolute() && std::fs::metadata(git_executable)?.is_file(),
            "trusted absolute Git executable required"
        );
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        ensure!(
            executable.is_absolute() && root.is_absolute() && expected_sha256.len() == 64,
            "absolute trusted paths and binary SHA256 required"
        );
        let executable = std::fs::canonicalize(executable)?;
        ensure!(
            std::fs::metadata(&executable)?.permissions().mode() & 0o022 == 0,
            "aq-git binary writable by another identity"
        );
        ensure!(
            format!("{:x}", Sha256::digest(std::fs::read(&executable)?)) == expected_sha256,
            "aq-git executable pin mismatch"
        );
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        ensure!(
            !std::fs::symlink_metadata(root)?.file_type().is_symlink()
                && std::fs::metadata(root)?.permissions().mode() & 0o077 == 0,
            "aq-git root must be private"
        );
        let socket = root.join(format!("git-{}.sock", Uuid::new_v4()));
        let mut child = spawn_service(&executable, git_executable, root, &socket)?;
        match wait_for_service(&mut child, &socket, root) {
            Ok(client) => Ok(Self { child, client }),
            Err(e) => {
                stop_service(&mut child);
                Err(e)
            }
        }
    }
}
impl Drop for GitService {
    fn drop(&mut self) {
        stop_service(&mut self.child);
    }
}

fn stop_service(child: &mut std::process::Child) {
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Err(_) => return,
            Ok(None) => {}
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
