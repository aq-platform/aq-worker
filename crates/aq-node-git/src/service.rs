//! Launching an explicitly selected local aq-git service.
use std::path::Path;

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
