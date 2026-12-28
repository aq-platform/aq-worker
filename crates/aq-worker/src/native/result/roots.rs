//! Actual retained source directory custody; no reopen from history.
use super::history::DirectoryPin;
use crate::native::journal::RecoveryHold;
use anyhow::{Result, ensure};
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{Error, ErrorKind},
    mem::MaybeUninit,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};
pub(super) struct SourceRoots {
    git: File,
    workspace: File,
    git_path: PathBuf,
    workspace_path: PathBuf,
    pid: u32,
}
fn open(path: &Path) -> Result<File> {
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "result source canonical route"
    );
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0,
        "result source directory owner/mode"
    );
    Ok(f)
}
fn pin(f: &File) -> Result<DirectoryPin> {
    let m = f.metadata()?;
    Ok(DirectoryPin {
        device: m.dev(),
        inode: m.ino(),
    })
}

fn recorded_path_absent(git: &Path, git_dir: &File, workspace: &Path) -> Result<bool> {
    let (Some(parent), Some(name)) = (workspace.parent(), workspace.file_name()) else {
        return Ok(false);
    };
    let parent_dir = open(parent)?;
    let name = CString::new(name.as_bytes())?;
    let mut metadata = MaybeUninit::<libc::stat>::uninit();
    // Look up just the final entry in the open directory, including a dangling
    // symlink. The kernel writes into metadata only during this call.
    let status = unsafe {
        libc::fstatat(
            parent_dir.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    let absent = status == -1 && Error::last_os_error().kind() == ErrorKind::NotFound;
    // Require both directory handles to still match the recorded route.
    Ok(absent && pin(git_dir)? == pin(&open(git)?)? && pin(&parent_dir)? == pin(&open(parent)?)?)
}

impl SourceRoots {
    pub(super) fn new(git: &Path, workspace: &Path) -> Result<Self> {
        Self::open(git, workspace, None)
    }

    pub(super) fn reopen(
        git: &Path,
        workspace: &Path,
        pins: (&DirectoryPin, &DirectoryPin),
    ) -> Result<Self> {
        Self::open(git, workspace, Some(pins)).map_err(|error| {
            if error.is::<RecoveryHold>() {
                error
            } else {
                RecoveryHold("result_source_workspace_changed", error).into()
            }
        })
    }

    fn open(
        git: &Path,
        workspace: &Path,
        pins: Option<(&DirectoryPin, &DirectoryPin)>,
    ) -> Result<Self> {
        ensure!(
            workspace.starts_with(git) && workspace != git,
            "result source workspace outside original Git root"
        );
        let git_dir = open(git)?;
        if let Some((expected, _)) = pins {
            ensure!(
                &pin(&git_dir)? == expected,
                "salvage Git root differs from the launch"
            );
        }
        let workspace_dir = open(workspace).map_err(|error| {
            if pins.is_some()
                && error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == ErrorKind::NotFound)
                && recorded_path_absent(git, &git_dir, workspace).unwrap_or(false)
            {
                // This only describes the recorded path under the pinned Git root.
                RecoveryHold("result_source_workspace_missing", error).into()
            } else {
                error
            }
        })?;
        if let Some((_, expected)) = pins {
            ensure!(
                &pin(&workspace_dir)? == expected,
                "salvage workspace differs from the launch"
            );
        }
        Ok(Self {
            git: git_dir,
            workspace: workspace_dir,
            git_path: git.into(),
            workspace_path: workspace.into(),
            pid: std::process::id(),
        })
    }
    pub(super) fn pins(&self) -> Result<(DirectoryPin, DirectoryPin)> {
        Ok((pin(&self.git)?, pin(&self.workspace)?))
    }
    pub(super) fn verify(&self) -> Result<()> {
        ensure!(
            self.pid == std::process::id()
                && pin(&self.git)? == pin(&open(&self.git_path)?)?
                && pin(&self.workspace)? == pin(&open(&self.workspace_path)?)?,
            "result source root/workspace custody changed"
        );
        Ok(())
    }
}
