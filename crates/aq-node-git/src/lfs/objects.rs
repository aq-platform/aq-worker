//! Repository-local, verified LFS objects. No upstream URLs or credentials live here.
use crate::workspaces::{LfsManifest, SourceIdentity};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// Every read, including a local hit, needs fresh source authorization.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectRequest {
    pub attempt: Uuid,
    pub source: SourceIdentity,
    pub sha256: String,
    pub size: u64,
}

pub trait ObjectTransport {
    /// Check current authority for the whole identity, without downloading bytes.
    fn authorize(&self, request: &ObjectRequest) -> Result<()>;
    /// Stream only a missing object. The receiver verifies bytes before installation.
    fn open(&self, request: &ObjectRequest) -> Result<Box<dyn Read + '_>>;
}

pub(crate) fn digest_shape(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One Git LFS layout helper for cache installation, inspection and eviction.
pub fn object_path(repository: &Path, digest: &str) -> Result<PathBuf> {
    ensure!(digest_shape(digest), "invalid LFS object digest");
    Ok(repository
        .join("lfs/objects")
        .join(&digest[..2])
        .join(&digest[2..4])
        .join(digest))
}

fn directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "LFS storage directory alias"
    );
    Ok(())
}

fn open_lock(repository: &Path) -> Result<File> {
    directory(repository)?;
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(repository.join("aq-lfs.lock"))?)
}

struct RepositoryLock {
    file: File,
    owner_pid: u32,
}

impl RepositoryLock {
    fn from_locked(file: File) -> Self {
        Self {
            file,
            owner_pid: std::process::id(),
        }
    }

    fn shared(repository: &Path) -> Result<Self> {
        let file = open_lock(repository)?;
        FileExt::lock_shared(&file)?;
        Ok(Self::from_locked(file))
    }
}

impl Drop for RepositoryLock {
    fn drop(&mut self) {
        // A concurrent fork can keep this file description open until exec.
        // Release the lock when the acquiring process drops the guard.
        if self.owner_pid == std::process::id() {
            let _ = FileExt::unlock(&self.file);
        }
    }
}

pub(crate) fn verified_file(path: &Path, digest: &str, size: u64) -> Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() == size,
        "LFS object length differs from inventory"
    );
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    ensure!(
        format!("{:x}", hash.finalize()) == digest,
        "LFS object SHA-256 differs from inventory"
    );
    Ok(file)
}

fn storage_metadata(repository: &Path, digest: &str) -> Result<Option<fs::Metadata>> {
    let path = object_path(repository, digest)?;
    for directory in [
        repository.to_owned(),
        repository.join("lfs"),
        repository.join("lfs/objects"),
        repository.join("lfs/objects").join(&digest[..2]),
        path.parent().unwrap().to_owned(),
    ] {
        let metadata = match fs::symlink_metadata(directory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.is_dir(), "LFS storage directory alias");
    }
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "LFS object storage alias"
    );
    Ok(Some(metadata))
}

fn stored(repository: &Path, digest: &str, size: u64) -> Result<bool> {
    if storage_metadata(repository, digest)?.is_none() {
        return Ok(false);
    }
    let path = object_path(repository, digest)?;
    verified_file(&path, digest, size)?;
    Ok(true)
}

/// Holds a shared repository lock until hydration/placement ends. Eviction cannot
/// remove these objects. Paths are trusted-node paths, never sandbox metadata.
pub struct VerifiedObjects {
    _lease: RepositoryLock,
    pub(super) repository: PathBuf,
    pub(super) source: SourceIdentity,
    pub(super) attempt: Uuid,
    objects: BTreeMap<String, u64>,
    pub transferred_bytes: u64,
}

impl VerifiedObjects {
    pub fn unique_bytes(&self) -> Result<u64> {
        self.objects.values().try_fold(0u64, |n, size| {
            n.checked_add(*size).context("LFS byte accounting overflow")
        })
    }
    pub(crate) fn verify(&self, manifest: &LfsManifest) -> Result<()> {
        for entry in &manifest.entries {
            ensure!(
                self.objects.get(&entry.sha256) == Some(&entry.size),
                "LFS object not covered by active lease"
            );
            ensure!(
                stored(&self.repository, &entry.sha256, entry.size)?,
                "LFS leased object missing"
            );
        }
        Ok(())
    }
}

/// The root is a trusted repository belonging to `source.repository_id`.
/// Callers join that identity to the checkout before invoking this helper.
pub fn acquire(
    repository: &Path,
    attempt: Uuid,
    source: &SourceIdentity,
    manifest: &LfsManifest,
    transport: &impl ObjectTransport,
) -> Result<VerifiedObjects> {
    source.validate()?;
    ensure!(
        repository.file_name().and_then(|v| v.to_str())
            == Some(&format!("{}.git", source.repository_id)),
        "LFS repository scope differs"
    );
    ensure!(!attempt.is_nil(), "invalid LFS attempt");
    manifest.validate()?;
    let objects: BTreeMap<_, _> = manifest
        .entries
        .iter()
        .map(|e| (e.sha256.clone(), e.size))
        .collect();
    let requests: Vec<_> = objects
        .iter()
        .map(|(digest, size)| ObjectRequest {
            attempt,
            source: source.clone(),
            sha256: digest.clone(),
            size: *size,
        })
        .collect();
    let authorize = || -> Result<()> {
        for request in &requests {
            transport
                .authorize(request)
                .map_err(|_| anyhow::anyhow!("LFS source authorization is not current"))?;
        }
        Ok(())
    };
    authorize()?;
    let lease = RepositoryLock::shared(repository)?;
    let mut missing = false;
    for request in &requests {
        if !stored(repository, &request.sha256, request.size)? {
            missing = true;
        }
    }
    if !missing {
        authorize()?;
        return Ok(VerifiedObjects {
            _lease: lease,
            repository: repository.into(),
            source: source.clone(),
            attempt,
            objects,
            transferred_bytes: 0,
        });
    }
    directory(&repository.join("lfs"))?;
    directory(&repository.join("lfs/objects"))?;
    directory(&repository.join("lfs/incoming"))?;
    directory(&repository.join("lfs/locks"))?;
    let mut transferred_bytes = 0u64;
    for request in &requests {
        let path = object_path(repository, &request.sha256)?;
        let parent = path.parent().context("LFS object parent")?;
        directory(parent.parent().context("LFS object prefix")?)?;
        directory(parent)?;
        if stored(repository, &request.sha256, request.size)? {
            continue;
        }
        // Per-digest writers can proceed while other objects are in use. Never
        // delete lock files: a waiting writer may already hold an open handle.
        let writer = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(repository.join("lfs/locks").join(&request.sha256))?;
        writer.lock_exclusive()?;
        authorize()?;
        if stored(repository, &request.sha256, request.size)? {
            continue;
        }
        let mut input = transport
            .open(request)
            .map_err(|_| anyhow::anyhow!("authenticated LFS object transfer failed"))?;
        let mut temporary = tempfile::NamedTempFile::new_in(repository.join("lfs/incoming"))?;
        // Reserve before streaming. A disk refusal cannot become a partial cache hit.
        temporary
            .as_file()
            .allocate(request.size)
            .context("insufficient space for LFS object")?;
        let mut hash = Sha256::new();
        let mut length = 0u64;
        let mut buffer = [0; 65536];
        loop {
            let count = input
                .read(&mut buffer)
                .map_err(|_| anyhow::anyhow!("LFS object stream interrupted"))?;
            if count == 0 {
                break;
            }
            length = length
                .checked_add(count as u64)
                .context("LFS object length overflow")?;
            ensure!(length <= request.size, "LFS object exceeds approved length");
            temporary
                .write_all(&buffer[..count])
                .context("LFS object disk write failed")?;
            hash.update(&buffer[..count]);
        }
        ensure!(
            length == request.size,
            "LFS object stream shorter than approved length"
        );
        ensure!(
            format!("{:x}", hash.finalize()) == request.sha256,
            "LFS object SHA-256 differs from inventory"
        );
        authorize()?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&path)
            .map_err(|e| e.error)
            .context("LFS atomic object install failed")?;
        File::open(parent)?.sync_all()?;
        transferred_bytes = transferred_bytes
            .checked_add(length)
            .context("LFS byte accounting overflow")?;
    }
    authorize()?;
    let result = VerifiedObjects {
        _lease: lease,
        repository: repository.into(),
        source: source.clone(),
        attempt,
        objects,
        transferred_bytes,
    };
    result.verify(manifest)?;
    Ok(result)
}

fn read_pin_file(path: &Path) -> Result<BTreeSet<String>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .context("open LFS pending pin")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "LFS pending pin alias"
    );
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1_048_576, "LFS pending pin too large");
    let digests: BTreeSet<String> =
        serde_json::from_slice(&bytes).context("invalid LFS pending pin")?;
    for digest in &digests {
        ensure!(digest_shape(digest), "invalid LFS pending pin digest");
    }
    Ok(digests)
}

/// Durably pin pending/unacknowledged LFS objects for `owner` so disk cleanup
/// cannot remove the last pending copy across crashes or restarts.
pub fn pin_pending(repository: &Path, owner: Uuid, digests: &BTreeSet<String>) -> Result<()> {
    ensure!(!owner.is_nil(), "invalid LFS pending pin owner");
    for digest in digests {
        ensure!(digest_shape(digest), "invalid LFS pending pin digest");
    }
    if digests.is_empty() {
        return Ok(());
    }
    let _lease = RepositoryLock::shared(repository)?;
    directory(&repository.join("lfs"))?;
    let pending = repository.join("lfs/pending");
    directory(&pending)?;
    let path = pending.join(format!("{owner}.json"));
    let mut merged = match fs::symlink_metadata(&path) {
        Ok(_) => read_pin_file(&path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => return Err(error.into()),
    };
    merged.extend(digests.iter().cloned());
    let mut temporary = tempfile::NamedTempFile::new_in(&pending)?;
    temporary.write_all(&serde_json::to_vec(&merged)?)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(&path)
        .map_err(|e| e.error)
        .context("LFS pending pin atomic install failed")?;
    File::open(&pending)?.sync_all()?;
    Ok(())
}

/// Release an owner's durable pending LFS pin once its objects are confirmed
/// covered by a verified central receipt and no unpushed local ref needs them.
pub fn unpin_pending(repository: &Path, owner: Uuid) -> Result<()> {
    ensure!(!owner.is_nil(), "invalid LFS pending pin owner");
    if !repository.exists() {
        return Ok(());
    }
    let _lease = RepositoryLock::shared(repository)?;
    let pending = repository.join("lfs/pending");
    let path = pending.join(format!("{owner}.json"));
    match fs::remove_file(&path) {
        Ok(()) => {
            File::open(&pending)?.sync_all()?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// All digests durably pinned by pending checkpoints, interrupted uploads or
/// unpushed candidates in `repository`. Fails closed on any corrupt pin file.
pub fn pending_pins(repository: &Path) -> Result<BTreeSet<String>> {
    for dir in [
        repository.to_owned(),
        repository.join("lfs"),
        repository.join("lfs/pending"),
    ] {
        let metadata = match fs::symlink_metadata(&dir) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BTreeSet::new());
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.is_dir(), "LFS pending pin directory alias");
    }
    let pending = repository.join("lfs/pending");
    let mut pins = BTreeSet::new();
    for entry in fs::read_dir(&pending)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_str().is_some_and(|n| n.ends_with(".json")) {
            continue;
        }
        pins.extend(read_pin_file(&entry.path())?);
    }
    Ok(pins)
}

/// Evict only explicitly reconstructible digests. Pending/retained/backup pins
/// are supplied by their owner and joined with durable repository-local pending
/// pins; unknown files are preserved. Active repositories are skipped rather
/// than blocking the control path.
pub fn evict(
    repository: &Path,
    reconstructible: &BTreeSet<String>,
    pinned: &BTreeSet<String>,
) -> Result<u64> {
    let lease = open_lock(repository)?;
    if lease.try_lock_exclusive().is_err() {
        return Ok(0);
    }
    let _lease = RepositoryLock::from_locked(lease);
    let pending = pending_pins(repository)?;
    let mut removed = 0u64;
    for digest in reconstructible
        .iter()
        .filter(|digest| !pinned.contains(*digest) && !pending.contains(*digest))
    {
        let path = object_path(repository, digest)?;
        let Some(metadata) = storage_metadata(repository, digest)? else {
            continue;
        };
        fs::remove_file(&path)?;
        File::open(path.parent().context("LFS object parent")?)?.sync_all()?;
        removed = removed
            .checked_add(metadata.len())
            .context("LFS byte accounting overflow")?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
