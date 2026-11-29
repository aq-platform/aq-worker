//! Each project routable to the node has its repository ready before any task of
//! it runs (ticket a4d9e40d): the node asks the server which repositories it
//! should hold ([`transport::SEEDS_ROUTE`], with its report of what it holds), and
//! fills each one in the background while its slots are idle. A seed is blob-less
//! (`--filter=blob:none`: commits and trees; central aq-git is the repository's
//! promisor remote, so a checkout, merge, log or diff fetches the blobs it needs).
//! It fetches main first, then every branch; a fetch cut short (a slot got busy,
//! the worker stopped) keeps the stages already done and the next round goes on
//! from there. A held repository is kept current by an incremental fetch of main
//! every [`SeedConfig::interval_ms`]. An attempt's [`NodeGit::start`] then finds
//! the repository and only fetches what changed since.
//!
//! Each repository's state (`seeding` or `ready`) and size go back to the server on
//! every round, so routing can treat `seeding` as not yet admissible on this node
//! and the swarm page can show it. A repository the server no longer names, that no
//! worktree uses, is removed once it went unused for the server's retention.
use crate::{
    Node, NodeGit, PROMISOR, TRACKING, Via, blocking, endpoint, failure, transport::Scope,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

/// The node's seeding settings (in [`crate::Config`]); every field has a default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedConfig {
    /// One seed fetch runs outside any attempt and is stopped after this (instead of
    /// the per-command timeout of an attempt's git).
    pub fetch_timeout_ms: u64,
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
            fetch_timeout_ms: 3_600_000,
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
    /// Blob-less (seeded) rather than a full repository an attempt cloned.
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

impl NodeGit {
    fn seed_record_path(&self, id: Uuid) -> std::path::PathBuf {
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
    /// under [`Scope::Seed`], stopping as soon as `interrupt` holds or anything else
    /// of this process waits for the repository. A new repository is blob-less; one
    /// an attempt cloned in full stays as it is.
    pub fn seed(
        &self,
        remote: &crate::Remote,
        id: Uuid,
        interrupt: &dyn Fn() -> bool,
    ) -> Result<Seeded> {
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
        let mut via = Via::new(remote, Scope::Seed(id));
        if partial {
            via.promisor = Some(&endpoint);
        }
        let main = format!("+refs/heads/main:{TRACKING}main");
        let all = format!("+refs/heads/*:{TRACKING}*");
        let stages: Vec<(&str, bool)> = match record.state {
            State::Ready => vec![(&main, false)],
            State::Seeding => vec![(&main, false), (&all, true)],
        };
        for (refspec, prune) in stages {
            if interrupt() {
                return Ok(Seeded::Interrupted);
            }
            let timeout = self.limits.seed_fetch_timeout;
            let out = self.fetch_with(&repo, via, &endpoint, refspec, prune, timeout, interrupt)?;
            if out.interrupted {
                return Ok(Seeded::Interrupted);
            }
            ensure!(out.ok, failure("fetch", &out, Some(via)));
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
