//! Continuation of an admitted native successor at the launch boundary
//! (aq-server `protocol/worker-lifecycle/v1`, "Discover an admitted successor
//! before attachment"). After the native grant, the worker looks up the
//! continuation AQ handed to this exact successor Binding and offer digest.
//! A `null` answer is an ordinary launch. Otherwise the worker attaches, and
//! [`ContinuationBootstrap`] hydrates the retained source and checkpoint and
//! journals the attachment before the session starts. Any refusal on this
//! path refuses the launch: it never falls back to a fresh session. An
//! executor that cannot continue a retained session runs [`refuse_continuation`]
//! instead: the same lookup, and a non-null answer refuses before attachment.
use super::continuation::{BOOTSTRAP_FILE, ContinuationBootstrap, SessionLauncher, Woken};
use super::http::LifecycleClient;
use super::{CentralRetention, CredentialLayout};
use anyhow::{Context, Result, bail, ensure};
use aq_lifecycle_protocol::{Binding, Digest, Packet};
use aq_sandbox_archive::tar::{TreeEntry, spool};
use aq_sandbox_archive::workspace::{collect_streamed, sync_tree};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

/// The node-owned continuation layout under one successor's state directory.
pub fn layout(dir: &Path) -> CredentialLayout {
    CredentialLayout::new(dir.join("runner"), dir.join("work"))
}

/// The continuation AQ handed this exact successor Binding and offer digest.
/// `Ok(None)` is an ordinary admitted launch.
pub async fn lookup(
    client: &LifecycleClient,
    successor: &Binding,
    fresh_offer_digest: &Digest,
) -> Result<Option<Uuid>> {
    client
        .lookup(successor, fresh_offer_digest)
        .await
        .context("successor continuation lookup failed; launch refused")
}

/// Look up, then attach. `Ok(None)` is an ordinary admitted launch.
pub async fn discover(
    client: &LifecycleClient,
    successor: &Binding,
    fresh_offer_digest: &Digest,
) -> Result<Option<Packet>> {
    let Some(continuation_id) = lookup(client, successor, fresh_offer_digest).await? else {
        return Ok(None);
    };
    let packet = client
        .attach(continuation_id, successor, fresh_offer_digest)
        .await
        .with_context(|| {
            format!("continuation {continuation_id} attachment failed; launch refused")
        })?;
    Ok(Some(packet))
}

/// The native executor starts the session itself right after the bootstrap
/// returns. This launcher marks that boundary once the hydrated workspace and
/// the bootstrap instructions exist; the grant's own launch issues fresh
/// credentials.
pub struct LaunchBoundary;
impl SessionLauncher for LaunchBoundary {
    fn launch(
        &mut self,
        _successor: &Binding,
        layout: &CredentialLayout,
        bootstrap: &Path,
    ) -> Result<()> {
        ensure!(
            bootstrap.is_file() && layout.workspace().is_dir(),
            "continuation hydration did not precede the launch boundary"
        );
        Ok(())
    }
}

/// Discovery and continuation bootstrap for one admitted native grant, before
/// its launch. `retention` is built on the blocking lane, so it may own a
/// runtime. `Ok(None)`: no continuation, the launch proceeds unchanged.
pub async fn before_launch<R, F>(
    client: &LifecycleClient,
    successor: &Binding,
    fresh_offer_digest: &Digest,
    dir: PathBuf,
    retention: F,
) -> Result<Option<Woken>>
where
    R: CentralRetention,
    F: FnOnce() -> Result<R> + Send + 'static,
{
    let Some(packet) = discover(client, successor, fresh_offer_digest).await? else {
        return Ok(None);
    };
    let successor = successor.clone();
    let woken = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)?;
        let retention = retention()?;
        ContinuationBootstrap::new(&dir, successor, layout(&dir)).wake(
            &packet,
            &retention,
            &mut LaunchBoundary,
        )
    })
    .await?
    .context("continuation bootstrap failed; launch refused")?;
    Ok(Some(woken))
}

/// The bootstrap instructions' directory in the installed workspace. Inside
/// the docker-local sandbox the workspace is `/aq/work`, so the session finds
/// them at `/aq/work/aq-continuation/bootstrap.json`: [`BOOTSTRAP_FILE`]
/// relative to the work root, as in the hydrated layout.
const BOOTSTRAP_DIR: &str = "aq-continuation";

/// Install a woken successor's hydrated retained source (`layout(dir)`) into
/// the attempt's prepared worktree, the one the launch uploads to its sandbox,
/// before the launch boundary. The tree is changed in place (its directory
/// identity and Git metadata stay), through the same tree application the
/// copy-back uses: retained files replace the fresh checkout's, files the
/// retained source lacks are removed, and the bootstrap instructions land at
/// [`BOOTSTRAP_FILE`] in the workspace. HEAD and the checkout's branch are not
/// moved: retained Git metadata, when the source holds any, must name exactly
/// the checkout's HEAD, so the retained work stays uncommitted on the granted
/// head. Any refusal comes before the first write; any mismatch afterwards
/// refuses too. A refusal refuses the launch, never a fresh-source launch.
pub fn install(dir: &Path, worktree: &Path, git: &Path) -> Result<()> {
    let layout = layout(dir);
    let hydrated = layout.workspace();
    ensure!(
        hydrated.is_dir(),
        "hydrated retained source absent; launch refused"
    );
    let bootstrap = std::fs::read(layout.work_root.join(BOOTSTRAP_FILE))
        .context("hydrated bootstrap instructions absent; launch refused")?;
    let head = checkout_head(git, worktree)?;
    if let Some(retained) = retained_head(git, &hydrated)? {
        ensure!(
            retained == head,
            "retained commit {retained} is not the granted checkout head {head}; launch refused"
        );
    }
    let entries: Vec<TreeEntry> = collect_streamed(&hydrated)?
        .into_iter()
        .filter(|entry| !reserved(entry.path()))
        .collect();
    // The copy-back's path checks refuse before its first write.
    sync_tree(worktree, &entries).context("retained source not installed; launch refused")?;
    let target = worktree.join(BOOTSTRAP_FILE);
    std::fs::create_dir_all(target.parent().context("bootstrap directory")?)?;
    crate::guardian::durable_replace(&target, &bootstrap)?;
    ensure!(
        checkout_head(git, worktree)? == head,
        "checkout HEAD moved while installing retained source; launch refused"
    );
    ensure!(
        tree(&hydrated)? == tree(worktree)?,
        "installed workspace differs from the hydrated retained source; launch refused"
    );
    Ok(())
}

/// The worker-owned bootstrap path and the retained source's own earlier one.
fn reserved(path: &str) -> bool {
    path.strip_prefix(BOOTSTRAP_DIR)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[derive(PartialEq, Eq, Debug)]
enum Node {
    Dir,
    File { mode: u32, digest: Option<[u8; 32]> },
    Link(String),
}

/// A workspace without its root `.git` and the bootstrap directory, as the
/// copy-back installs it (files at least owner read-write).
fn tree(root: &Path) -> Result<BTreeMap<String, Node>> {
    Ok(collect_streamed(root)?
        .into_iter()
        .filter(|entry| !reserved(entry.path()))
        .map(|entry| {
            let node = match &entry {
                TreeEntry::Dir { .. } => Node::Dir,
                TreeEntry::File { mode, .. } | TreeEntry::SpoolFile { mode, .. } => Node::File {
                    mode: mode | 0o600,
                    digest: spool::file_digest(&entry),
                },
                TreeEntry::Symlink { target, .. } => Node::Link(target.clone()),
            };
            (entry.path().to_owned(), node)
        })
        .collect())
}

fn git_command(git: &Path) -> Command {
    let mut command = Command::new(git);
    command
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1");
    command
}

fn head_of(mut command: Command, what: &str) -> Result<String> {
    let out = command
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .output()
        .with_context(|| format!("{what}: git unavailable; launch refused"))?;
    ensure!(
        out.status.success(),
        "{what} has no readable HEAD commit; launch refused"
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

/// HEAD of the prepared checkout, which must be a Git worktree itself.
fn checkout_head(git: &Path, worktree: &Path) -> Result<String> {
    ensure!(
        std::fs::symlink_metadata(worktree.join(".git")).is_ok(),
        "prepared workspace is not a Git checkout; launch refused"
    );
    let mut command = git_command(git);
    command.arg("-C").arg(worktree);
    head_of(command, "prepared checkout")
}

/// HEAD the retained source's own Git directory names, if it holds one.
fn retained_head(git: &Path, hydrated: &Path) -> Result<Option<String>> {
    let metadata = hydrated.join(".git");
    let kind = match std::fs::symlink_metadata(&metadata) {
        Ok(meta) => meta.file_type(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !kind.is_dir() {
        bail!("retained Git metadata is not a repository directory; launch refused");
    }
    let mut command = git_command(git);
    command.arg("--git-dir").arg(&metadata);
    head_of(command, "retained source").map(Some)
}

/// An admitted successor granted to an executor that cannot continue its
/// retained session. The launch is refused before attachment, so the
/// continuation stays unattached and AQ can place the successor elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuationUnsupported {
    pub continuation_id: Uuid,
    pub successor_attempt_id: Uuid,
    pub executor: &'static str,
}
impl std::fmt::Display for ContinuationUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "native successor attempt {} has continuation {}, which the {} executor cannot \
             continue; launch refused before attachment",
            self.successor_attempt_id, self.continuation_id, self.executor
        )
    }
}
impl std::error::Error for ContinuationUnsupported {}

/// Discovery for an executor without continuation support, before its launch.
/// `Ok(())`: no continuation, the launch proceeds unchanged. A continuation is
/// refused with [`ContinuationUnsupported`] and never attached.
pub async fn refuse_continuation(
    client: &LifecycleClient,
    successor: &Binding,
    fresh_offer_digest: &Digest,
    executor: &'static str,
) -> Result<()> {
    match lookup(client, successor, fresh_offer_digest).await? {
        None => Ok(()),
        Some(continuation_id) => Err(ContinuationUnsupported {
            continuation_id,
            successor_attempt_id: successor.attempt_id,
            executor,
        }
        .into()),
    }
}
