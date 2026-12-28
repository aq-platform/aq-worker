//! One local repository per project per node, a git worktree per attempt (spec
//! 0016 §5.3, Epic 0 W2). The first attempt that needs a project clones it from
//! central aq-git; later attempts only fetch. Each attempt works in its own
//! worktree; when it ends the node commits the tree, pushes
//! the task ref under the offer's lease, and removes the worktree.
//!
//! The sandbox never sees any of this: it gets the worktree's tree without
//! `.git` (`aq_sandbox_archive::workspace::collect_tree`). Only the node, outside
//! the sandbox, fetches and pushes, with the node credential and the attempt
//! named on every request; the server applies that attempt's grant.
//!
//! Slots of one node share the repository. Fetch, worktree add/remove and gc
//! take the repository's lock; work inside one worktree needs none. The first
//! fetch is the node's seed of the repository ([`seed`]): fetched in steps
//! that survive a stopped fetch, and stopped only when nothing arrives.
//! [`NodeGit`] blocks (it runs git); [`Node`] is its async face.
pub mod client;
pub mod features;
mod fetch_ref;
pub mod gitlinks;
pub mod lfs;
pub mod managed;
mod owed_push;
pub use fetch_ref::{FetchRefused, fetched_alias};
pub use owed_push::{KeptOwed, OWED_KEPT, OWED_PUSHED, kept_ref};
#[cfg(feature = "environment-try")]
mod record_merge;
#[cfg(feature = "environment-try")]
pub use record_merge::{MergeRefused, RecordFailure};
pub mod pin_update;
mod retention;
pub mod seed;
pub mod service;
pub mod transport;
pub mod workspaces;

use aq_worker_protocol::git_author::GitAuthor;

use anyhow::{Context as _, Result, bail, ensure};
use fs2::FileExt as _;
pub use seed::{Clock, Monotonic, Seeding, seeding};
use serde::{Deserialize, Serialize};
use std::{
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
pub use transport::Remote;
use transport::Scope;
use uuid::Uuid;

/// Where the fetched heads live in the local repository.
const TRACKING: &str = "refs/remotes/central/";

/// An attempt's git grant, `GET /v1/git/grants/<attempt>` (spec 0016 §5.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// `/v1/git/<repository_id>` on the worker API origin.
    pub endpoint: String,
    pub repository_id: Uuid,
    /// The commit a task without a branch starts from (the retained main head).
    pub base: String,
    /// `refs/heads/aq/<task-id>`, the only ref the attempt pushes.
    pub task_ref: String,
    /// The task ref's head in central aq-git at offer time. Present: the
    /// attempt starts from the task branch; absent: from `base`.
    pub lease: Option<String>,
    /// From the task's latest `returned` delivery decision.
    pub update_from_main: bool,
    /// A Home writer may ask the trusted checkpoint owner to integrate pinned branches.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_merge: bool,
    /// Automatic history may yield to the task files. Explicit grants never do.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional_history: bool,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub branches: std::collections::BTreeMap<String, BranchPin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchPin {
    pub retention_handle: Uuid,
    pub head: String,
}

impl Grant {
    /// Every value later reaches git's argv or a path: refuse anything that is
    /// not a full object id or a plain task branch.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (self.endpoint == endpoint(self.repository_id)
                || workspaces::scoped_endpoint(&self.endpoint, self.repository_id))
                && oid(&self.base)
                && self.lease.as_deref().is_none_or(oid)
                && valid_task_ref(&self.task_ref),
            "git grant shape"
        );
        for (alias, pin) in &self.branches {
            ensure!(
                self.endpoint == endpoint(self.repository_id)
                    && !self.optional_history
                    && alias.starts_with("requested/")
                    && !alias.contains("..")
                    && alias.split('/').all(|part| !part.is_empty()
                        && !part.starts_with('.')
                        && !part.ends_with('.')
                        && !part.ends_with(".lock")
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
                    && !alias
                        .match_indices('/')
                        .any(|(i, _)| self.branches.contains_key(&alias[..i]))
                    && oid(&pin.head)
                    && !pin.retention_handle.is_nil(),
                "invalid Git history pin"
            );
        }
        Ok(())
    }
    fn branch(&self) -> &str {
        self.task_ref.trim_start_matches("refs/heads/")
    }
}

fn valid_task_ref(reference: &str) -> bool {
    let Some(task) = reference.strip_prefix("refs/heads/aq/") else {
        return false;
    };
    !task.is_empty()
        && task
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !task.starts_with('.')
        && !task.contains("..")
        && !task.ends_with(".lock")
}

/// `/v1/git/<repository_id>` on the worker API origin.
fn endpoint(repository: Uuid) -> String {
    format!("/v1/git/{repository}")
}

/// A full object id, safe for git's argv.
fn oid(v: &str) -> bool {
    v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The node's git configuration (the worker service sets it per slot).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Node-wide, shared by every slot: `<root>/<repository-id>.git`.
    pub repositories: PathBuf,
    pub git: PathBuf,
    /// Committer for node-created commits, and the author for old offers.
    pub author_name: String,
    pub author_email: String,
    /// Each git command but a fetch, and the grant request, are stopped after this.
    pub command_timeout_ms: u64,
    /// A fetch is stopped only once nothing arrived for this long. Absent:
    /// `command_timeout_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_stall_timeout_ms: Option<u64>,
    /// Commits of history per step of a node's first fetch of a repository,
    /// the most a stopped step loses. Absent: [`DEFAULT_SEED_STEP`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_step_commits: Option<u32>,
    /// Push attempts in total, all under the same lease.
    pub push_attempts: u32,
    pub retry_delay_ms: u64,
    /// Proactive seeding of the repositories of projects routable to the node ([`seed`]).
    #[serde(default)]
    pub seed: seed::SeedConfig,
}

/// [`Config::seed_step_commits`] when the configuration has none.
pub const DEFAULT_SEED_STEP: u32 = 500;

/// Limits come from the node's configuration, never constants here.
#[derive(Clone, Debug)]
pub struct Limits {
    pub command_timeout: Duration,
    /// See [`Config::fetch_stall_timeout_ms`].
    pub fetch_stall_timeout: Duration,
    /// See [`Config::seed_step_commits`].
    pub seed_step: u32,
    pub push_attempts: u32,
    pub retry_delay: Duration,
}

/// The node's git state: one repository per project under `repositories`.
/// Worktrees live wherever the caller puts them.
#[derive(Clone)]
pub struct NodeGit {
    git: PathBuf,
    repositories: PathBuf,
    identity: (String, String),
    limits: Limits,
    clock: std::sync::Arc<dyn Clock>,
}

/// The remote a git command reaches, and whom for. `promisor` is the endpoint of a
/// blob-less ([`seed`]) repository: the command defines central aq-git there as the
/// promisor remote, so blobs it needs are fetched on demand under the same scope.
#[derive(Clone, Copy)]
pub(crate) struct Via<'a> {
    remote: &'a Remote,
    scope: Scope,
    promisor: Option<&'a str>,
}

impl<'a> Via<'a> {
    fn new(remote: &'a Remote, scope: Scope) -> Self {
        Self {
            remote,
            scope,
            promisor: None,
        }
    }
}

/// The name of the promisor remote in a blob-less repository; its URL, filter and
/// headers are given on each command, never stored.
const PROMISOR: &str = "central";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Synced {
    /// The node had no complete repository for the project and seeded it.
    Cloned,
    Fetched,
}

/// One attempt's worktree. Its record is kept beside it (`<path>.grant.json`,
/// outside the tree the sandbox gets), so a later boot can finish or end it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worktree {
    pub attempt: Uuid,
    pub repository: PathBuf,
    pub path: PathBuf,
    pub grant: Grant,
    /// The commit the attempt started from.
    pub start: String,
    /// HEAD recorded by the trusted node immediately after an update from main.
    /// Never infer it from the shared cache or a later sandbox checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared: Option<String>,
    pub synced: Synced,
    /// Paths a merge of main left with conflict markers (spec 0016 §3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    /// Central aq-git's `refs/heads/main` as the start fetched it, checked out
    /// detached at [`main_view`] for the sandbox's copy at `/aq/main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    /// Task branches the agent fetched during the attempt, by their
    /// `requested/aq/<task>` alias (`main` moves [`Worktree::main`] instead).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub fetched: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Copy)]
struct PushTarget<'a> {
    path: &'a Path,
    repository: &'a Path,
    grant: &'a Grant,
    attempt: Uuid,
}

impl<'a> From<&'a Worktree> for PushTarget<'a> {
    fn from(tree: &'a Worktree) -> Self {
        Self {
            path: &tree.path,
            repository: &tree.repository,
            grant: &tree.grant,
            attempt: tree.attempt,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchHeadState {
    pub head: aq_worker_protocol::ObjectId,
    pub committed: bool,
    pub pushed: Option<Pushed>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Pushed {
    /// The task ref is at `commit` in central aq-git.
    Pushed { task_ref: String, commit: String },
    /// The ref is no longer at the lease: `push_conflict`. A sibling
    /// workspace's push reports it; the attempt's own task ref never does
    /// (a moved one is a [`NodeGit::push_task_ref`] error, retried), so it is
    /// read only from results journaled before that.
    Conflict,
}

/// Beside a worktree (`<path>.push-failed`): why the last background push of
/// its recorded commits failed, until a push lands. `service status` shows it.
pub const PUSH_FAILED: &str = "push-failed";

/// Beside a worktree (`<path>.push-lfs`): aq-git refused a mid-run push for
/// want of an LFS receipt, which only the result push has. No further mid-run
/// push is made for the attempt.
const PUSH_LFS: &str = "push-lfs";

/// aq-git's `lfs_scope_denied` refusal of a push without a candidate receipt.
const LFS_PUSH_REFUSED: &str = "An LFS push requires a verified candidate receipt";

/// A receive-pack request was explicitly denied by the HTTP endpoint.
#[derive(Debug)]
pub struct PublicationRefused {
    pub attempt: Uuid,
    pub target: String,
}

impl std::fmt::Display for PublicationRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "publication of {} refused (HTTP 403)", self.target)
    }
}

impl std::error::Error for PublicationRefused {}

struct Output {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// Stopped because the caller's interrupt held (a seed when a slot got busy).
    interrupted: bool,
}

/// What a failed git command said, without the remote's secrets.
fn failure(command: &str, out: &Output, via: Option<Via>) -> String {
    let said = format!("{}{}", out.stdout, out.stderr);
    let said = via.map_or(said.clone(), |v| v.remote.redact(&said));
    format!("git {command} failed ({:?}): {}", out.code, said.trim())
}

/// The server refused the request with 403: the attempt's grant is gone.
fn forbidden(out: &Output) -> bool {
    !out.ok
        && out.stderr.lines().any(|line| {
            (line.starts_with("fatal: unable to access '")
                && line.ends_with("': The requested URL returned error: 403"))
                || line.starts_with("error: RPC failed; HTTP 403 curl ")
        })
}

/// The repository id of `<root>/<repository-id>.git`.
fn repository_of(repo: &Path) -> Option<Uuid> {
    let name = repo.file_name()?.to_str()?.strip_suffix(".git")?;
    Uuid::try_parse(name).ok()
}

fn record(path: &Path) -> PathBuf {
    path.with_extension("grant.json")
}

impl Worktree {
    /// Resolve a channel alias against the attempt record. Never resolve a name in the shared cache.
    pub fn merge_target(&self, alias: &str) -> Option<&str> {
        if !self.grant.allow_merge || self.grant.endpoint != endpoint(self.grant.repository_id) {
            return None;
        }
        match alias {
            "main" => self.main.as_deref().filter(|id| oid(id)),
            _ => (self.fetched.get(alias).map(String::as_str))
                .or_else(|| self.grant.branches.get(alias).map(|pin| pin.head.as_str()))
                .filter(|id| oid(id)),
        }
    }
}

/// The attempt's checkout of current main, beside its worktree (outside its tree).
pub fn main_view(path: &Path) -> PathBuf {
    path.with_extension("main")
}

/// Where the sandbox finds its copy of [`main_view`].
pub const SANDBOX_MAIN: &str = "/aq/main";

/// Tell the agent where current main is, when the start checked it out.
pub fn main_note(path: &Path) -> Option<String> {
    let main = NodeGit::open(path).ok()?.main?;
    if !main_view(path).is_dir() {
        return None;
    }
    Some(format!(
        "\nCurrent main of this project as AQ fetched it when this attempt started, commit {main}, is copied read-only to {SANDBOX_MAIN} for checks that compare with main (CI's origin/main). It has no .git and changes there are discarded: only /aq/work is kept. A later fetch of main does not change {SANDBOX_MAIN}; compare with main in /aq/git-source instead. If {SANDBOX_MAIN} is missing, main did not fit the sandbox copy bound.\n"
    ))
}

/// How an agent with a channel records a commit ([`NodeGit::record`]); its
/// route is aq-agent-channel's `COMMIT_PATH`.
pub const COMMIT_NOTE: &str = "To keep an intermediate state of /aq/work in the delivered Git history (for example a failing test before its fix), record it as a commit: curl -sS --unix-socket /aq/channel/aq.sock -H 'Content-Type: application/json' -d '{\"message\":\"Add failing test for ...\"}' http://aq/v1/agent/workspace/commits\nThe answer names the commit. AQ pushes each recorded commit to the task branch, and when your turn ends it commits the final /aq/work on top. Recording an unchanged tree again answers the same commit. A .git directory in /aq/work is not kept, so commits made with git there are lost.\nBefore you hand back, run the project's checks in this sandbox and read any failing output. To run the project's hosted CI on your pushed branch, start the checks playbook: aq playbook run start --param playbook_id=checks --param 'input={\"task\":\"<your task id>\"}' and then aq playbook run wait --param run_id=<run_id> --param timeout_ms=600000, repeated while its status is running; checks_failed names the failing checks and a log excerpt. Report criteria only delivery can meet (merged, CI on the exact revision, deployed) as pending.\n";

/// How an agent that may record merges fetches current main or a task branch
/// of its project (aq-agent-channel's `FETCH_PATH`, [`NodeGit::fetch_ref`]) and
/// records the merge.
pub const MERGE_NOTE: &str = "Merge current main before you hand back, and again whenever it moves:\n1. Record your edits first.\n2. Fetch main: curl -sS --unix-socket /aq/channel/aq.sock -H 'Content-Type: application/json' -d '{\"ref\":\"main\"}' http://aq/v1/agent/workspace/fetch\nThe answer names the commit, and /aq/git-source then has it as main.\n3. Merge it in a temporary checkout of /aq/git-source, resolve conflicts, and copy the complete resolved tree to /aq/work without .git.\n4. Record it at the commits endpoint with {\"message\":\"Merge main\",\"merge\":\"main\"} before further edits. AQ checks the merged tree and records both parents.\nAnother task's branch of this project is fetched with {\"ref\":\"aq/<task-id>\"} and merged as requested/aq/<task-id>.\n";

/// [`COMMIT_NOTE`] when the node records commits for the attempt's worktree at `path`.
pub fn commit_note(path: &Path) -> Option<String> {
    if !cfg!(feature = "environment-try") {
        return None;
    }
    let mut note = COMMIT_NOTE.to_owned();
    if let Ok(tree) = NodeGit::open(path) {
        if tree.merge_target("main").is_some() {
            note.push_str(MERGE_NOTE);
        }
        if tree.grant.allow_merge && !tree.grant.branches.is_empty() {
            note.push_str("For a requested branch, use its exact requested/... name from /aq/git-source as the merge field. Only granted names are available.\n");
        }
        Some(note)
    } else {
        managed::available(path).map(|_| note)
    }
}

/// `refs/heads/aq-try/<attempt>`: where an attempt's `aq environment try`
/// checkpoints go (aq-server spec 0017 §6.2). Never the task ref.
#[cfg(feature = "environment-try")]
pub fn try_ref(attempt: Uuid) -> String {
    format!("refs/heads/aq-try/{attempt}")
}

/// The checkpoint's own worktree, beside the attempt's (outside its tree).
#[cfg(feature = "environment-try")]
fn checkpoint_tree(path: &Path) -> PathBuf {
    path.with_extension("try")
}

/// Describe the retained task checkout from its frozen node Git grant.
pub fn checkout_note(path: &Path) -> Option<String> {
    use std::fmt::Write as _;

    let tree = NodeGit::open(path).ok()?;
    let retained = tree.grant.lease.as_deref()?;
    let mut note = format!(
        "\n\nHome checkout /aq/work starts from retained task commit {retained}. It can contain unpublished changes from earlier attempts. AQ handles Git publication after handoff.\n",
    );
    if !tree.grant.update_from_main {
        note.push_str("AQ did not integrate current main when it prepared this checkout. Verify the supplied tree and report the checks you ran.\n");
    } else if tree.conflicts.is_empty() {
        note.push_str("AQ integrated the main revision fetched at startup. The merge was clean. Verify the supplied tree and report the checks you ran.\n");
    } else {
        note.push_str("AQ integrated the main revision fetched at startup with conflicts. Resolve conflict markers in these paths:\n");
        let mut bytes_left = 4096;
        for (index, path) in tree.conflicts.iter().enumerate() {
            let quoted = serde_json::to_string(path).ok()?;
            let line_bytes = quoted.len() + 3;
            if line_bytes > bytes_left {
                writeln!(
                    note,
                    "- {} additional conflicted paths omitted.",
                    tree.conflicts.len() - index
                )
                .ok()?;
                break;
            }
            writeln!(note, "- {quoted}").ok()?;
            bytes_left -= line_bytes;
        }
    }
    Some(note)
}

/// [`NodeGit`] with the node's [`Remote`], for async callers.
pub struct Node {
    git: std::sync::Arc<NodeGit>,
    remote: Remote,
    seed: seed::SeedConfig,
    /// The background pushers of recorded commits, by worktree path.
    pushers: std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<Pusher>>>,
}

/// One background push at a time per worktree, of the HEAD that is newest
/// when it runs: a request while one runs only asks for one more run, so a
/// newer record replaces a pending older push instead of queueing behind it.
struct Pusher {
    running: tokio::sync::watch::Sender<bool>,
    again: std::sync::atomic::AtomicBool,
}

impl Pusher {
    fn new() -> Self {
        Self {
            running: tokio::sync::watch::channel(false).0,
            again: false.into(),
        }
    }

    /// Runs `job` on a blocking thread now, or once more after the running
    /// job, which it then reruns: every job must push the newest HEAD.
    fn request(self: &std::sync::Arc<Self>, job: impl Fn() + Send + Sync + 'static) {
        use std::sync::atomic::Ordering::SeqCst;
        // Both state changes happen under the watch's lock, so no request is lost.
        let start = self.running.send_if_modified(|running| {
            if *running {
                self.again.store(true, SeqCst);
                return false;
            }
            *running = true;
            true
        });
        if !start {
            return;
        }
        let (this, job) = (self.clone(), std::sync::Arc::new(job));
        tokio::spawn(async move {
            loop {
                let job = job.clone();
                let _ = tokio::task::spawn_blocking(move || job()).await;
                let done = this.running.send_if_modified(|running| {
                    if this.again.swap(false, SeqCst) {
                        return false;
                    }
                    *running = false;
                    true
                });
                if done {
                    break;
                }
            }
        });
    }

    /// Returns once no push runs or is pending.
    async fn idle(&self) {
        let _ = self.running.subscribe().wait_for(|running| !running).await;
    }
}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Node { .. }")
    }
}

impl Config {
    pub fn limits(&self) -> Limits {
        Limits {
            command_timeout: Duration::from_millis(self.command_timeout_ms),
            fetch_stall_timeout: Duration::from_millis(
                self.fetch_stall_timeout_ms
                    .unwrap_or(self.command_timeout_ms),
            ),
            seed_step: self.seed_step_commits.unwrap_or(DEFAULT_SEED_STEP),
            push_attempts: self.push_attempts,
            retry_delay: Duration::from_millis(self.retry_delay_ms),
        }
    }
    pub fn node(&self, remote: Remote) -> Node {
        let limits = self.limits();
        let identity = (self.author_name.clone(), self.author_email.clone());
        let git = NodeGit::new(
            self.git.clone(),
            self.repositories.clone(),
            identity,
            limits,
        );
        Node {
            git: git.into(),
            remote,
            seed: self.seed.clone(),
            pushers: Default::default(),
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .context("node git worker failed")?
}

impl Node {
    pub async fn grant(&self, attempt: Uuid, remaining: Duration) -> Result<Option<Grant>> {
        self.remote
            .grant(attempt, remaining.min(self.git.limits.command_timeout))
            .await
    }
    /// Adds the attempt's worktree from the grant already checked by the caller.
    pub async fn start(&self, attempt: Uuid, path: PathBuf, grant: Grant) -> Result<Worktree> {
        self.start_as(attempt, path, grant, None).await
    }
    pub async fn start_as(
        &self,
        attempt: Uuid,
        path: PathBuf,
        grant: Grant,
        author: Option<GitAuthor>,
    ) -> Result<Worktree> {
        let (git, remote) = (self.git.clone(), self.remote.clone());
        blocking(move || {
            let mut tree = git.start_as(
                &remote,
                &grant,
                attempt,
                &path,
                author.as_ref().map(GitAuthor::identity),
            )?;
            // The view of main is a convenience: without it the attempt still runs.
            if let Err(error) = git.add_main_view(&remote, &mut tree) {
                eprintln!("aq-node-git: no main view for attempt {attempt}: {error:#}");
            }
            Ok(tree)
        })
        .await
    }
    /// Verify the owner-selected commit and clean files before recovering a missing sandbox.
    pub async fn verify_checkout(
        &self,
        attempt: Uuid,
        path: PathBuf,
        repository: Uuid,
        task_ref: String,
        expected: String,
    ) -> Result<()> {
        let git = self.git.clone();
        blocking(move || {
            let worktree = NodeGit::open(&path)?;
            ensure!(
                worktree.attempt == attempt
                    && worktree.grant.repository_id == repository
                    && worktree.grant.task_ref == task_ref
                    && worktree.repository == git.repository(repository),
                "checkout does not belong to this attempt and repository"
            );
            git.verified_link(&worktree.repository, &path)?;
            ensure!(
                git.ok(&path, &["rev-parse", "HEAD"], None)?.trim() == expected,
                "retained checkout revision differs"
            );
            let plan = workspaces::load(&path)?;
            if let Some(update) = plan.pin_update_for(repository) {
                pin_update::require_applied(&path, &plan)?;
                ensure!(
                    git.only_authorized_pin_diff(&path, update)?,
                    "retained checkout has uncommitted changes"
                );
            } else {
                ensure!(
                    git.ok(
                        &path,
                        &[
                            "status",
                            "--porcelain=v1",
                            "--untracked-files=all",
                            "--ignore-submodules=none"
                        ],
                        None
                    )?
                    .is_empty(),
                    "retained checkout has uncommitted changes"
                );
            }
            Ok(())
        })
        .await
    }
    /// Commits and pushes the attempt's worktree at `path` ([`NodeGit::finish`]).
    pub async fn finish(&self, path: PathBuf, message: String) -> Result<(Worktree, Pushed)> {
        self.finish_as(path, message, None).await
    }
    pub async fn finish_as(
        &self,
        path: PathBuf,
        message: String,
        author: Option<GitAuthor>,
    ) -> Result<(Worktree, Pushed)> {
        self.pushed(&path).await;
        let (git, remote) = (self.git.clone(), self.remote.clone());
        blocking(move || {
            let worktree = NodeGit::open(&path)?;
            let pushed = git.finish_as(
                &remote,
                &worktree,
                &message,
                author.as_ref().map(GitAuthor::identity),
            )?;
            Ok((worktree, pushed))
        })
        .await
    }
    /// Publishes the stopped result under the original attempt's lease, using the
    /// exact commit frozen by the result journal before the first push.
    pub async fn finish_result(
        &self,
        path: PathBuf,
        attempt: Uuid,
        author: Option<GitAuthor>,
        frozen: Option<aq_worker_protocol::ObjectId>,
        freeze: impl AsyncFnOnce(aq_worker_protocol::ObjectId) -> Result<()>,
    ) -> Result<Pushed> {
        self.finish_result_with_checkpoint(path, attempt, author, frozen, None, freeze)
            .await
    }
    pub async fn finish_result_with_checkpoint(
        &self,
        path: PathBuf,
        attempt: Uuid,
        author: Option<GitAuthor>,
        frozen: Option<aq_worker_protocol::ObjectId>,
        checkpoint: Option<lfs::LfsCheckpoint>,
        freeze: impl AsyncFnOnce(aq_worker_protocol::ObjectId) -> Result<()>,
    ) -> Result<Pushed> {
        self.pushed(&path).await;
        let git = self.git.clone();
        let (tree, head, new) = blocking(move || {
            let tree = NodeGit::open(&path)?;
            ensure!(
                tree.attempt == attempt,
                "result worktree belongs to another attempt"
            );
            ensure!(
                tree.grant.endpoint == endpoint(tree.grant.repository_id),
                "read-only or sibling source cannot be uploaded as primary"
            );
            let new = frozen.is_none();
            let head = if let Some(head) = frozen {
                if git.ok(&path, &["rev-parse", "HEAD"], None)? != head.hex {
                    return Err(
                        client::WorkspaceChanged("result worktree HEAD changed".into()).into(),
                    );
                }
                head
            } else {
                let pins = gitlinks::protected_source(&path, tree.grant.repository_id)?;
                let hex = git.commit_protected(
                    &path,
                    &pins,
                    &format!("AQ attempt {attempt}"),
                    author.as_ref().map(GitAuthor::identity),
                )?;
                let range = git.collect_lfs_range(&path, &tree.repository, &tree.start, &hex)?;
                if !range.objects.is_empty() {
                    let digests: std::collections::BTreeSet<String> =
                        range.objects.iter().map(|o| o.sha256.clone()).collect();
                    lfs::objects::pin_pending(&tree.repository, tree.attempt, &digests)?;
                }
                aq_worker_protocol::ObjectId {
                    algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
                    hex,
                }
            };
            Ok((tree, head, new))
        })
        .await?;
        if new {
            freeze(head.clone()).await?;
        }
        let (git, remote) = (self.git.clone(), self.remote.clone());
        blocking(move || {
            let plan = workspaces::load(&tree.path)?;
            let source = checkpoint
                .map(|c| workspaces::SourceIdentity {
                    repository_id: tree.grant.repository_id,
                    binding_generation: c.binding_generation,
                    checkout_head: tree.start.clone(),
                })
                .or_else(|| plan.primary_lfs_v1.as_ref().map(|lfs| lfs.identity()));
            git.retain_lfs_range(
                &remote,
                &tree,
                &head.hex,
                checkpoint.map(|c| c.operation),
                source,
                workspaces::Access::Write,
            )?;
            if !new && git.task_ref_at(&remote, &tree, &head.hex)? {
                return Ok(Pushed::Pushed {
                    task_ref: tree.grant.task_ref,
                    commit: head.hex,
                });
            }
            git.push_task_ref(&remote, &tree, head.hex)
        })
        .await
    }

    /// The head the attempt's agent started from when the node's own start-up update
    /// from main moved it ([`Worktree::prepared`]); None: it started at its lease.
    pub async fn started_head(&self, path: PathBuf, attempt: Uuid) -> Result<Option<String>> {
        blocking(move || {
            let tree = NodeGit::open(&path)?;
            ensure!(
                tree.attempt == attempt,
                "worktree belongs to another attempt"
            );
            Ok(tree.prepared)
        })
        .await
    }

    /// Compare the published result's tree with the base from its original grant.
    pub async fn result_tree_changed(
        &self,
        path: PathBuf,
        attempt: Uuid,
        base: String,
        pushed: &Pushed,
    ) -> Result<bool> {
        let Pushed::Pushed { task_ref, commit } = pushed else {
            bail!("result tree comparison requires a pushed commit");
        };
        let (task_ref, commit) = (task_ref.clone(), commit.clone());
        let git = self.git.clone();
        blocking(move || {
            let tree = NodeGit::open(&path)?;
            ensure!(
                tree.attempt == attempt
                    && tree.grant.base == base
                    && tree.grant.task_ref == task_ref
                    && git.ok(&path, &["rev-parse", "HEAD"], None)? == commit,
                "pushed result differs from its original worktree or grant"
            );
            git.result_tree_changed(&path, &base, &commit)
        })
        .await
    }

    /// Inspects `path`'s current worktree HEAD after waiting for any in-flight agent push,
    /// returning whether new commits exist beyond the attempt's start and whether remote
    /// `task_ref` already holds that commit.
    pub async fn inspect_branch_head(
        &self,
        path: PathBuf,
        attempt: Uuid,
    ) -> Result<BranchHeadState> {
        self.pushed(&path).await;
        let (git, remote) = (self.git.clone(), self.remote.clone());
        blocking(move || {
            let tree = NodeGit::open(&path)?;
            ensure!(
                tree.attempt == attempt,
                "result worktree belongs to another attempt"
            );
            ensure!(
                tree.grant.endpoint == endpoint(tree.grant.repository_id),
                "read-only or sibling source cannot be retained as primary"
            );
            let hex = git.ok(&path, &["rev-parse", "HEAD"], None)?;
            let committed = hex != tree.start;
            let pushed = if committed && git.task_ref_at(&remote, &tree, &hex)? {
                Some(Pushed::Pushed {
                    task_ref: tree.grant.task_ref,
                    commit: hex.clone(),
                })
            } else {
                None
            };
            Ok(BranchHeadState {
                head: aq_worker_protocol::ObjectId {
                    algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
                    hex,
                },
                committed,
                pushed,
            })
        })
        .await
    }
    /// [`NodeGit::checkpoint`] of the attempt's worktree at `path` as `AQ
    /// attempt <id>`, or with a `record` message [`NodeGit::record`]. `held`
    /// (the caller's guard) is dropped only when the git work has ended, even
    /// when the caller stopped waiting.
    #[cfg(feature = "environment-try")]
    pub async fn checkpoint(
        &self,
        path: PathBuf,
        record: Option<(String, Option<String>)>,
        author: Option<GitAuthor>,
        fill: impl FnOnce(&Path) -> Result<()> + Send + 'static,
        held: impl Send + 'static,
    ) -> Result<String> {
        let (git, remote) = (self.git.clone(), self.remote.clone());
        let (recorded, at) = (record.is_some(), path.clone());
        let commit = blocking(move || {
            let _held = held;
            let worktree = NodeGit::open(&path)?;
            let author = author.as_ref().map(GitAuthor::identity);
            match record {
                Some((message, merge)) => {
                    let via = git.via(
                        &worktree.repository,
                        &remote,
                        Scope::Attempt(worktree.attempt),
                        &worktree.grant.endpoint,
                    )?;
                    git.record_snapshot(
                        &worktree,
                        (&message, merge.as_deref()),
                        author,
                        Some(via),
                        fill,
                    )
                }
                None => {
                    let message = format!("AQ attempt {}", worktree.attempt);
                    git.checkpoint(&remote, &worktree, &message, author, fill)
                }
            }
        })
        .await;
        if recorded
            && (commit.is_ok()
                || commit
                    .as_ref()
                    .err()
                    .and_then(|error| error.downcast_ref::<RecordFailure>())
                    .is_some_and(|failure| failure.landed == Some(true)))
        {
            self.push_recorded(at);
        }
        commit
    }

    /// [`NodeGit::fetch_ref`] for the attempt's worktree at `path`. `held`
    /// (the caller's guard) is dropped only when the work has ended.
    #[cfg(feature = "environment-try")]
    pub async fn fetch(
        &self,
        path: PathBuf,
        reference: String,
        publish: impl FnOnce(&str, &str) -> Result<()> + Send + 'static,
        held: impl Send + 'static,
    ) -> Result<String> {
        let (git, remote) = (self.git.clone(), self.remote.clone());
        blocking(move || {
            let _held = held;
            git.fetch_ref(&remote, &path, &reference, publish)
        })
        .await
    }

    /// Pushes the HEAD of the attempt's worktree at `path` to its task ref in
    /// the background ([`NodeGit::push_head`]), after any push already running
    /// there. A failure is logged and kept for `service status`; the next
    /// record or the result push retries it.
    pub fn push_recorded(&self, path: PathBuf) {
        let (git, remote) = (self.git.clone(), self.remote.clone());
        self.pusher(&path).request(move || {
            if record(&path).exists() {
                let _ = git.push_head(&remote, &path);
            }
        });
    }

    /// Returns once no background push of the worktree at `path` runs or is pending.
    pub async fn pushed(&self, path: &Path) {
        let pusher = self.pushers.lock().unwrap().get(path).cloned();
        if let Some(pusher) = pusher {
            pusher.idle().await;
        }
    }

    fn pusher(&self, path: &Path) -> std::sync::Arc<Pusher> {
        let mut pushers = self.pushers.lock().unwrap();
        (pushers.entry(path.to_owned()))
            .or_insert_with(|| Pusher::new().into())
            .clone()
    }
    /// [`NodeGit::checkout`] for an environment job.
    #[cfg(feature = "environment-job")]
    pub async fn checkout(
        &self,
        job: Uuid,
        repository: Uuid,
        commit: String,
        path: PathBuf,
    ) -> Result<Synced> {
        let (git, remote) = (self.git.clone(), self.remote.clone());
        blocking(move || git.checkout(&remote, job, repository, &commit, &path)).await
    }
    /// [`NodeGit::prune`].
    #[cfg(feature = "environment-job")]
    pub async fn prune(&self) -> Result<()> {
        let git = self.git.clone();
        blocking(move || git.prune()).await
    }
    /// [`NodeGit::discard`].
    pub async fn discard(&self, repository: Uuid, path: PathBuf) -> Result<()> {
        let git = self.git.clone();
        blocking(move || git.discard(repository, &path)).await
    }
    /// Removes the attempt's worktree at `path`, if it is still there.
    pub async fn end(&self, path: PathBuf) -> Result<()> {
        self.pushed(&path).await;
        self.pushers.lock().unwrap().remove(&path);
        let git = self.git.clone();
        blocking(move || match record(&path).exists() {
            true => git.end(&NodeGit::open(&path)?),
            false => Ok(()),
        })
        .await
    }
}

impl NodeGit {
    fn result_tree_changed(&self, path: &Path, base: &str, commit: &str) -> Result<bool> {
        let tree = |oid: &str| self.ok(path, &["rev-parse", &format!("{oid}^{{tree}}")], None);
        Ok(tree(base)? != tree(commit)?)
    }

    pub fn new(
        git: PathBuf,
        repositories: PathBuf,
        identity: (String, String),
        limits: Limits,
    ) -> Self {
        Self {
            git,
            repositories,
            identity,
            limits,
            clock: std::sync::Arc::new(Monotonic::default()),
        }
    }

    /// Measures fetch stalls and command timeouts by `clock`.
    pub fn with_clock(self, clock: std::sync::Arc<dyn Clock>) -> Self {
        Self { clock, ..self }
    }

    /// Where the node's repositories are; [`seeding`] reads their seeds.
    pub fn repositories(&self) -> &Path {
        &self.repositories
    }

    pub fn repository(&self, id: Uuid) -> PathBuf {
        self.repositories.join(format!("{id}.git"))
    }

    /// The project's repository is current: seeded the first time (and
    /// until a seed is complete), fetched (and pruned) after. Every branch of
    /// central aq-git is mirrored under `refs/remotes/central/`; the grant's
    /// commits must be among them. The caller holds the repository's lock.
    ///
    /// A blob-less repository ([`seed`]) is fetched the same way, with the blob filter:
    /// commits and trees only, never a full fetch.
    fn sync(
        &self,
        remote: &Remote,
        (endpoint, scope): (&str, Scope),
        commits: &[&str],
        repo: &Path,
    ) -> Result<Synced> {
        let id = repository_of(repo).context("repository path")?;
        let via = self.via(repo, remote, scope, endpoint)?;
        let synced = if self.seeded(repo)? {
            self.fetch(repo, via, endpoint)?;
            Synced::Fetched
        } else {
            self.seed_steps(repo, via, endpoint, id, &|| false)?;
            Synced::Cloned
        };
        self.prepare_offline_lfs(repo)?;
        seed::touch(self, id)?;
        for (index, commit) in commits.iter().enumerate() {
            let object = format!("{commit}^{{commit}}");
            if index == 0
                && endpoint.starts_with("/v1/git/workspaces/")
                && let Scope::Attempt(attempt) = scope
                && !self.run(repo, &["cat-file", "-e", &object], None)?.ok
            {
                self.import_workspace_bundle(remote, endpoint, attempt, repo, commit)?;
            }
            self.ok(repo, &["cat-file", "-e", &object], None)
                .context("the commit is not in central aq-git")?;
        }
        Ok(synced)
    }

    /// How commands for the repository at `repo` reach `endpoint`: a blob-less
    /// repository names central aq-git there as its promisor remote.
    fn via<'a>(
        &self,
        repo: &Path,
        remote: &'a Remote,
        scope: Scope,
        endpoint: &'a str,
    ) -> Result<Via<'a>> {
        let mut via = Via::new(remote, scope);
        if self.partial(repo)? {
            via.promisor = Some(endpoint);
        }
        Ok(via)
    }

    /// A blob-less repository ([`seed`]): commits and trees, blobs on demand.
    pub fn partial(&self, repo: &Path) -> Result<bool> {
        if !repo.join("HEAD").exists() {
            return Ok(false);
        }
        // Git's current partial-clone format uses per-remote settings. Do not
        // mistake it for a full repository and omit the filter on later fetches.
        let promisor = self.run(
            repo,
            &["config", "--bool", "--get", "remote.central.promisor"],
            None,
        )?;
        let filter = self.run(
            repo,
            &["config", "--get", "remote.central.partialclonefilter"],
            None,
        )?;
        if promisor.ok
            && promisor.stdout.trim() == "true"
            && filter.ok
            && filter.stdout.trim() == "blob:none"
        {
            return Ok(true);
        }
        // Older worker seeds used only the legacy extension. Keep them partial;
        // seed() persists the per-remote settings on their next refresh.
        let out = self.run(repo, &["config", "--get", "extensions.partialclone"], None)?;
        Ok(out.ok && out.stdout.trim() == PROMISOR)
    }

    fn import_workspace_bundle(
        &self,
        remote: &Remote,
        endpoint: &str,
        attempt: Uuid,
        repo: &Path,
        commit: &str,
    ) -> Result<()> {
        ensure!(
            self.try_import_workspace_bundle(remote, endpoint, attempt, repo, commit)?,
            "exact workspace bundle for {commit} is not available from the authorized source"
        );
        Ok(())
    }

    /// A read-only exact checkout (a submodule child) on a store that holds no
    /// complete seed: the authorized exact bundle alone supplies the commit, so
    /// no advertised branch or upstream is needed. The bundle request is made
    /// on every such start, also when the commit is cached, so a revoked grant
    /// refuses a warm reuse too. `None`: no bundle is offered (404) or the
    /// store is seeded; the caller synchronizes as usual.
    fn sync_exact(
        &self,
        remote: &Remote,
        grant: &Grant,
        attempt: Uuid,
        repo: &Path,
    ) -> Result<Option<Synced>> {
        if grant.lease.is_some()
            || !grant.branches.is_empty()
            || grant.update_from_main
            || !workspaces::scoped_endpoint(&grant.endpoint, grant.repository_id)
            || self.seeded(repo)?
        {
            return Ok(None);
        }
        let cold = !repo.join("HEAD").exists();
        if cold {
            std::fs::create_dir_all(repo)?;
            self.ok(repo, &["init", "--bare", "--quiet"], None)?;
        }
        let imported =
            self.try_import_workspace_bundle(remote, &grant.endpoint, attempt, repo, &grant.base);
        match imported {
            Ok(true) => {}
            Ok(false) if cold => {
                // Leave no empty store behind: ordinary seeding starts clean.
                std::fs::remove_dir_all(repo)?;
                return Ok(None);
            }
            Ok(false) => return Ok(None),
            Err(error) => {
                if cold {
                    let _ = std::fs::remove_dir_all(repo);
                }
                return Err(error);
            }
        }
        self.prepare_offline_lfs(repo)?;
        let object = format!("{}^{{commit}}", grant.base);
        self.ok(repo, &["cat-file", "-e", &object], None)
            .context("the exact workspace bundle did not supply the approved commit")?;
        Ok(Some(if cold {
            Synced::Cloned
        } else {
            Synced::Fetched
        }))
    }

    fn try_import_workspace_bundle(
        &self,
        remote: &Remote,
        endpoint: &str,
        attempt: Uuid,
        repo: &Path,
        commit: &str,
    ) -> Result<bool> {
        // Called from Node::start_siblings's blocking task with the cache lock
        // held. The temporary file is removed after success or a partial read.
        let bundle = tempfile::NamedTempFile::new_in(&self.repositories)?;
        let path = bundle
            .path()
            .to_str()
            .context("workspace bundle path UTF-8")?;
        let found =
            tokio::runtime::Handle::try_current()?.block_on(remote.try_workspace_bundle(
                attempt,
                endpoint,
                bundle.reopen()?,
                self.limits.command_timeout,
            ))?;
        if !found {
            return Ok(false);
        }
        let heads = self.ok(repo, &["bundle", "list-heads", path], None)?;
        ensure!(
            !heads.contains('\n') && heads.split_once(' ').map(|(oid, _)| oid) == Some(commit),
            "workspace bundle differs from the approved commit"
        );
        self.ok(repo, &["bundle", "unbundle", path], None)?;
        Ok(true)
    }

    /// Syncs the project's repository and adds the attempt's worktree at
    /// `path`: from the task branch head when the grant has
    /// a lease (a returned task), else from the base.
    pub fn start(
        &self,
        remote: &Remote,
        grant: &Grant,
        attempt: Uuid,
        path: &Path,
    ) -> Result<Worktree> {
        self.start_as(remote, grant, attempt, path, None)
    }

    pub fn start_as(
        &self,
        remote: &Remote,
        grant: &Grant,
        attempt: Uuid,
        path: &Path,
        author: Option<(&str, &str)>,
    ) -> Result<Worktree> {
        self.start_with(remote, grant, attempt, path, author, false)
    }

    /// [`NodeGit::start`] for a read-only exact child: a store without a
    /// complete seed is restored from the authorized exact bundle.
    pub(crate) fn start_exact(
        &self,
        remote: &Remote,
        grant: &Grant,
        attempt: Uuid,
        path: &Path,
    ) -> Result<Worktree> {
        self.start_with(remote, grant, attempt, path, None, true)
    }

    fn start_with(
        &self,
        remote: &Remote,
        grant: &Grant,
        attempt: Uuid,
        path: &Path,
        author: Option<(&str, &str)>,
        exact: bool,
    ) -> Result<Worktree> {
        grant.validate()?;
        ensure!(path.is_absolute(), "worktree path must be absolute");
        let repo = self.repository(grant.repository_id);
        let _lock = self.lock(grant.repository_id)?;
        let commits: Vec<&str> = std::iter::once(&grant.base)
            .chain(&grant.lease)
            .map(String::as_str)
            .collect();
        let scope = (grant.endpoint.as_str(), Scope::Attempt(attempt));
        let exact = match exact {
            true => self.sync_exact(remote, grant, attempt, &repo)?,
            false => None,
        };
        let synced = match exact {
            Some(synced) => synced,
            None => self.sync(remote, scope, &commits, &repo)?,
        };
        for pin in grant.branches.values() {
            self.fetch_retained(&repo, remote, attempt, &grant.endpoint, pin)?;
        }
        let from = grant.lease.clone().unwrap_or_else(|| grant.base.clone());
        // A worktree an earlier boot left behind for this attempt is replaced.
        self.remove_worktree(&repo, path)?;
        {
            use std::os::unix::fs::DirBuilderExt as _;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path.parent().context("worktree parent")?)?;
        }
        let target = path.to_str().context("worktree path UTF-8")?;
        // The predecessor can still have a worktree when the next attempt
        // starts after a handoff. Each worktree owns its HEAD independently.
        // In a blob-less repository the checkout fetches the blobs it needs.
        let via = self.via(&repo, remote, scope.1, scope.0)?;
        let add = ["worktree", "add", "--quiet", "--detach", target, &from];
        self.ok(&repo, &add, Some(via))?;
        // Strip group/world write bits on the freshly created worktree directory so a
        // permissive process umask (e.g. 0002) never trips `result source directory owner/mode`.
        {
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
            let meta = std::fs::symlink_metadata(path)?;
            ensure!(
                meta.is_dir() && meta.uid() == unsafe { libc::geteuid() },
                "fresh worktree directory owner changed"
            );
            let mode = meta.permissions().mode() & 0o7777;
            if mode & 0o022 != 0 {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o022))?;
            }
        }
        let conflicts = match (&grant.lease, grant.update_from_main) {
            (Some(_), true) => self.merge_main(path, grant, author, via)?,
            _ => vec![],
        };
        let prepared = if grant.lease.is_some() && grant.update_from_main {
            Some(
                self.ok(path, &["rev-parse", "--verify", "HEAD"], None)?
                    .trim()
                    .to_owned(),
            )
        } else {
            None
        };
        // Pin before releasing the lock. A second slot may fetch a different
        // tip before the optional detached view is created.
        let main_ref = format!("{TRACKING}main^{{commit}}");
        let found = self.run(
            &repo,
            &["rev-parse", "--verify", "--quiet", &main_ref],
            None,
        )?;
        let main = (found.ok && oid(found.stdout.trim())).then(|| found.stdout.trim().to_owned());
        let worktree = Worktree {
            prepared,
            attempt,
            repository: repo,
            path: path.to_owned(),
            grant: grant.clone(),
            start: from,
            synced,
            conflicts,
            main,
            fetched: Default::default(),
        };
        std::fs::write(record(path), serde_json::to_vec(&worktree)?)?;
        Ok(worktree)
    }

    /// Checks out central aq-git's main, as the node last fetched it, detached
    /// at [`main_view`] and records its commit. A view an earlier start left is
    /// replaced; without a main branch there is none.
    pub fn add_main_view(&self, remote: &Remote, worktree: &mut Worktree) -> Result<()> {
        let (id, endpoint) = (
            worktree.grant.repository_id,
            worktree.grant.endpoint.clone(),
        );
        let repo = self.repository(id);
        let _lock = self.lock(id)?;
        let view = main_view(&worktree.path);
        self.remove_worktree(&repo, &view)?;
        if let Some(commit) = worktree.main.as_deref().filter(|v| oid(v)) {
            let via = self.via(&repo, remote, Scope::Attempt(worktree.attempt), &endpoint)?;
            let target = view.to_str().context("main view path UTF-8")?;
            let add = ["worktree", "add", "--quiet", "--detach", target, commit];
            if let Err(error) = self.ok(&repo, &add, Some(via)) {
                self.remove_worktree(&repo, &view)?;
                return Err(error);
            }
        }
        Ok(())
    }

    /// A returned task with `update_from_main`: merges central aq-git's
    /// `refs/heads/main` as just fetched (aq-git keeps it at the synced origin
    /// head; the grant's base is the replaced attempt's, not current main) and
    /// commits the merge. Conflicted files are committed with their markers;
    /// their paths are returned.
    fn merge_main(
        &self,
        dir: &Path,
        grant: &Grant,
        author: Option<(&str, &str)>,
        via: Via,
    ) -> Result<Vec<String>> {
        let main = format!("{TRACKING}main");
        self.ok(dir, &["rev-parse", "--verify", "--quiet", &main], None)
            .context("central aq-git has no refs/heads/main")?;
        let message = format!("Merge main into {}", grant.branch());
        let merge = [
            "merge",
            "--quiet",
            "--no-ff",
            "--no-edit",
            "-m",
            &message,
            &main,
        ];
        let merged = self.run_as(dir, &merge, Some(via), author)?;
        if merged.ok {
            return Ok(vec![]);
        }
        if let Some(conflict) = self.find_gitlink_merge_conflict(dir)? {
            let _ = self.run(dir, &["merge", "--abort"], None);
            return Err(conflict.into());
        }
        let unmerged = ["diff", "--name-only", "-z", "--diff-filter=U"];
        let conflicts: Vec<String> = (self.ok(dir, &unmerged, None)?.split('\0'))
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect();
        ensure!(
            !conflicts.is_empty(),
            "merge of main failed: {}",
            merged.stderr.trim()
        );
        self.ok(dir, &["add", "--all"], None)?;
        self.ok_as(
            dir,
            &["commit", "--quiet", "--no-verify", "--no-edit"],
            None,
            author,
        )?;
        Ok(conflicts)
    }

    /// The worktree [`NodeGit::start`] made at `path`.
    pub fn open(path: &Path) -> Result<Worktree> {
        let worktree: Worktree = serde_json::from_slice(&std::fs::read(record(path))?)?;
        worktree.grant.validate()?;
        ensure!(worktree.path == path, "worktree record moved");
        Ok(worktree)
    }

    /// After the stopped-writer proof and the copy-back (whose secret scan runs
    /// before this): commits the whole tree, as `workspace.checkpoint mode:all`
    /// did, and pushes it to the task ref under the attempt's lease
    /// ([`NodeGit::push_task_ref`]). Never forces.
    pub fn finish(&self, remote: &Remote, worktree: &Worktree, message: &str) -> Result<Pushed> {
        self.finish_as(remote, worktree, message, None)
    }

    pub fn finish_as(
        &self,
        remote: &Remote,
        worktree: &Worktree,
        message: &str,
        author: Option<(&str, &str)>,
    ) -> Result<Pushed> {
        let pins = gitlinks::protected_source(&worktree.path, worktree.grant.repository_id)?;
        let commit = self.commit_protected(&worktree.path, &pins, message, author)?;
        self.push_task_ref(remote, worktree, commit)
    }

    /// Pushes `commit` to the task ref under the attempt's lease, which moves
    /// with the attempt's own pushes: the ref must be at the grant's lease or
    /// at an ancestor of `commit` (a commit this attempt pushed before). Any
    /// other head is another writer's, and the push is an error: the commit
    /// stays on the attempt's HEAD and a later push retries it. Never forces.
    fn push_task_ref(
        &self,
        remote: &Remote,
        worktree: &Worktree,
        commit: String,
    ) -> Result<Pushed> {
        let pushed = self.push_task_commit(remote, worktree.into(), commit)?;
        let failed = worktree.path.with_extension(PUSH_FAILED);
        if failed.exists() {
            std::fs::remove_file(failed)?;
        }
        Ok(pushed)
    }

    fn push_task_commit(
        &self,
        remote: &Remote,
        target: PushTarget<'_>,
        commit: String,
    ) -> Result<Pushed> {
        let grant = target.grant;
        let head = self.task_ref_head(remote, target)?;
        let ours = head == grant.lease
            || head.as_deref().is_some_and(|head| {
                let ancestry = ["merge-base", "--is-ancestor", head, &commit];
                self.run(target.path, &ancestry, None)
                    .is_ok_and(|out| out.ok)
            });
        let moved = || {
            anyhow::anyhow!(
                "the task ref {} is at {}, not at this attempt's lease {} or a commit it pushed: \
                 another writer moved it; commit {commit} is kept for a later push",
                grant.task_ref,
                head.as_deref().unwrap_or("nothing"),
                grant.lease.as_deref().unwrap_or("(no branch)"),
            )
        };
        if !ours {
            return Err(moved());
        }
        let lease = format!(
            "--force-with-lease={}:{}",
            grant.task_ref,
            head.as_deref().unwrap_or_default()
        );
        match self.push(remote, target, &lease, &grant.task_ref, commit.clone())? {
            Pushed::Conflict => Err(moved()),
            pushed => Ok(pushed),
        }
    }

    /// A mid-run push of the HEAD of the attempt's worktree at `path` (the
    /// agent's recorded commits) to the task ref ([`NodeGit::push_task_ref`]).
    /// Nothing to push: a sibling's worktree, a HEAD still at the start, or an
    /// attempt whose push aq-git refused for want of an LFS receipt (logged
    /// once; the result push handles LFS). A failure is logged and its reason
    /// kept at `<path>.push-failed` until a push lands.
    pub fn push_head(&self, remote: &Remote, path: &Path) -> Result<()> {
        let worktree = Self::open(path)?;
        let lfs = path.with_extension(PUSH_LFS);
        if worktree.grant.endpoint != endpoint(worktree.grant.repository_id) || lfs.exists() {
            return Ok(());
        }
        let head = self.ok(path, &["rev-parse", "HEAD"], None)?;
        if head == worktree.start {
            return Ok(());
        }
        let Err(error) = self.push_task_ref(remote, &worktree, head) else {
            return Ok(());
        };
        let (attempt, reason) = (worktree.attempt, format!("{error:#}"));
        if reason.contains(LFS_PUSH_REFUSED) {
            std::fs::write(lfs, &reason)?;
            eprintln!(
                "aq-node-git: attempt {attempt}: no mid-run pushes, the result push carries its LFS objects: {reason}"
            );
            return Ok(());
        }
        eprintln!("aq-node-git: attempt {attempt}: recorded commits not pushed yet: {reason}");
        std::fs::write(path.with_extension(PUSH_FAILED), &reason)?;
        Err(error)
    }

    fn task_ref_at(&self, remote: &Remote, worktree: &Worktree, commit: &str) -> Result<bool> {
        Ok(self.task_ref_head(remote, worktree.into())?.as_deref() == Some(commit))
    }

    /// The task ref's head in central aq-git, if the branch exists.
    fn task_ref_head(&self, remote: &Remote, target: PushTarget<'_>) -> Result<Option<String>> {
        let grant = target.grant;
        let url = remote.url(&grant.endpoint);
        let via = self.via(
            target.repository,
            remote,
            Scope::Attempt(target.attempt),
            &grant.endpoint,
        )?;
        let out = self.run(
            target.path,
            &["ls-remote", "--refs", &url, &grant.task_ref],
            Some(via),
        )?;
        if forbidden(&out) {
            return Err(PublicationRefused {
                attempt: target.attempt,
                target: grant.task_ref.clone(),
            }
            .into());
        }
        ensure!(out.ok, failure("ls-remote", &out, Some(via)));
        Ok(out
            .stdout
            .trim()
            .split_once('\t')
            .filter(|(head, r)| *r == grant.task_ref && oid(head))
            .map(|(head, _)| head.to_owned()))
    }

    pub(crate) fn commit_protected(
        &self,
        dir: &Path,
        pins: &gitlinks::ProtectedPins,
        message: &str,
        author: Option<(&str, &str)>,
    ) -> Result<String> {
        match &pins.pin_update {
            Some(envelope) => {
                self.commit_outgoing_with_pin_update(dir, &pins.children, envelope, message, author)
            }
            None => self.commit(dir, &pins.children, message, author),
        }
    }

    /// Commits the whole tree at `dir` on its HEAD, as `workspace.checkpoint
    /// mode:all` did; an unchanged tree is its HEAD.
    /// Authorized children keep their exact gitlinks and committed declaration.
    fn commit(
        &self,
        dir: &Path,
        children: &[workspaces::SubmoduleSource],
        message: &str,
        author: Option<(&str, &str)>,
    ) -> Result<String> {
        self.stage(dir, children)?;
        if !self.run(dir, &["diff", "--cached", "--quiet"], None)?.ok {
            self.ok_as(
                dir,
                &[
                    "-c",
                    "core.fsync=all",
                    "commit",
                    "--quiet",
                    "--no-verify",
                    "-m",
                    message,
                ],
                None,
                author,
            )?;
        }
        self.ok(dir, &["rev-parse", "HEAD"], None)
    }

    /// Pushes `commit` to `target` with `force` (a lease or `--force`),
    /// retrying a lost or refused push the same way.
    fn push(
        &self,
        remote: &Remote,
        owner: PushTarget<'_>,
        force: &str,
        target: &str,
        commit: String,
    ) -> Result<Pushed> {
        let url = remote.url(&owner.grant.endpoint);
        let refspec = format!("{commit}:{target}");
        let args = ["push", "--porcelain", "--no-verify", force, &url, &refspec];
        let mut last = None;
        for n in 0..self.limits.push_attempts {
            if n > 0 {
                std::thread::sleep(self.limits.retry_delay);
            }
            let scope = Scope::Attempt(owner.attempt);
            let via = self.via(owner.repository, remote, scope, &owner.grant.endpoint)?;
            let out = self.run(owner.path, &args, Some(via))?;
            // Porcelain: `<flag>\t<from>:<to>\t<summary>`; `=` is "up to date",
            // which is what a retry sees after a push whose reply was lost.
            let ours = |l: &&str| l.split('\t').nth(1).is_some_and(|r| r.ends_with(target));
            match out.stdout.lines().find(ours) {
                Some(l) if out.ok && !l.starts_with('!') => {
                    return Ok(Pushed::Pushed {
                        task_ref: target.to_owned(),
                        commit,
                    });
                }
                Some(l) if l.starts_with('!') && l.contains("(stale info)") => {
                    return Ok(Pushed::Conflict);
                }
                _ => last = Some(out),
            }
        }
        if last.as_ref().is_some_and(forbidden) {
            return Err(PublicationRefused {
                attempt: owner.attempt,
                target: target.to_owned(),
            }
            .into());
        }
        let last = last.map_or_else(String::new, |out| format!("{}{}", out.stdout, out.stderr));
        bail!(
            "push to {target} failed {} times: {}",
            self.limits.push_attempts,
            remote.redact(last.trim())
        )
    }

    /// `aq environment try` (aq-server spec 0017 §6.2): the agent's live tree
    /// as a commit on the attempt's HEAD, force-pushed to [`try_ref`]. It is
    /// made as [`NodeGit::finish_as`] makes the result: a second worktree at
    /// HEAD (`<path>.try`), which `fill` makes hold the tree the way the
    /// copy-back does, then the same commit. The attempt's worktree, its index
    /// and HEAD, and the task ref are never touched.
    #[cfg(feature = "environment-try")]
    pub fn checkpoint(
        &self,
        remote: &Remote,
        worktree: &Worktree,
        message: &str,
        author: Option<(&str, &str)>,
        fill: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<String> {
        self.snapshot(worktree, message, author, fill, |_, commit| {
            let target = try_ref(worktree.attempt);
            match self.push(remote, worktree.into(), "--force", &target, commit)? {
                Pushed::Pushed { commit, .. } => Ok(commit),
                Pushed::Conflict => bail!("a forced push met a lease"),
            }
        })
    }

    /// The agent's recorded commit (for example a failing test before its
    /// fix): the live tree committed as [`NodeGit::checkpoint`] commits it, then
    /// the attempt's HEAD moved to it only if HEAD has not moved since. The
    /// worktree's files and index stay as they are: the result
    /// ([`NodeGit::finish_as`]) commits the copied-back tree on this HEAD, so
    /// the recorded commit is an ancestor of the delivered one. A tree equal to
    /// HEAD's records nothing and answers HEAD, so a repeat is a no-op.
    /// [`Node::checkpoint`] then pushes HEAD in the background
    /// ([`Node::push_recorded`]).
    #[cfg(feature = "environment-try")]
    pub fn record(
        &self,
        worktree: &Worktree,
        message: &str,
        author: Option<(&str, &str)>,
        fill: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<String> {
        self.record_snapshot(worktree, (message, None), author, None, fill)
    }

    #[cfg(feature = "environment-try")]
    fn record_snapshot(
        &self,
        worktree: &Worktree,
        (message, merge): (&str, Option<&str>),
        author: Option<(&str, &str)>,
        via: Option<Via<'_>>,
        fill: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<String> {
        let target = merge
            .map(|alias| {
                worktree
                    .merge_target(alias)
                    .ok_or_else(|| MergeRefused("No write grant for this merge target".into()))
            })
            .transpose()?;
        self.snapshot(worktree, message, author, fill, |head, commit| {
            let commit = match target {
                Some(target) => self
                    .merged_snapshot(
                        &worktree.path,
                        (head, target),
                        &commit,
                        message,
                        author,
                        via,
                    )
                    .map_err(|error| {
                        if error.is::<MergeRefused>() || error.is::<RecordFailure>() {
                            error
                        } else {
                            anyhow::Error::from(RecordFailure {
                                cause: "merge_verification_failed",
                                commit: None,
                                head: Some(head.into()),
                                landed: Some(false),
                            })
                            .context(error)
                        }
                    })?,
                None => commit,
            };
            if commit != head {
                let manifest = self.inspect_commit_lfs(&worktree.path, &commit)?;
                if !manifest.entries.is_empty() {
                    let digests: std::collections::BTreeSet<String> =
                        manifest.entries.iter().map(|e| e.sha256.clone()).collect();
                    lfs::objects::pin_pending(&worktree.repository, worktree.attempt, &digests)?;
                }
                let set = ["update-ref", "--no-deref", "HEAD", &commit, head];
                if let Err(error) = self.ok(&worktree.path, &set, None) {
                    return Err(anyhow::Error::from(self.record_failure(
                        &worktree.path,
                        "record_ref_update_failed",
                        Some(&commit),
                    ))
                    .context(error));
                }
            }
            Ok(commit)
        })
        .map_err(|error| {
            if error.is::<MergeRefused>() || error.is::<RecordFailure>() {
                error
            } else {
                anyhow::Error::from(RecordFailure::before_ref("snapshot_failed")).context(error)
            }
        })
    }

    /// `fill` a second worktree at the attempt's HEAD (`<path>.try`), commit
    /// it and hand HEAD and the commit to `keep`; the second worktree is
    /// removed whatever happened. One snapshot per attempt at a time.
    #[cfg(feature = "environment-try")]
    fn snapshot(
        &self,
        worktree: &Worktree,
        message: &str,
        author: Option<(&str, &str)>,
        fill: impl FnOnce(&Path) -> Result<()>,
        keep: impl FnOnce(&str, String) -> Result<String>,
    ) -> Result<String> {
        let (repo, tree) = (&worktree.repository, checkpoint_tree(&worktree.path));
        // One checkpoint per attempt at a time, even one its caller gave up on.
        let one = std::fs::File::open(record(&worktree.path))?;
        one.lock_exclusive()?;
        // The second worktree is checked out at HEAD, so each child's
        // placeholder is there; its gitlink is excluded from staging anyway.
        let children = gitlinks::protected(&worktree.path, worktree.grant.repository_id)?;
        let head = self.ok(&worktree.path, &["rev-parse", "HEAD"], None)?;
        {
            let _lock = self.lock(worktree.grant.repository_id)?;
            self.remove_worktree(repo, &tree)?;
            let target = tree.to_str().context("worktree path UTF-8")?;
            let add = ["worktree", "add", "--quiet", "--detach", target, &head];
            self.ok(repo, &add, None)?;
        }
        let kept = self
            .verify_pin_for_snapshot(&worktree.path, &tree, worktree.grant.repository_id)
            .and_then(|()| fill(&tree))
            .and_then(|()| keep(&head, self.commit(&tree, &children, message, author)?));
        let cleanup = || -> Result<()> {
            let _lock = self.lock(worktree.grant.repository_id)?;
            self.remove_worktree(repo, &tree)
        };
        if let Err(error) = cleanup() {
            // Cleanup can fail after update-ref. Preserve the recording outcome.
            if let Ok(commit) = &kept {
                return Err(anyhow::Error::from(self.record_failure(
                    &worktree.path,
                    "snapshot_cleanup_failed",
                    Some(commit),
                ))
                .context(error));
            }
        }
        kept
    }

    /// Removes the attempt's worktree and its record, then lets git pack and
    /// prune the shared repository.
    pub fn end(&self, worktree: &Worktree) -> Result<()> {
        #[cfg(feature = "environment-try")]
        self.discard(
            worktree.grant.repository_id,
            &checkpoint_tree(&worktree.path),
        )?;
        self.discard(worktree.grant.repository_id, &main_view(&worktree.path))?;
        self.discard(worktree.grant.repository_id, &worktree.path)?;
        std::fs::remove_file(record(&worktree.path))?;
        for kept in [PUSH_FAILED, PUSH_LFS, OWED_PUSHED, OWED_KEPT] {
            let kept = worktree.path.with_extension(kept);
            if kept.exists() {
                std::fs::remove_file(kept)?;
            }
        }
        let journal = worktree.path.with_extension("lfs-journal.json");
        if !journal.exists() {
            lfs::objects::unpin_pending(&worktree.repository, worktree.attempt)?;
            let receipt = worktree.path.with_extension("lfs-result.json");
            if receipt.is_file() {
                let saved: transport::lfs::CandidateWrite =
                    serde_json::from_slice(&std::fs::read(&receipt)?)?;
                self.ok(
                    &worktree.repository,
                    &[
                        "update-ref",
                        "-d",
                        &format!("refs/aq-git/transfers/{}", saved.transfer_id()),
                        &saved.candidate_head,
                    ],
                    None,
                )?;
            }
            for extension in [
                "lfs-result.json",
                "lfs-transfer.bundle",
                "workspace-checkpoint.json",
            ] {
                let path = worktree.path.with_extension(extension);
                if path.is_file() {
                    std::fs::remove_file(path)?;
                }
            }
        }
        Ok(())
    }

    /// An environment job (aq-server spec 0017) at `commit`: fetches the
    /// project's repository as [`NodeGit::start`] does, with the job named in
    /// [`transport::ENVIRONMENT_JOB_HEADER`] instead of an attempt, then adds
    /// a detached worktree at `path`. [`NodeGit::discard`] removes it.
    #[cfg(feature = "environment-job")]
    pub fn checkout(
        &self,
        remote: &Remote,
        job: Uuid,
        repository: Uuid,
        commit: &str,
        path: &Path,
    ) -> Result<Synced> {
        ensure!(oid(commit), "the job's commit is not a full object id");
        ensure!(path.is_absolute(), "worktree path must be absolute");
        let repo = self.repository(repository);
        let _lock = self.lock(repository)?;
        let endpoint = endpoint(repository);
        let scope = (endpoint.as_str(), Scope::EnvironmentJob(job));
        let synced = self.sync(remote, scope, &[commit], &repo)?;
        self.remove_worktree(&repo, path)?;
        std::fs::create_dir_all(path.parent().context("worktree parent")?)?;
        let target = path.to_str().context("worktree path UTF-8")?;
        let via = self.via(&repo, remote, scope.1, scope.0)?;
        let add = ["worktree", "add", "--quiet", "--detach", target, commit];
        self.ok(&repo, &add, Some(via))?;
        Ok(synced)
    }

    /// Drops the worktree records whose directories are gone, in every
    /// repository (after a crash left them).
    #[cfg(feature = "environment-job")]
    pub fn prune(&self) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(&self.repositories) else {
            return Ok(());
        };
        for entry in entries {
            let name = entry?.file_name();
            let id = name.to_str().and_then(|n| n.strip_suffix(".git"));
            let Some(id) = id.and_then(|n| Uuid::try_parse(n).ok()) else {
                continue;
            };
            let _lock = self.lock(id)?;
            self.ok(&self.repository(id), &["worktree", "prune"], None)?;
        }
        Ok(())
    }

    /// Removes the worktree at `path`, then lets git pack and prune the
    /// shared repository.
    pub fn discard(&self, repository: Uuid, path: &Path) -> Result<()> {
        let _lock = self.lock(repository)?;
        let repo = self.repository(repository);
        self.remove_worktree(&repo, path)?;
        self.ok(&repo, &["gc", "--auto", "--quiet"], None)?;
        Ok(())
    }

    fn remove_worktree(&self, repo: &Path, path: &Path) -> Result<()> {
        if path.exists() {
            let target = path.to_str().context("worktree path UTF-8")?;
            let remove = ["worktree", "remove", "--force", "--force", target];
            if !self.run(repo, &remove, None)?.ok {
                std::fs::remove_dir_all(path)?;
            }
        }
        self.ok(repo, &["worktree", "prune"], None)?;
        Ok(())
    }

    fn lock_path(&self, id: Uuid) -> PathBuf {
        self.repositories.join(format!("{id}.lock"))
    }

    /// The repository's lock if nobody holds it now.
    fn try_lock(&self, id: Uuid) -> Result<Option<std::fs::File>> {
        std::fs::create_dir_all(&self.repositories)?;
        let file = std::fs::File::create(self.lock_path(id))?;
        Ok(file.try_lock_exclusive().is_ok().then_some(file))
    }

    fn lock(&self, id: Uuid) -> Result<std::fs::File> {
        std::fs::create_dir_all(&self.repositories)?;
        let path = self.lock_path(id);
        let file = std::fs::File::create(&path)?;
        if file.try_lock_exclusive().is_err() {
            // A seed holding the lock stops its fetch while someone waits.
            let _waiter = seed::Waiter::new(&path);
            file.lock_exclusive()?;
        }
        Ok(file)
    }

    fn ok(&self, dir: &Path, args: &[&str], via: Option<Via>) -> Result<String> {
        self.ok_as(dir, args, via, None)
    }

    fn ok_with_index(
        &self,
        dir: &Path,
        args: &[&str],
        via: Option<Via>,
        index_override: Option<&Path>,
    ) -> Result<String> {
        let out = self.run_as_with_index(dir, args, via, None, index_override)?;
        if !out.ok {
            return Err(anyhow::anyhow!(failure(args[0], &out, via)));
        }
        Ok(out.stdout.trim().to_owned())
    }

    fn ok_as(
        &self,
        dir: &Path,
        args: &[&str],
        via: Option<Via>,
        author: Option<(&str, &str)>,
    ) -> Result<String> {
        let out = self.run_as(dir, args, via, author)?;
        if !out.ok {
            return Err(anyhow::anyhow!(failure(args[0], &out, via)));
        }
        Ok(out.stdout.trim().to_owned())
    }

    /// Runs the node's git with no inherited configuration, prompts or hooks,
    /// killed with its process group after the command timeout.
    fn run(&self, dir: &Path, args: &[&str], via: Option<Via>) -> Result<Output> {
        self.run_as(dir, args, via, None)
    }

    fn run_as(
        &self,
        dir: &Path,
        args: &[&str],
        via: Option<Via>,
        author: Option<(&str, &str)>,
    ) -> Result<Output> {
        self.run_as_with_index(dir, args, via, author, None)
    }

    fn run_as_with_index(
        &self,
        dir: &Path,
        args: &[&str],
        via: Option<Via>,
        author: Option<(&str, &str)>,
        index_override: Option<&Path>,
    ) -> Result<Output> {
        self.exec(
            self.command_with_index(dir, args, via, author, index_override),
            None,
        )
    }

    pub(crate) fn run_with_stdin(&self, dir: &Path, args: &[&str], stdin: &[u8]) -> Result<Output> {
        use std::io::{Seek as _, Write as _};
        let mut input = tempfile::tempfile()?;
        input.write_all(stdin)?;
        input.rewind()?;
        let mut command = self.command(dir, args, None, None);
        command.stdin(input);
        self.exec(command, None)
    }

    fn command(
        &self,
        dir: &Path,
        args: &[&str],
        via: Option<Via>,
        author: Option<(&str, &str)>,
    ) -> Command {
        self.command_with_index(dir, args, via, author, None)
    }

    fn command_with_index(
        &self,
        dir: &Path,
        args: &[&str],
        via: Option<Via>,
        author: Option<(&str, &str)>,
        index_override: Option<&Path>,
    ) -> Command {
        let mut command = Command::new(&self.git);
        command.arg("-C").arg(dir);
        for setting in [
            "credential.helper=",
            "core.hooksPath=/dev/null",
            "http.followRedirects=false",
            "protocol.allow=never",
            "protocol.http.allow=always",
            "protocol.https.allow=always",
            "commit.gpgSign=false",
            "gc.autoDetach=false",
            "lfs.locksverify=false",
            "lfs.url=",
            "lfs.fetchexclude=*",
            "lfs.standalonetransferagent=",
            "lfs.concurrenttransfers=0",
            "filter.lfs.required=true",
            "filter.lfs.clean=git-lfs clean -- %f",
            "filter.lfs.smudge=git-lfs smudge --skip -- %f",
            "filter.lfs.process=git-lfs filter-process --skip",
        ] {
            command.args(["-c", setting]);
        }
        if self
            .trusted_path()
            .split(':')
            .all(|dir| !Path::new(dir).join("git-lfs").is_file())
        {
            command.args([
                "-c",
                &format!(
                    "filter.lfs.process=echo '{}' >&2; exit 1",
                    lfs::MISSING_CLIENT
                ),
            ]);
        }
        if let Some(endpoint) = via.and_then(|v| v.promisor.map(|e| (v.remote, e))) {
            let (remote, endpoint) = endpoint;
            command
                .arg("-c")
                .arg(format!("remote.{PROMISOR}.url={}", remote.url(endpoint)))
                .args(["-c", &format!("remote.{PROMISOR}.promisor=true")])
                .args([
                    "-c",
                    &format!("remote.{PROMISOR}.partialclonefilter=blob:none"),
                ]);
        }
        let (name, email) = &self.identity;
        let (author_name, author_email) = author.unwrap_or((name, email));
        command
            .args(args)
            .env_clear()
            .env("PATH", self.trusted_path())
            .env("NETRC", "/dev/null")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .env("GIT_LFS_SKIP_PUSH", "1")
            .env("LC_ALL", "C")
            .env("HOME", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", author_name)
            .env("GIT_AUTHOR_EMAIL", author_email)
            .env("GIT_COMMITTER_NAME", name)
            .env("GIT_COMMITTER_EMAIL", email)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        if let Some(via) = via {
            via.remote.apply(&mut command, via.scope);
        }
        if let Some(index) = index_override {
            command.env("GIT_INDEX_FILE", index);
        }
        command
    }

    /// Runs `command`, killed with its process group after the command
    /// timeout, or, under `watch`, only once nothing arrived for its window.
    fn exec(&self, mut command: Command, mut watch: Option<&mut seed::Watch>) -> Result<Output> {
        let mut child = command.spawn().context("git could not start")?;
        let err = seed::Pipe::default();
        // stdout is data (tree listings, object ids): read all of it. Only stderr, git's
        // progress, is cut to its tail; a cut listing failed as "invalid candidate Git tree".
        let mut out = child.stdout.take().context("git stdout")?;
        let stdout = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = std::io::Read::read_to_end(&mut out, &mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        });
        let stderr = err.drain(child.stderr.take().context("git stderr")?);
        let started = self.clock.now();
        let arrived = |w: &seed::Watch| err.bytes().wrapping_add(seed::stored(&w.repo));
        let mut stall = (watch.as_deref()).map(|w| seed::Stall::new(w.window, started, arrived(w)));
        let (mut killed, mut interrupted) = (None, false);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            let now = self.clock.now();
            interrupted = watch.as_ref().is_some_and(|w| (w.interrupt)());
            let quiet = match (&mut watch, &mut stall) {
                _ if interrupted => Some("interrupted".to_owned()),
                (Some(w), Some(stall)) => fetch_stop_reason(w, stall, &err, now),
                _ => (now.saturating_sub(started) >= self.limits.command_timeout)
                    .then(|| "killed after the git command timeout".to_owned()),
            };
            if let Some(why) = quiet {
                // SAFETY: the unreaped child still owns its process group.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                child.wait()?;
                killed = Some(why);
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let (stdout, mut stderr) = (
            stdout.join().unwrap_or_default(),
            stderr.join().unwrap_or_default(),
        );
        if let Some(why) = killed {
            stderr.push('\n');
            stderr.push_str(&why);
        }
        Ok(Output {
            ok: status.is_some_and(|s| s.success()),
            code: status.and_then(|s| s.code()),
            stdout,
            stderr,
            interrupted,
        })
    }
}

fn fetch_stop_reason(
    watch: &mut seed::Watch<'_>,
    stall: &mut seed::Stall,
    stderr: &seed::Pipe,
    now: Duration,
) -> Option<String> {
    let total = stderr.bytes().wrapping_add(seed::stored(&watch.repo));
    let progress = match stall.observe(now, total) {
        Ok(progress) => progress,
        Err(quiet) => {
            return Some(format!(
                "killed after {}s without fetch progress",
                quiet.as_secs()
            ));
        }
    };
    if let (true, Some(report)) = (progress, watch.report.as_mut()) {
        report(seed::stored(&watch.repo), &stderr.last_line());
    }
    None
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;
