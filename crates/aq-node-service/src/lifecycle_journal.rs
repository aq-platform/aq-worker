//! One durable JSON record per hibernation operation, bound to the digest of
//! the payload that created it. Repeats with the same digest recover the same
//! transition; a different payload under the same record is refused.
use anyhow::{Context, Result, bail};
use aq_lifecycle_protocol::Digest;
use serde::{Serialize, de::DeserializeOwned};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub trait Bound {
    fn bound_digest(&self) -> &Digest;
}

pub struct Journal {
    path: PathBuf,
}
impl Journal {
    pub fn new(dir: &Path, name: &str) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("journal dir {}", dir.display()))?;
        Ok(Self {
            path: dir.join(format!("{name}.json")),
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.path.with_extension("lock"))?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(file)
    }
    pub fn load<T: DeserializeOwned>(&self) -> Result<Option<T>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).context("hibernation journal record")?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("read hibernation journal"),
        }
    }
    pub fn store<T: Serialize>(&self, value: &T) -> Result<()> {
        durable_replace(&self.path, &serde_json::to_vec_pretty(value)?)
    }
    /// Load the record bound to `digest`, or create it with `init` and journal
    /// it before any effect. A record bound to another digest is a conflict.
    pub fn open_bound<T: Serialize + DeserializeOwned + Bound>(
        &self,
        digest: &Digest,
        init: impl FnOnce() -> Result<T>,
    ) -> Result<(T, bool)> {
        if let Some(existing) = self.load::<T>()? {
            if existing.bound_digest() != digest {
                bail!("hibernation journal is bound to a different payload digest");
            }
            return Ok((existing, false));
        }
        let value = init()?;
        self.store(&value)?;
        Ok((value, true))
    }
}

pub fn durable_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("state parent")?;
    let temporary = parent.join(format!(".guardian.{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        write_new_file(&temporary, bytes)?;
        std::fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    let _ = std::fs::remove_file(temporary);
    result
}
pub fn durable_new(path: &Path, bytes: &[u8]) -> Result<()> {
    write_new_file(path, bytes)?;
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}
fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct Rec {
        digest: Digest,
        n: u32,
    }
    impl Bound for Rec {
        fn bound_digest(&self) -> &Digest {
            &self.digest
        }
    }
    #[test]
    fn journal_recovers_same_digest_and_refuses_other() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::new(dir.path(), "op").unwrap();
        let a = Digest::of(b"a");
        let (first, created) = j
            .open_bound(&a, || {
                Ok(Rec {
                    digest: a.clone(),
                    n: 1,
                })
            })
            .unwrap();
        assert!(created);
        let (again, created) = j
            .open_bound(&a, || {
                Ok(Rec {
                    digest: a.clone(),
                    n: 2,
                })
            })
            .unwrap();
        assert!(!created);
        assert_eq!(first, again);
        let b = Digest::of(b"b");
        assert!(
            j.open_bound(&b, || Ok(Rec {
                digest: b.clone(),
                n: 3
            }))
            .is_err()
        );
    }
}
