//! A fork child inherits the file description. Only the acquiring process may unlock it.
use anyhow::{Context, Result};
use fs2::FileExt;
use std::fs::File;

pub struct OwnerLock {
    file: File,
    owner_pid: u32,
}
impl OwnerLock {
    pub fn acquire(file: File) -> Result<Self> {
        file.try_lock_exclusive()
            .context("another runtime owns journal")?;
        Ok(Self::from_locked(file))
    }
    pub(crate) fn from_locked(file: File) -> Self {
        Self {
            file,
            owner_pid: std::process::id(),
        }
    }
}
impl std::ops::Deref for OwnerLock {
    type Target = File;
    fn deref(&self) -> &File {
        &self.file
    }
}
impl Drop for OwnerLock {
    fn drop(&mut self) {
        if self.owner_pid == std::process::id() {
            let _ = FileExt::unlock(&self.file);
        }
    }
}

#[cfg(test)]
mod owner_lock_tests {
    use super::*;
    use std::fs::OpenOptions;

    #[test]
    fn forked_guard_drop_cannot_unlock_the_original_owner() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("owner.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let owner = OwnerLock::acquire(file).unwrap();
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
        if pid == 0 {
            // OwnerLock contains only a File and PID. In this forked copy its
            // Drop invokes getpid and File's close; no unlock or allocation.
            drop(owner);
            unsafe { libc::_exit(0) }
        }
        let mut status = 0;
        loop {
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            if waited == pid {
                break;
            }
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EINTR)
            );
        }
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(
            contender.try_lock_exclusive().is_err(),
            "child must not release parent's lock"
        );
        drop(owner);
        contender.try_lock_exclusive().unwrap();
    }
}
