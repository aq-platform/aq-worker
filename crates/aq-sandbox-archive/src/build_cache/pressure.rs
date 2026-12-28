//! Admission is already blocked. Reclaim only known rebuildable outputs on the
//! affected device, using free space instead of walking every build tree for size.
use super::*;
use crate::docker_engine::{DaemonStorage, Statvfs};
use std::os::unix::fs::OpenOptionsExt;

// A missing lock during recovery is ambiguous. Never create or follow one.
fn existing_lock(dir: &Path) -> Result<CacheLock> {
    let path = dir.join("lock");
    ensure!(fs::symlink_metadata(&path)?.is_file(), "unknown lock type");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let held = lock_file(file, &path, false)?;
    let meta = held.file.metadata()?;
    let named = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.len() == 0
            && meta.mode() & 0o600 == 0o600
            && (meta.dev(), meta.ino()) == (named.dev(), named.ino()),
        "unrecognized cache lock"
    );
    Ok(held)
}

fn directory(path: &Path, device: u64) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.dev() == device,
        "unknown cache directory"
    );
    Ok(())
}

fn hash_suffix(text: &str) -> bool {
    text.len() == 16
        && text
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn generation_name(id: &str) -> bool {
    id.split_once('-').is_some_and(|(ms, hash)| {
        ms.len() == 13 && ms.bytes().all(|b| b.is_ascii_digit()) && hash_suffix(hash)
    })
}

fn members(parent: &Path, device: u64) -> Result<Vec<PathBuf>> {
    directory(parent, device)?;
    fs::read_dir(parent)?
        .map(|entry| {
            let path = entry?.path();
            directory(&path, device)?;
            Ok(path)
        })
        .collect()
}

#[derive(Default)]
struct Candidates {
    slots: Vec<(std::time::SystemTime, PathBuf, Option<PathBuf>)>,
    sealed: BTreeSet<PathBuf>,
}

impl Candidates {
    // Read all dependency markers before deleting anything in this project.
    // Even slots with inaccessible locks can pin a generation.
    fn scan(project: &Path, device: u64) -> Result<Self> {
        let mut found = Self::default();
        for variant in subdirs(project)? {
            directory(&variant, device)?;
            ensure!(
                name(&variant)
                    .split_once('-')
                    .is_some_and(|(template, hash)| template
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric())
                        && hash_suffix(hash)),
                "unknown toolchain key"
            );
            let gen_root = variant.join("gen");
            for generation in members(&gen_root, device)? {
                ensure!(
                    generation_name(name(&generation)),
                    "unknown cache generation"
                );
                let done = generation.join("done");
                if directory(&done, device).is_ok()
                    && fs::symlink_metadata(done.join("ok")).is_ok_and(|m| m.is_file())
                    && fs::symlink_metadata(generation.join("ledger.json"))
                        .is_ok_and(|m| m.is_file())
                {
                    found.sealed.insert(generation);
                }
            }
            for slot in members(&variant.join("slot"), device)? {
                ensure!(
                    Uuid::parse_str(name(&slot))?.to_string() == name(&slot),
                    "unknown cache slot"
                );
                let pointer = slot.join("gen");
                let meta = fs::symlink_metadata(&pointer)?;
                ensure!(meta.is_file() && meta.len() <= 30, "unknown overlay marker");
                let id = fs::read_to_string(pointer)?;
                let base = if id.is_empty() {
                    None
                } else {
                    ensure!(generation_name(&id), "unknown overlay target");
                    let generation = gen_root.join(id);
                    ensure!(
                        found.sealed.contains(&generation),
                        "unsealed overlay target"
                    );
                    Some(generation)
                };
                let used = fs::symlink_metadata(slot.join("lock"))?.modified()?;
                found.slots.push((used, slot, base));
            }
        }
        found.slots.sort();
        Ok(found)
    }

    // The project lock excludes new openers and new generations. The slot
    // lock also excludes attempts that were running when the scan began.
    fn evict(self, remove_one: &mut impl FnMut(&Path) -> Result<bool>) -> Result<()> {
        let mut pinned = BTreeSet::new();
        for (_, slot, base) in self.slots {
            if let Ok(_held) = existing_lock(&slot)
                && remove_one(&slot)?
            {
                continue;
            }
            pinned.extend(base);
        }
        let mut sealed = Vec::from_iter(self.sealed);
        sealed.sort_by_key(|g| created_ms(g));
        for generation in sealed {
            if !pinned.contains(&generation) {
                remove_one(&generation)?;
            }
        }
        Ok(())
    }
}

impl BuildCacheConfig {
    /// Number of removed cache entries. Admission remeasures the daemon's
    /// actual storage rather than trusting an estimate of the space reclaimed.
    pub(crate) fn relieve_pressure(&self, storage: &DaemonStorage, stats: &dyn Statvfs) -> u64 {
        let root = &self.0.root;
        if self.0.node.get().is_none() || root.canonicalize().ok().as_ref() != Some(root) {
            return 0;
        }
        // Only one pressure sweep per root, even across independent pollers.
        let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(root)
        else {
            return 0;
        };
        let Ok(_sweep) = lock_file(file, root, false) else {
            return 0;
        };
        let Ok(device) = fs::metadata(root).map(|m| m.dev()) else {
            return 0;
        };
        let mut affected = None;
        for path in std::iter::once(&storage.graph).chain(&storage.volumes) {
            let Ok(meta) = fs::metadata(path) else {
                return 0;
            };
            if meta.dev() == device {
                affected = Some(path);
            }
        }
        let Some(path) = affected else {
            return 0;
        };
        let mut removed = 0;
        let mut remove_one = |path_to_remove: &Path| -> Result<bool> {
            let minimum = self
                .0
                .node
                .get()
                .context("headroom unreported")?
                .sandbox_headroom_bytes
                .max(1);
            ensure!(
                stats.statvfs(path)?.free_bytes < minimum,
                "no disk pressure"
            );
            remove(path_to_remove);
            let gone = !path_to_remove.try_exists()?;
            removed += u64::from(gone);
            Ok(gone)
        };
        for id in self.0.projects.keys() {
            let project = root.join(id.to_string());
            if directory(&project, device).is_err() {
                continue;
            }
            let Ok(_held) = existing_lock(&project) else {
                continue;
            };
            let Ok(candidates) = Candidates::scan(&project, device) else {
                continue;
            };
            if candidates.evict(&mut remove_one).is_err() {
                break;
            }
        }
        if removed > 0 {
            tracing::info!(
                removed,
                "reclaimed idle build cache entries for sandbox admission"
            );
        }
        removed
    }
}
