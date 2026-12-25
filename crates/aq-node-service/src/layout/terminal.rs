use super::*;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
};
use uuid::Uuid;

const STAGED: &str = ".terminal-moving";
const CHECKOUT: &str = "terminal-managed-checkout.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedCheckout {
    pub workspace_id: Uuid,
    pub repository_id: Uuid,
}

impl ManagedCheckout {
    fn relative_checkout(self) -> PathBuf {
        Path::new("git/workspaces").join(self.workspace_id.to_string())
    }

    fn pool(self) -> PathBuf {
        Path::new("repositories")
            .join(self.repository_id.to_string())
            .join("objects.git/objects")
    }

    fn alternates(self, root: &Path) -> Result<PathBuf> {
        let pool = root.join("git").join(self.pool());
        let file = root
            .join(self.relative_checkout())
            .join(".git/objects/info/alternates");
        ensure!(
            !self.workspace_id.is_nil()
                && !self.repository_id.is_nil()
                && pool.is_dir()
                && pool.canonicalize()? == pool
                && file.canonicalize()? == file,
            "managed checkout alternates or object pool changed"
        );
        Ok(file)
    }

    fn absolute_alternate(self, original: &Path) -> Vec<u8> {
        alternate_line(&original.join("git").join(self.pool()))
    }

    fn rebase_alternate(self, stage: &Path, original: &Path) -> Result<()> {
        let file = self.alternates(stage)?;
        let relative = alternate_line(&Path::new("../../../..").join(self.pool()));
        let recorded = read_regular(&file)?;
        if recorded != relative {
            ensure!(
                recorded == self.absolute_alternate(original),
                "managed checkout alternate differs from the original object pool"
            );
            write_private(&file, &relative)?;
        }
        File::open(
            file.parent()
                .context("managed checkout alternates directory")?,
        )?
        .sync_all()?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StagedCheckout {
    attempt: Uuid,
    generation: u64,
    managed: ManagedCheckout,
}

impl Layout {
    /// Move a confirmed terminal generation outside the polling lifecycle.
    pub(crate) fn detach_terminal(
        &self,
        slot: u32,
        attempt: Uuid,
        generation: u64,
        managed: Option<ManagedCheckout>,
    ) -> Result<PathBuf> {
        let current = self.current(slot);
        let held = lock_state(&current)?;
        let target = self.terminal_custody(slot, attempt, generation);
        require_absent(&target)?;
        let parent = File::open(self.slot_state(slot))?;
        if let Some(managed) = managed {
            let _git_owner = lock_git(&current)?;
            let staged = StagedCheckout {
                attempt,
                generation,
                managed,
            };
            let stage = self.slot_state(slot).join(STAGED);
            require_absent(&stage)?;
            staged.prepare(&current, &stage, &parent)?;
            return self.finish_staged(slot, &stage, &held, &parent, staged);
        }
        wipe_materials(&current)?;
        sync_terminal_tree(&current).context("sync terminal custody before detaching")?;
        rename_custody(&current, &target, &parent)?;
        Ok(target)
    }

    pub(crate) fn resume_terminal_detach(&self, slot: u32) -> Result<()> {
        let stage = self.slot_state(slot).join(STAGED);
        match stage.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            entry => {
                entry?;
            }
        }
        let held = lock_state(&stage)?;
        let _git_owner = lock_git(&stage)?;
        require_absent(&self.current(slot))?;
        let staged = serde_json::from_slice(&read_regular(&stage.join(CHECKOUT))?)?;
        let parent = File::open(self.slot_state(slot))?;
        self.finish_staged(slot, &stage, &held, &parent, staged)?;
        Ok(())
    }

    fn finish_staged(
        &self,
        slot: u32,
        stage: &Path,
        held: &File,
        parent: &File,
        staged: StagedCheckout,
    ) -> Result<PathBuf> {
        crate::session::check_state_root(stage, held)?;
        ensure!(
            !staged.attempt.is_nil() && staged.generation > 0,
            "invalid staged terminal attempt or generation"
        );
        let target = self.terminal_custody(slot, staged.attempt, staged.generation);
        require_absent(&target)?;
        staged
            .managed
            .rebase_alternate(stage, &self.current(slot))?;
        rename_custody(stage, &target, parent)?;
        Ok(target)
    }

    pub fn retained_checkout(&self, slot: u32, attempt: Uuid, generation: u64) -> Result<PathBuf> {
        let root = self.terminal_custody(slot, attempt, generation);
        let marker = root.join(CHECKOUT);
        match marker.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(root.join("git/worktrees").join(attempt.to_string()))
            }
            entry => {
                entry?;
                let staged: StagedCheckout = serde_json::from_slice(&read_regular(&marker)?)?;
                ensure!(
                    staged.attempt == attempt && staged.generation == generation,
                    "terminal checkout identity mismatch"
                );
                Ok(root.join(staged.managed.relative_checkout()))
            }
        }
    }
}

impl StagedCheckout {
    /// The private staging name fences polling across a crash after the first
    /// rename. AQ Git still validates the original alternate up to this point.
    fn prepare(&self, current: &Path, stage: &Path, parent: &File) -> Result<()> {
        ensure!(
            read_regular(&self.managed.alternates(current)?)?
                == self.managed.absolute_alternate(current),
            "managed checkout alternate differs from the original object pool"
        );
        write_private(&current.join(CHECKOUT), &serde_json::to_vec(self)?)?;
        wipe_materials(current)?;
        sync_terminal_tree(current).context("sync terminal custody before detaching")?;
        rename_custody(current, stage, parent)
    }
}

fn lock_state(path: &Path) -> Result<crate::owner_lock::OwnerLock> {
    // Detachment mutates custody: wait for brief inspections, but refuse another owner.
    crate::session::own_state_root(path)
}

fn lock_git(root: &Path) -> Result<File> {
    let git = root.join("git");
    ensure!(
        git.canonicalize()? == git,
        "managed Git root follows a symlink"
    );
    let held = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(git.join("owner.lock"))
        .context("open AQ Git owner lock for terminal custody")?;
    let metadata = held.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "managed Git scope already owned or its lock changed"
    );
    Ok(held)
}

fn require_absent(path: &Path) -> Result<()> {
    ensure!(
        path.symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "terminal custody destination {} already exists or is inaccessible",
        path.display()
    );
    Ok(())
}

fn rename_custody(source: &Path, target: &Path, parent: &File) -> Result<()> {
    std::fs::rename(source, target)
        .with_context(|| format!("move custody to {}", target.display()))?;
    parent
        .sync_all()
        .context("sync terminal custody directory name")
}

fn alternate_line(path: &Path) -> Vec<u8> {
    let mut line = path.as_os_str().as_bytes().to_vec();
    line.push(b'\n');
    line
}

fn read_regular(path: &Path) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.uid() == unsafe { libc::geteuid() },
        "invalid terminal custody file"
    );
    let mut bytes = Vec::new();
    file.take(8193).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 8192, "terminal custody file too large");
    Ok(bytes)
}

fn sync_terminal_tree(path: &Path) -> Result<()> {
    let kind = path.symlink_metadata()?.file_type();
    if kind.is_dir() {
        for entry in path.read_dir()? {
            sync_terminal_tree(&entry?.path())?;
        }
    }
    if kind.is_dir() || kind.is_file() {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("sync {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_obtains_the_slot_after_the_terminal_layout_owner_releases_it() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            node: None,
            config_dir: dir.path().join("cfg"),
            state_root: dir.path().join("state"),
            runtime_root: dir.path().join("run/runtime"),
        };
        // Both acquisition sites use this guard: current before detach, and the
        // same directory inode under .terminal-moving when resuming after a crash.
        let current = layout.fresh_current(9).unwrap();
        let stage = layout.slot_state(9).join(STAGED);
        for root in [&current, &stage] {
            if root == &stage {
                std::fs::rename(&current, &stage).unwrap();
            }
            let terminal = lock_state(root).unwrap();
            let inherited = terminal.try_clone().unwrap();
            let competing = crate::session::own_state_root(root);
            assert_eq!(
                competing
                    .err()
                    .unwrap()
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert!(crate::session::inspect_state_root(root).is_err());
            drop(terminal);
            // No sleeps or scheduler race: orderly release must unlock even while
            // an unrelated fork's copy of the file description remains open.
            let recovery = crate::session::own_state_root(root).unwrap();
            drop(inherited);
            assert!(lock_state(root).is_err());
            drop(recovery);
            lock_state(root).unwrap();
        }
    }

    #[test]
    fn terminal_detach_resumes_a_staged_managed_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            node: None,
            config_dir: dir.path().join("cfg"),
            state_root: dir.path().join("state"),
            runtime_root: dir.path().join("run/runtime"),
        };
        let slot = 9;
        let current = layout.fresh_current(slot).unwrap();
        write_private(&current.join("git/owner.lock"), b"").unwrap();
        let staged = StagedCheckout {
            attempt: Uuid::new_v4(),
            generation: 2,
            managed: ManagedCheckout {
                workspace_id: Uuid::new_v4(),
                repository_id: Uuid::new_v4(),
            },
        };
        let pool = Path::new("git").join(staged.managed.pool());
        let alternate = staged
            .managed
            .relative_checkout()
            .join(".git/objects/info/alternates");
        std::fs::create_dir_all(current.join(&pool)).unwrap();
        write_private(
            &current.join(&alternate),
            &staged.managed.absolute_alternate(&current),
        )
        .unwrap();
        write_private(&current.join("journal/audit"), b"original stop proof").unwrap();
        write_private(&current.join("materials/0/material.bin"), b"material").unwrap();
        let target = layout.terminal_custody(slot, staged.attempt, staged.generation);
        let stage = layout.slot_state(slot).join(STAGED);
        let git_owner = lock_git(&current).unwrap();
        assert!(
            layout
                .detach_terminal(
                    slot,
                    staged.attempt,
                    staged.generation,
                    Some(staged.managed)
                )
                .is_err()
        );
        drop(git_owner);
        let held = lock_state(&current).unwrap();
        let parent = File::open(layout.slot_state(slot)).unwrap();
        assert!(
            layout
                .detach_terminal(
                    slot,
                    staged.attempt,
                    staged.generation,
                    Some(staged.managed)
                )
                .is_err()
        );
        staged.prepare(&current, &stage, &parent).unwrap();
        assert!(layout.resume_terminal_detach(slot).is_err());
        assert!(!current.exists() && !target.exists());
        drop(held);
        // Also survive a restart after rewriting the alternate but before the final rename.
        staged.managed.rebase_alternate(&stage, &current).unwrap();
        layout.resume_terminal_detach(slot).unwrap();
        layout.resume_terminal_detach(slot).unwrap();
        assert!(!stage.exists());
        assert_eq!(
            std::fs::read(target.join("journal/audit")).unwrap(),
            b"original stop proof"
        );
        assert!(!target.join("materials/0/material.bin").exists());
        let path = layout
            .retained_checkout(slot, staged.attempt, staged.generation)
            .unwrap();
        assert_eq!(path, target.join(staged.managed.relative_checkout()));
        let relative = std::fs::read_to_string(target.join(alternate)).unwrap();
        assert_eq!(
            path.join(".git/objects")
                .join(relative.trim())
                .canonicalize()
                .unwrap(),
            target.join(pool)
        );
        assert!(layout.fresh_current(slot).is_ok());
    }
}
