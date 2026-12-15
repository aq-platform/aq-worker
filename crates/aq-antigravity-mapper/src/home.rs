//! Private harness home and root-owned settings installation.
use crate::{AntigravityPaths, SETTINGS_JSON, login};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// Create a fresh owner-only directory; an existing path is refused.
pub fn create_private_home(path: &Path) -> Result<PathBuf> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .with_context(|| format!("create private harness home {}", path.display()))?;
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.mode() & 0o777 == 0o700 && meta.uid() == unsafe { libc::geteuid() },
        "private harness home is not an owner-only directory"
    );
    Ok(path.to_owned())
}

pub fn install(paths: AntigravityPaths<'_>) -> Result<()> {
    install_with_login(paths, None, false)
}

pub(crate) fn install_with_login(
    paths: AntigravityPaths<'_>,
    token: Option<&[u8]>,
    native: bool,
) -> Result<()> {
    paths.validate()?;
    let home_parent = paths
        .private_home
        .parent()
        .context("Antigravity home has no parent")?;
    for path in [paths.workspace, home_parent] {
        ensure!(
            path.canonicalize()? == path,
            "Antigravity paths must resolve without symlinks"
        );
    }
    let dir = paths.settings_dir;
    ensure_root_secure(
        dir.parent()
            .context("Antigravity settings directory has no parent")?,
    )?;
    let home = create_private_home(paths.private_home)?;
    let install = || {
        let settings = if let Some(token) = token {
            let file = home.join(login::RELATIVE_FILE);
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(file.parent().context("Antigravity login parent")?)?;
            let mut token_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(file)?;
            token_file.set_permissions(fs::Permissions::from_mode(0o600))?;
            token_file.write_all(token)?;
            token_file.sync_all()?;
            // The CLI selects Google sign-in when modelProvider is absent.
            br#"{"permissions":{"allow":["command(*)"],"deny":["write_file(/tmp)","read_url(*)","execute_url(*)","mcp(*)"]}}"#.as_slice()
        } else {
            SETTINGS_JSON
        };
        let native_settings;
        let settings = if native {
            let mut value: serde_json::Value = serde_json::from_slice(settings)?;
            value["showThinking"] = false.into();
            value["trustedWorkspaces"] = serde_json::json!([paths.workspace]);
            value["permissions"]["allow"] =
                serde_json::json!(["command(*)", "read_file(/aq/in/prompt)"]);
            native_settings = serde_json::to_vec(&value)?;
            native_settings.as_slice()
        } else {
            settings
        };
        write_root_settings(dir, &paths.settings_file(), settings)
    };
    if let Err(error) = install() {
        fs::remove_dir_all(home).context("remove incomplete Antigravity home")?;
        return Err(error);
    }
    Ok(())
}

pub(crate) fn read_login(home: &Path) -> Result<login::Login> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(login::RELATIVE_FILE))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.mode() & 0o7777 == 0o600 && meta.uid() == unsafe { libc::geteuid() },
        "Antigravity login file refused"
    );
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    file.take(login::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    login::Login::parse(&bytes)
}

pub fn write_root_settings(dir: &Path, settings: &Path, bytes: &[u8]) -> Result<()> {
    as_root(|| {
        DirBuilder::new()
            .mode(0o755)
            .create(dir)
            .with_context(|| format!("create system settings {}", dir.display()))?;
        let write = || {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW)
                .open(settings)?;
            file.set_permissions(fs::Permissions::from_mode(0o644))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            ensure_root_secure(settings)
        };
        let result = write();
        if result.is_err() {
            fs::remove_dir_all(dir).context("remove incomplete system settings")?;
        }
        result
    })
}

/// Require root ownership and disallow symlinks and group/other write access.
/// Directories must be traversable and the file readable by the agent uid.
pub fn ensure_root_secure(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "system settings path must be absolute");
    for (depth, at) in path.ancestors().enumerate() {
        let meta = fs::symlink_metadata(at)
            .with_context(|| format!("inspect root-owned system settings {}", at.display()))?;
        let mode = meta.mode();
        let reachable = if meta.is_dir() {
            mode & 0o001 != 0
        } else {
            depth == 0 && meta.is_file() && mode & 0o004 != 0
        };
        ensure!(
            meta.uid() == 0 && mode & 0o022 == 0 && reachable,
            "system settings require root-owned paths without group/other write access: {} (uid {}, mode {:o})",
            at.display(),
            meta.uid(),
            mode & 0o7777
        );
    }
    Ok(())
}

/// Run `op` with effective uid and gid 0. A root runner runs it inline; the
/// separated non-root runner switches one scoped thread through its retained
/// `CAP_SETUID`/`CAP_SETGID` (raw syscalls change only that thread).
fn as_root<T: Send>(op: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    if unsafe { libc::geteuid() } == 0 && unsafe { libc::getegid() } == 0 {
        return op();
    }
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let keep = libc::c_long::from(-1i32);
                ensure!(
                    unsafe { libc::syscall(libc::SYS_setresgid, keep, 0 as libc::c_long, keep) }
                        == 0
                        && unsafe {
                            libc::syscall(libc::SYS_setresuid, keep, 0 as libc::c_long, keep)
                        } == 0
                        && unsafe { libc::geteuid() } == 0
                        && unsafe { libc::getegid() } == 0,
                    "root identity for system settings refused: {}",
                    std::io::Error::last_os_error()
                );
                op()
            })
            .join()
            .map_err(|_| anyhow::anyhow!("system settings operation panicked"))?
    })
}
