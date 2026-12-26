//! A node's repositories: filled before any task needs them (ticket a4d9e40d), each
//! fill (a seed) fetched in steps that survive a stopped fetch, and every fetch
//! stopped only when nothing arrives (ticket 25d69e01).
//!
//! Each project routable to the node has its repository ready before any task of
//! it runs: the node asks the server which repositories it should hold
//! ([`transport::SEEDS_ROUTE`], with its report of what it holds), and fills each
//! one in the background while its slots are idle. Such a seed is blob-less
//! (`--filter=blob:none`: commits and trees; central aq-git is the repository's
//! promisor remote, so a checkout, merge, log or diff fetches the blobs it needs).
//! A held repository is kept current by an incremental fetch of main every
//! [`SeedConfig::interval_ms`]. An attempt's [`NodeGit::start`] then finds the
//! repository and only fetches what changed since. Against a server that names no
//! repositories, the first attempt that needs one seeds it (in full) instead.
//!
//! Central repositories reach gigabytes. A wall-clock limit kills such a fetch
//! however steadily it runs, and a killed fetch keeps nothing. Instead a fetch is
//! stopped only when nothing arrived for the stall window, and a seed is fetched in
//! steps of history (`--depth`, then `--deepen`): each finished step stays in the
//! node's repository, so a seed cut short (it stalled, a slot of the node got busy,
//! the worker stopped) continues from there on whichever slot or round of the node
//! next needs the project, instead of starting over.
//!
//! Each repository's state (`seeding` or `ready`) and size go back to the server on
//! every round, so routing can treat `seeding` as not yet admissible on this node
//! and the swarm page can show it. A repository the server no longer names, that no
//! worktree uses, is removed once it went unused for the server's retention.
use super::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};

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
pub(crate) type Progress<'a> = &'a mut dyn FnMut(u64, &str);

/// The no-progress watch of one fetch into `repo`.
pub(crate) struct Watch<'a> {
    pub(crate) window: Duration,
    pub(crate) repo: PathBuf,
    pub(crate) report: Option<Progress<'a>>,
    /// Stops the fetch at once (a background seed when a slot of the node got busy).
    pub(crate) interrupt: &'a dyn Fn() -> bool,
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

/// The node's seeding settings (in [`crate::Config`]); every field has a default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedConfig {
    /// Between rounds, and between the incremental fetches of a held repository.
    pub interval_ms: u64,
    /// While a seed waits for idle slots, how soon the next round looks again.
    pub busy_retry_ms: u64,
    /// The report request to the server.
    pub request_timeout_ms: u64,
}

impl Default for SeedConfig {
    fn default() -> Self {
        Self {
            interval_ms: 300_000,
            busy_retry_ms: 10_000,
            request_timeout_ms: 30_000,
        }
    }
}

/// Whether a node repository can take a task without a first fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Created, its first fill not finished: not yet admissible on this node.
    Seeding,
    Ready,
}

/// `<repositories>/<repository-id>.seed.json`, written under the repository's lock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub state: State,
    /// Uses the blob:none promisor configuration (some blobs may be hydrated).
    pub partial: bool,
    pub bytes: u64,
    /// Unix seconds: the last time the server named it or an attempt fetched it.
    pub used_at: u64,
    /// Unix seconds of the last completed fetch.
    pub refreshed_at: u64,
}

/// One repository of the node's report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    pub repository_id: Uuid,
    pub state: State,
    pub partial: bool,
    /// What the repository takes on the node's disk.
    pub bytes: u64,
}

/// The body of `POST /v1/git/seeds`: every repository the node holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub schema_version: u32,
    pub repositories: Vec<Repository>,
}

/// One repository the server wants the node to hold ready.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub repository_id: Uuid,
}

/// The reply: the repositories of the projects routable to the node (its binding
/// allows it, or any-node routing), and the server's retention Setting for those
/// that left the list. No retention: nothing is removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seeds {
    pub schema_version: u32,
    pub repositories: Vec<Target>,
    #[serde(default)]
    pub retention_secs: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seeded {
    Ready,
    /// Stopped because a slot got busy; the next seed goes on from what it has.
    Interrupted,
}

/// What one [`Node::seed_round`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Round {
    pub seeded: Vec<Uuid>,
    /// Wanted, but slots were busy (or got busy): looked at again soon.
    pub pending: Vec<Uuid>,
    pub removed: Vec<Uuid>,
    pub failed: Vec<(Uuid, String)>,
}

/// Whether every slot of the node is idle; a seed starts and runs only then.
pub type Idle = Arc<dyn Fn() -> bool + Send + Sync>;

/// Attempts this process runs now ([`attempt`]).
static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
/// Per repository lock file: callers of this process waiting for it. A seed
/// holding the lock yields to them.
fn waiting() -> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>> {
    static WAITING: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
    > = std::sync::OnceLock::new();
    WAITING.get_or_init(Default::default)
}

/// Counted in [`waiting`] while alive.
pub(crate) struct Waiter(std::path::PathBuf);
impl Waiter {
    pub(crate) fn new(lock: &Path) -> Self {
        let mut waiting = waiting().lock().unwrap_or_else(|e| e.into_inner());
        *waiting.entry(lock.to_owned()).or_default() += 1;
        Self(lock.to_owned())
    }
}
impl Drop for Waiter {
    fn drop(&mut self) {
        let mut waiting = waiting().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = waiting.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                waiting.remove(&self.0);
            }
        }
    }
}

/// Someone of this process waits for the lock file `lock`.
fn awaited(lock: &Path) -> bool {
    waiting()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(lock)
}

/// Held while an attempt runs, from its offer to its end.
#[must_use]
pub struct Attempt(());
impl Drop for Attempt {
    fn drop(&mut self) {
        ATTEMPTS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Marks an attempt of this process as running until the guard drops.
pub fn attempt() -> Attempt {
    ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    Attempt(())
}

/// Attempts of this process running now; a node whose slots all run in one
/// process is idle when this is zero.
pub fn attempts() -> usize {
    ATTEMPTS.load(Ordering::SeqCst)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The bytes of the files under `path` (links are not followed).
pub fn size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path).map_or(0, |entries| {
        entries.flatten().map(|e| size(&e.path())).sum::<u64>()
    })
}

/// Fetches into a node repository: central aq-git's branches under [`TRACKING`].
const FETCH: [&str; 5] = [
    "fetch",
    "--quiet",
    "--prune",
    "--no-tags",
    "--no-write-fetch-head",
];

/// Why a fetch failed, without the remote's secrets.
pub(crate) fn fetched_ok(out: &Output, via: Via) -> Result<()> {
    if !out.ok {
        let said = settled(&format!("{}{}", out.stdout, out.stderr));
        bail!(
            "git fetch failed ({:?}): {}",
            out.code,
            via.remote.redact(said.trim())
        );
    }
    Ok(())
}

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

    // A retained ref is outside refs/heads/*. Fetch just this immutable tip,
    // without introducing another tracking branch or an alternate remote.
    pub(crate) fn fetch_retained(
        &self,
        repo: &Path,
        remote: &crate::Remote,
        attempt: uuid::Uuid,
        endpoint: &str,
        pin: &crate::BranchPin,
    ) -> Result<()> {
        let remote = remote.retained(pin.retention_handle);
        let via = Via::new(&remote, crate::transport::Scope::Attempt(attempt));
        let reference = format!("refs/aq-git/retained/{}", pin.retention_handle);
        let out = self.fetch_with(
            repo,
            via,
            endpoint,
            &reference,
            &["--write-fetch-head"],
            None,
            &|| false,
        )?;
        fetched_ok(&out, via)?;
        anyhow::ensure!(
            self.ok(
                repo,
                &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
                None
            )?
            .trim()
                == pin.head,
            "retained branch differs from the approved commit"
        );
        Ok(())
    }

    /// An incremental fetch of every branch into a seeded repository (blob-less
    /// when the repository is: commits and trees only, never a full fetch).
    pub(crate) fn fetch(&self, repo: &Path, via: Via, endpoint: &str) -> Result<()> {
        let all = format!("+refs/heads/*:{TRACKING}*");
        let out = self.fetch_with(repo, via, endpoint, &all, &[], None, &|| false)?;
        fetched_ok(&out, via)
    }

    /// The seed of the repository `id` at `repo`: continues from whatever earlier
    /// steps, on any slot of this node or a background round, left there. Stops
    /// at once when `interrupt` holds. The caller holds the repository's lock.
    pub(crate) fn seed_steps(
        &self,
        repo: &Path,
        via: Via,
        endpoint: &str,
        id: Uuid,
        interrupt: &dyn Fn() -> bool,
    ) -> Result<Seeded> {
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
        let all = format!("+refs/heads/*:{TRACKING}*");
        let mut unmoved = false;
        loop {
            let shallow = std::fs::read(repo.join("shallow")).ok();
            let fetched = self.fetched(repo)?;
            if fetched && shallow.is_none() {
                let _ = std::fs::remove_file(&path);
                return Ok(Seeded::Ready);
            }
            if interrupt() {
                return Ok(Seeded::Interrupted);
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
            let extra = [depth.as_str()];
            let out = self.fetch_with(
                repo,
                via,
                endpoint,
                &all,
                &extra,
                Some(&mut report),
                interrupt,
            );
            let done = out.and_then(|out| match out.interrupted {
                true => Ok(false),
                false => fetched_ok(&out, via).map(|()| true),
            });
            match done {
                Ok(true) => {}
                Ok(false) => {
                    seed.progress = "paused: a slot of the node needs it".into();
                    publish(&self.repositories, &seed);
                    return Ok(Seeded::Interrupted);
                }
                Err(e) => {
                    seed.progress = format!("stopped: {}", line(&format!("{e:#}")));
                    publish(&self.repositories, &seed);
                    return Err(e);
                }
            }
            if !fetched && !self.fetched(repo)? {
                let _ = std::fs::remove_file(&path);
                let reason = "repository has no advertised branches";
                seed.progress = format!("stopped: {reason}");
                publish(&self.repositories, &seed);
                anyhow::bail!("{reason}");
            }
            unmoved = shallow.is_some() && std::fs::read(repo.join("shallow")).ok() == shallow;
            seed.stored_bytes = stored(repo);
        }
    }

    /// Fetches `refspec` from `endpoint` into `repo` under the no-progress watch,
    /// blob-less when `via` names a promisor remote, stopped at once when
    /// `interrupt` holds.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fetch_with<'a>(
        &self,
        repo: &Path,
        via: Via,
        endpoint: &str,
        refspec: &str,
        extra: &[&str],
        report: Option<Progress<'a>>,
        interrupt: &'a dyn Fn() -> bool,
    ) -> Result<Output> {
        let url = via.remote.url(endpoint);
        let mut args = vec![];
        if report.is_some() {
            // Keeps every fetched pack whole, so its bytes are seen arriving.
            args.extend(["-c", "fetch.unpackLimit=1"]);
        }
        args.extend(FETCH);
        args.push("--progress");
        args.extend(extra);
        match via.promisor {
            Some(_) => args.extend(["--filter=blob:none", PROMISOR]),
            None => args.push(&url),
        }
        args.push(refspec);
        let mut watch = Watch {
            window: self.limits.fetch_stall_timeout,
            repo: repo.to_owned(),
            report,
            interrupt,
        };
        let command = self.command(repo, &args, Some(via), None);
        self.exec(command, Some(&mut watch))
    }

    fn seed_record_path(&self, id: Uuid) -> PathBuf {
        self.repositories.join(format!("{id}.seed.json"))
    }

    /// The repository's seed record, if it has one.
    pub fn seed_record(&self, id: Uuid) -> Option<Record> {
        let bytes = std::fs::read(self.seed_record_path(id)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn write_seed_record(&self, id: Uuid, record: &Record) -> Result<()> {
        let path = self.seed_record_path(id);
        let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
        std::fs::write(&temporary, serde_json::to_vec(record)?)?;
        std::fs::rename(temporary, path)?;
        Ok(())
    }

    /// The repository can take a task without a first fetch.
    pub fn admissible(&self, id: Uuid) -> bool {
        self.repository(id).join("HEAD").exists()
            && self.seed_record(id).is_none_or(|r| r.state == State::Ready)
    }

    /// Fills (or, once ready, refreshes) the repository of `id` from central aq-git
    /// under [`Scope::Seed`], in the steps of [`NodeGit::seed_steps`], stopping as
    /// soon as `interrupt` holds or anything else of this process waits for the
    /// repository. A new repository is blob-less; one an attempt cloned in full stays
    /// as it is. Adoption never deletes blobs, refs or worktrees to save space;
    /// its report remains `partial=false`. A partial report describes the
    /// blob:none promisor configuration, not a promise that no checkout has
    /// hydrated any blobs.
    pub fn seed(&self, remote: &Remote, id: Uuid, interrupt: &dyn Fn() -> bool) -> Result<Seeded> {
        if interrupt() {
            return Ok(Seeded::Interrupted);
        }
        let _lock = self.lock(id)?;
        let lock = self.lock_path(id);
        let interrupt = &|| interrupt() || awaited(&lock);
        let repo = self.repository(id);
        let mut record = self.seed_record(id);
        if !repo.join("HEAD").exists() {
            // Made aside and moved in whole, so a cut never leaves a full repository.
            let fresh = self.repositories.join(format!("{id}.git.seed"));
            let _ = std::fs::remove_dir_all(&fresh);
            let _ = std::fs::remove_dir_all(&repo);
            std::fs::create_dir_all(&fresh)?;
            self.ok(&fresh, &["init", "--bare", "--quiet"], None)?;
            self.ok(
                &fresh,
                &["config", "core.repositoryformatversion", "1"],
                None,
            )?;
            self.ok(
                &fresh,
                &["config", "extensions.partialClone", PROMISOR],
                None,
            )?;
            std::fs::rename(&fresh, &repo)?;
            record = None;
        }
        let partial = self.partial(&repo)?;
        if partial {
            // Persist the partial-clone contract, but never the scoped URL or
            // credentials. This also upgrades legacy extension-only seeds.
            self.ok(&repo, &["config", "remote.central.promisor", "true"], None)?;
            self.ok(
                &repo,
                &["config", "remote.central.partialclonefilter", "blob:none"],
                None,
            )?;
        }
        let mut record = record.unwrap_or(Record {
            state: State::Seeding,
            partial,
            bytes: 0,
            used_at: now(),
            refreshed_at: 0,
        });
        record.partial = partial;
        self.write_seed_record(id, &record)?;
        let endpoint = endpoint(id);
        let via = self.via(&repo, remote, Scope::Seed(id), &endpoint)?;
        if record.state == State::Ready && self.seeded(&repo)? {
            let main = format!("+refs/heads/main:{TRACKING}main");
            let out = self.fetch_with(&repo, via, &endpoint, &main, &[], None, interrupt)?;
            if out.interrupted {
                return Ok(Seeded::Interrupted);
            }
            fetched_ok(&out, via)?;
        } else if self.seed_steps(&repo, via, &endpoint, id, interrupt)? == Seeded::Interrupted {
            record.state = State::Seeding;
            self.write_seed_record(id, &record)?;
            return Ok(Seeded::Interrupted);
        }
        record.state = State::Ready;
        record.refreshed_at = now();
        record.bytes = size(&repo);
        self.write_seed_record(id, &record)?;
        Ok(Seeded::Ready)
    }

    /// Whether `id` needs a seed or its periodic refresh; it is marked as wanted.
    /// Not while anyone holds the repository (an attempt, or another node's seed).
    fn due(&self, id: Uuid, interval: Duration) -> Result<bool> {
        let Some(_lock) = self.try_lock(id)? else {
            return Ok(false);
        };
        let Some(mut record) = self.seed_record(id) else {
            return Ok(true);
        };
        record.used_at = now();
        self.write_seed_record(id, &record)?;
        Ok(record.state != State::Ready
            || !self.repository(id).join("HEAD").exists()
            || record.refreshed_at.saturating_add(interval.as_secs()) <= now())
    }

    /// Every repository the node holds, with its state and size.
    pub fn report(&self) -> Result<Report> {
        let mut repositories = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.repositories) {
            for entry in entries.flatten() {
                let Some(id) = crate::repository_of(&entry.path()) else {
                    continue;
                };
                let repo = entry.path();
                if !repo.join("HEAD").exists() {
                    continue;
                }
                let state = self.seed_record(id).map_or(State::Ready, |r| r.state);
                repositories.push(Repository {
                    repository_id: id,
                    state,
                    partial: self.partial(&repo)?,
                    bytes: size(&repo),
                });
            }
        }
        repositories.sort_by_key(|r| r.repository_id);
        Ok(Report {
            schema_version: 1,
            repositories,
        })
    }

    /// Removes each repository not in `wanted` that no worktree uses and that went
    /// unused for `retention`. One without a record starts its retention now.
    pub fn retire_unused(&self, wanted: &[Uuid], retention: Duration) -> Result<Vec<Uuid>> {
        let mut removed = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.repositories) else {
            return Ok(removed);
        };
        for entry in entries.flatten() {
            let Some(id) = crate::repository_of(&entry.path()) else {
                continue;
            };
            if wanted.contains(&id) {
                continue;
            }
            // One in use now is looked at in a later round.
            let Some(_lock) = self.try_lock(id)? else {
                continue;
            };
            let repo = self.repository(id);
            let Some(record) = self.seed_record(id) else {
                if repo.join("HEAD").exists() {
                    self.write_seed_record(
                        id,
                        &Record {
                            state: State::Ready,
                            partial: self.partial(&repo)?,
                            bytes: size(&repo),
                            used_at: now(),
                            refreshed_at: 0,
                        },
                    )?;
                }
                continue;
            };
            if record.used_at.saturating_add(retention.as_secs()) > now() {
                continue;
            }
            if repo.join("HEAD").exists() {
                self.ok(&repo, &["worktree", "prune"], None)?;
                let list = self.ok(&repo, &["worktree", "list", "--porcelain"], None)?;
                if list.matches("worktree ").count() > 1 {
                    continue;
                }
            }
            std::fs::remove_dir_all(&repo)?;
            std::fs::remove_file(self.seed_record_path(id))?;
            removed.push(id);
        }
        Ok(removed)
    }
}

/// After an attempt's fetch (under the repository's lock): the repository is
/// in use, current, and holds every branch, so a seed it finished is ready.
pub(crate) fn touch(git: &NodeGit, id: Uuid) -> Result<()> {
    let repo = git.repository(id);
    let record = Record {
        state: State::Ready,
        partial: git.partial(&repo)?,
        bytes: size(&repo),
        used_at: now(),
        refreshed_at: now(),
    };
    git.write_seed_record(id, &record)
}

impl Node {
    /// The repository can take a task without a first fetch ([`NodeGit::admissible`]).
    pub fn admissible(&self, id: Uuid) -> bool {
        self.git.admissible(id)
    }

    /// The seed settings this node was configured with.
    pub fn seed_config(&self) -> &SeedConfig {
        &self.seed
    }

    /// One round: reports the node's repositories, seeds or refreshes each one the
    /// server names while `idle` holds, removes those past retention, and reports
    /// again when anything changed. `None`: the server does not seed (404).
    pub async fn seed_round(&self, idle: Idle) -> Result<Option<Round>> {
        let timeout = Duration::from_millis(self.seed.request_timeout_ms);
        let interval = Duration::from_millis(self.seed.interval_ms);
        let git = self.git.clone();
        let report = blocking(move || git.report()).await?;
        let Some(seeds) = self.remote.seeds(&report, timeout).await? else {
            return Ok(None);
        };
        let mut wanted: Vec<Uuid> = seeds.repositories.iter().map(|t| t.repository_id).collect();
        wanted.dedup();
        let mut round = Round::default();
        for id in wanted.iter().copied() {
            let git = self.git.clone();
            if !blocking(move || git.due(id, interval)).await? {
                continue;
            }
            if !idle() {
                round.pending.push(id);
                continue;
            }
            let (git, remote, busy) = (self.git.clone(), self.remote.clone(), idle.clone());
            match blocking(move || git.seed(&remote, id, &|| !busy())).await {
                Ok(Seeded::Ready) => round.seeded.push(id),
                Ok(Seeded::Interrupted) => round.pending.push(id),
                Err(e) => round.failed.push((id, format!("{e:#}"))),
            }
        }
        if let Some(secs) = seeds.retention_secs {
            let (git, kept) = (self.git.clone(), wanted.clone());
            let retention = Duration::from_secs(secs);
            round.removed = blocking(move || git.retire_unused(&kept, retention)).await?;
        }
        if !(round.seeded.is_empty() && round.removed.is_empty()) {
            let git = self.git.clone();
            let report = blocking(move || git.report()).await?;
            self.remote.seeds(&report, timeout).await?;
        }
        Ok(Some(round))
    }

    /// When the next round should run after `round`.
    pub fn next_round(&self, round: Option<&Round>) -> Duration {
        match round {
            Some(r) if !r.pending.is_empty() => Duration::from_millis(self.seed.busy_retry_ms),
            _ => Duration::from_millis(self.seed.interval_ms),
        }
    }
}

#[cfg(test)]
mod tests;
