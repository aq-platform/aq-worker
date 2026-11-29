//! A node's first fetch of a project's repository (its seed), and the
//! no-progress watch every fetch runs under.
//!
//! Central repositories reach gigabytes, and a node that has never fetched
//! one pulls all of it. A wall-clock limit kills such a fetch however steadily
//! it runs, and a killed fetch keeps nothing. Instead a fetch is stopped only
//! when nothing arrived for the stall window, and a seed is fetched in steps of
//! history (`--depth`, then `--deepen`): each finished step stays in the node's
//! repository, so a seed cut short continues from there on whichever slot
//! of the node next needs the project, instead of starting over.
use super::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

/// The time the fetch watch measures stalls by. Injected, so tests never
/// wait on a real clock.
pub trait Clock: Send + Sync {
    /// Monotonic time since an arbitrary origin.
    fn now(&self) -> Duration;
}

/// The process's monotonic clock.
pub struct Monotonic(Instant);

impl Default for Monotonic {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for Monotonic {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// When a fetch has stalled: what has arrived has not changed for `window`.
pub(crate) struct Stall {
    window: Duration,
    since: Duration,
    seen: u64,
}

impl Stall {
    pub(crate) fn new(window: Duration, now: Duration, arrived: u64) -> Self {
        Self {
            window,
            since: now,
            seen: arrived,
        }
    }

    /// `arrived` changes with every byte git reports or stores. Returns whether
    /// this is progress, or `Err` once nothing arrived for the window.
    pub(crate) fn observe(&mut self, now: Duration, arrived: u64) -> Result<bool, Duration> {
        if arrived != self.seen {
            (self.seen, self.since) = (arrived, now);
            return Ok(true);
        }
        let quiet = now.saturating_sub(self.since);
        if quiet >= self.window {
            return Err(quiet);
        }
        Ok(false)
    }
}

/// What a watched fetch reports at each progress: the repository's stored
/// pack bytes (the step in flight included) and git's last progress line.
pub(crate) type Report<'a> = &'a mut dyn FnMut(u64, &str);

/// The no-progress watch of one fetch into `repo`.
pub(crate) struct Watch<'a> {
    pub(crate) window: Duration,
    pub(crate) repo: PathBuf,
    pub(crate) report: Option<Report<'a>>,
}

/// Bytes of the repository's packs, the one being received included.
pub(crate) fn stored(repo: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(repo.join("objects/pack")) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Keeps the tail of a git pipe and counts every byte read from it.
#[derive(Clone, Default)]
pub(crate) struct Pipe {
    pub(crate) kept: Arc<Mutex<Vec<u8>>>,
    pub(crate) read: Arc<AtomicU64>,
}

/// Git's progress output over hours is large: only its tail is kept.
const KEPT: usize = 1 << 20;

impl Pipe {
    pub(crate) fn drain(
        &self,
        mut pipe: impl std::io::Read + Send + 'static,
    ) -> std::thread::JoinHandle<String> {
        let this = self.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                let n = match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let mut kept = this.kept.lock().unwrap_or_else(|e| e.into_inner());
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > KEPT {
                    let cut = kept.len() - KEPT;
                    kept.drain(..cut);
                }
                this.read.fetch_add(n as u64, Ordering::SeqCst);
            }
            let kept = this.kept.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&kept).into_owned()
        })
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.read.load(Ordering::SeqCst)
    }

    /// The last line git wrote, as one printable line.
    pub(crate) fn last_line(&self) -> String {
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        let start = kept.len().saturating_sub(4096);
        let text = String::from_utf8_lossy(&kept[start..]);
        line(&text)
    }
}

fn line(text: &str) -> String {
    let last = text
        .rsplit(['\r', '\n'])
        .find(|s| !s.trim().is_empty())
        .unwrap_or_default();
    last.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

/// Git's progress output as the lines a person reads: each rewritten line
/// (`\r`) only as it was last written.
pub(crate) fn settled(text: &str) -> String {
    text.lines()
        .filter_map(|l| l.rsplit('\r').find(|s| !s.trim().is_empty()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A seed in progress, kept beside the node's repositories (one per node and
/// repository, whichever slot runs it) until the seed is complete.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seeding {
    pub repository: Uuid,
    /// The repository's pack bytes on this node so far, the step in flight
    /// included.
    pub stored_bytes: u64,
    /// Fetch steps started, by every attempt of every slot.
    pub steps: u32,
    /// Git's last progress line of the running step.
    pub progress: String,
}

impl Seeding {
    /// `seeding repository <id>: N MB so far, step K: <git's progress>`. The
    /// total is not known before the last step: git's smart HTTP does not
    /// tell it.
    pub fn line(&self) -> String {
        let mb = self.stored_bytes / 1_000_000;
        let mut line = format!(
            "seeding repository {}: {mb} MB so far (total unknown), step {}",
            self.repository, self.steps
        );
        if !self.progress.is_empty() {
            line.push_str(": ");
            line.push_str(&self.progress);
        }
        line
    }
}

fn seeding_path(repositories: &Path, id: Uuid) -> PathBuf {
    repositories.join(format!("{id}.seeding.json"))
}

/// The seeds in progress on the node whose repositories are at `repositories`.
pub fn seeding(repositories: &Path) -> Vec<Seeding> {
    let Ok(entries) = std::fs::read_dir(repositories) else {
        return vec![];
    };
    let mut seeds: Vec<Seeding> = entries
        .filter_map(|e| {
            let path = e.ok()?.path();
            let name = path.file_name()?.to_str()?;
            name.ends_with(".seeding.json").then_some(())?;
            serde_json::from_slice(&std::fs::read(&path).ok()?).ok()
        })
        .collect();
    seeds.sort_by_key(|s| s.repository);
    seeds
}

/// Advisory: a lost write only leaves an older line.
fn publish(repositories: &Path, seed: &Seeding) {
    let path = seeding_path(repositories, seed.repository);
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let written = serde_json::to_vec(seed)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&temporary, bytes))
        .and_then(|()| std::fs::rename(&temporary, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
}

/// Fetches into a seeded repository: every branch of central aq-git under
/// [`TRACKING`].
const FETCH: [&str; 5] = [
    "fetch",
    "--quiet",
    "--prune",
    "--no-tags",
    "--no-write-fetch-head",
];

impl NodeGit {
    /// The repository holds central's branches with their whole history.
    pub(crate) fn seeded(&self, repo: &Path) -> Result<bool> {
        Ok(repo.join("HEAD").exists() && !repo.join("shallow").exists() && self.fetched(repo)?)
    }

    /// Some step of a seed finished: central's branches are tracked.
    fn fetched(&self, repo: &Path) -> Result<bool> {
        let refs = ["for-each-ref", "--count=1", "--format=%(refname)", TRACKING];
        Ok(!self.ok(repo, &refs, None)?.is_empty())
    }

    /// An incremental fetch of a seeded repository.
    pub(crate) fn fetch(
        &self,
        remote: &Remote,
        scope: Scope,
        url: &str,
        repo: &Path,
    ) -> Result<()> {
        self.fetch_with(remote, scope, url, repo, &[], None)
    }

    /// The seed of the repository `id`: continues from whatever earlier
    /// steps, on any slot of this node, left in `repo`. The caller holds the
    /// repository's lock.
    pub(crate) fn seed(
        &self,
        remote: &Remote,
        scope: Scope,
        url: &str,
        repo: &Path,
        id: Uuid,
    ) -> Result<()> {
        if !repo.join("HEAD").exists() {
            // Nothing a step finished survives without HEAD.
            let _ = std::fs::remove_dir_all(repo);
            std::fs::create_dir_all(repo)?;
            self.ok(repo, &["init", "--bare", "--quiet"], None)?;
        }
        let path = seeding_path(&self.repositories, id);
        let mut seed = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Seeding>(&b).ok())
            .filter(|s| s.repository == id)
            .unwrap_or(Seeding {
                repository: id,
                stored_bytes: 0,
                steps: 0,
                progress: String::new(),
            });
        let step = self.limits.seed_step.max(1);
        let mut unmoved = false;
        loop {
            let shallow = std::fs::read(repo.join("shallow")).ok();
            let fetched = self.fetched(repo)?;
            if fetched && shallow.is_none() {
                let _ = std::fs::remove_file(&path);
                return Ok(());
            }
            // A step killed with its process group left its lock behind; only
            // fetches, under the repository's lock held here, take it.
            let _ = std::fs::remove_file(repo.join("shallow.lock"));
            let depth = match (fetched, &shallow) {
                (false, _) => format!("--depth={step}"),
                // A deepen that moved no boundary cannot finish by deepening.
                (true, Some(_)) if unmoved => "--unshallow".to_owned(),
                (true, _) => format!("--deepen={step}"),
            };
            seed.steps += 1;
            seed.progress.clear();
            publish(&self.repositories, &seed);
            let mut last = None;
            let mut report = |stored: u64, line: &str| {
                let now = self.clock.now();
                // Git's progress line alone is published at most once a second.
                let recent = last.is_some_and(|t| now.saturating_sub(t) < Duration::from_secs(1));
                if recent && stored == seed.stored_bytes {
                    return;
                }
                last = Some(now);
                seed.stored_bytes = stored;
                seed.progress = line.to_owned();
                publish(&self.repositories, &seed);
            };
            let fetched = self.fetch_with(remote, scope, url, repo, &[&depth], Some(&mut report));
            if let Err(e) = fetched {
                seed.progress = format!("stopped: {}", line(&format!("{e:#}")));
                publish(&self.repositories, &seed);
                return Err(e);
            }
            unmoved = shallow.is_some() && std::fs::read(repo.join("shallow")).ok() == shallow;
            seed.stored_bytes = stored(repo);
        }
    }

    fn fetch_with(
        &self,
        remote: &Remote,
        scope: Scope,
        url: &str,
        repo: &Path,
        extra: &[&str],
        report: Option<Report<'_>>,
    ) -> Result<()> {
        let refspec = format!("+refs/heads/*:{TRACKING}*");
        // Keeps every fetched pack whole, so its bytes are seen arriving.
        let keep = ["-c", "fetch.unpackLimit=1"];
        let args: Vec<&str> = (keep.iter().copied().filter(|_| report.is_some()))
            .chain(FETCH)
            .chain(["--progress"])
            .chain(extra.iter().copied())
            .chain([url, refspec.as_str()])
            .collect();
        let mut watch = Watch {
            window: self.limits.fetch_stall_timeout,
            repo: repo.to_owned(),
            report,
        };
        let command = self.command(repo, &args, Some((remote, scope)), None);
        let out = self.exec(command, Some(&mut watch))?;
        if !out.ok {
            let said = settled(&format!("{}{}", out.stdout, out.stderr));
            bail!(
                "git fetch failed ({:?}): {}",
                out.code,
                remote.redact(said.trim())
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetch_stalls_only_after_the_window_without_anything_arriving() {
        let s = Duration::from_secs;
        let mut stall = Stall::new(s(60), s(0), 0);
        // Steady arrivals keep it going far past any single window.
        for t in 1..100 {
            assert_eq!(stall.observe(s(t * 59), t), Ok(true));
        }
        assert_eq!(stall.observe(s(99 * 59 + 59), 99), Ok(false));
        assert_eq!(stall.observe(s(99 * 59 + 60), 99), Err(s(60)));
        // Any change counts, a smaller number too (a pack renamed into place).
        assert_eq!(stall.observe(s(99 * 59 + 61), 3), Ok(true));
    }

    #[test]
    fn progress_lines_are_the_last_written() {
        let text = "remote: Counting\rremote: Counting objects: 100%\nReceiving objects:  10% (1/10)\rReceiving objects:  20% (2/10), 1.00 MiB | 1 MiB/s\r";
        assert_eq!(
            line(text),
            "Receiving objects:  20% (2/10), 1.00 MiB | 1 MiB/s"
        );
        assert_eq!(settled("a\rb\nfatal: x\n"), "b\nfatal: x");
        let seed = Seeding {
            repository: Uuid::from_u128(7),
            stored_bytes: 12_345_678,
            steps: 2,
            progress: "Receiving objects:  20%".into(),
        };
        assert_eq!(
            seed.line(),
            format!(
                "seeding repository {}: 12 MB so far (total unknown), step 2: Receiving objects:  20%",
                Uuid::from_u128(7)
            )
        );
    }
}
