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
//!
//! After the launch, [`forward_acknowledgment`] opens the operations gate: the
//! successor agent acknowledges AQ directly, the worker reads AQ's receipt for
//! that acknowledgment ("Read the agent acknowledgment receipt") and forwards
//! it unchanged in the exact BootstrapAck on `/packets`.
use super::continuation::{
    AckProgress, BOOTSTRAP_FILE, ContinuationBootstrap, OperationsGate, SessionLauncher, Woken,
};
use super::http::{HttpLifecycleApi, LifecycleClient, LifecycleStatus, LifecycleUnconfirmed};
use super::{CentralRetention, CredentialLayout};
use anyhow::{Context, Result, bail, ensure};
use aq_lifecycle_protocol::{ArtifactRef, Binding, BootstrapAck, ContinuationRef, Digest, Packet};
use aq_sandbox_archive::tar::{TreeEntry, spool};
use aq_sandbox_archive::workspace::{collect_streamed, sync_tree};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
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

/// How often the worker reads AQ's agent acknowledgment receipt while it is
/// still `null`, and retries an unconfirmed BootstrapAck.
pub const ACKNOWLEDGMENT_POLL: Duration = Duration::from_secs(5);

/// After a launch whose [`before_launch`] returned [`Woken`]: forward AQ's
/// agent acknowledgment receipt as the BootstrapAck and open the operations
/// gate. `Ok(None)`: no continuation is journaled in `dir` (an ordinary
/// launch), nothing is read or sent.
pub async fn forward_acknowledgment(
    client: &LifecycleClient,
    successor: &Binding,
    dir: PathBuf,
) -> Result<Option<OperationsGate>> {
    forward_acknowledgment_every(client, successor, dir, ACKNOWLEDGMENT_POLL).await
}

/// [`forward_acknowledgment`] with an explicit poll period. It resumes from
/// the continuation journal: a recorded BootstrapAck answers `Open` at once,
/// and a journaled one is resent exactly (same message id and receipt) with no
/// new read, so a worker restart never sends a second, different ack.
/// Otherwise it reads the receipt for the journaled attachment's continuation
/// and `successor` until AQ has one. An unconfirmed exchange or a 5xx is
/// retried; AQ's refusal (a stale or foreign continuation or binding, or a
/// BootstrapAck AQ does not record) ends it with the gate still closed.
pub async fn forward_acknowledgment_every(
    client: &LifecycleClient,
    successor: &Binding,
    dir: PathBuf,
    period: Duration,
) -> Result<Option<OperationsGate>> {
    let boot = ContinuationBootstrap::new(&dir, successor.clone(), layout(&dir));
    let ack = match boot.progress()? {
        AckProgress::Absent => return Ok(None),
        AckProgress::Open => return Ok(Some(OperationsGate::Open)),
        AckProgress::Journaled(ack) => *ack,
        AckProgress::AwaitingReceipt(continuation) => {
            let receipt = read_receipt(client, &continuation, successor, period).await?;
            boot.bootstrap_ack(receipt)?
        }
    };
    send_ack(client, successor, dir, ack, period)
        .await
        .map(Some)
}

fn every(period: Duration) -> tokio::time::Interval {
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick
}

/// An exchange AQ may not have seen, or a server fault: try again.
fn transient(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<LifecycleUnconfirmed>()
            || cause
                .downcast_ref::<LifecycleStatus>()
                .is_some_and(|status| status.0.is_server_error())
    })
}

async fn read_receipt(
    client: &LifecycleClient,
    continuation: &ContinuationRef,
    successor: &Binding,
    period: Duration,
) -> Result<ArtifactRef> {
    let mut tick = every(period);
    loop {
        tick.tick().await;
        match client.acknowledgment(continuation, successor).await {
            Ok(Some(receipt)) => return Ok(receipt),
            Ok(None) => {}
            Err(error) if transient(&error) => {
                tracing::debug!(attempt_id = %successor.attempt_id, "agent acknowledgment receipt read: {error:#}");
            }
            Err(error) => {
                return Err(error.context(
                    "agent acknowledgment receipt refused; continuation operations stay closed",
                ));
            }
        }
    }
}

async fn send_ack(
    client: &LifecycleClient,
    successor: &Binding,
    dir: PathBuf,
    ack: BootstrapAck,
    period: Duration,
) -> Result<OperationsGate> {
    let attempt_id = successor.attempt_id;
    let mut tick = every(period);
    loop {
        tick.tick().await;
        let (client, successor, dir, ack) =
            (client.clone(), successor.clone(), dir.clone(), ack.clone());
        let sent = tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let mut aq = HttpLifecycleApi::with_runtime(client, Arc::new(runtime));
            ContinuationBootstrap::new(&dir, successor, layout(&dir)).acknowledge(&ack, &mut aq)
        })
        .await?;
        match sent {
            Ok(gate) => return Ok(gate),
            Err(error) if transient(&error) => {
                tracing::debug!(%attempt_id, "bootstrap acknowledgment unconfirmed: {error:#}");
            }
            Err(error) => {
                return Err(error.context(
                    "bootstrap acknowledgment not recorded; continuation operations stay closed",
                ));
            }
        }
    }
}

/// The bootstrap instructions' directory in the hydrated layout, relative to
/// its work root ([`BOOTSTRAP_FILE`]). Never written into the installed
/// workspace: a retained source's own earlier copy is dropped on install.
const BOOTSTRAP_DIR: &str = "aq-continuation";

/// Where a docker-local successor session reads its bootstrap instructions:
/// under the launch inputs (`/aq/in`), outside the `/aq/work` tree that the
/// copy-back, the commits endpoint and the final result capture take, so the
/// worker-to-session control data never reaches the task branch.
pub const SANDBOX_BOOTSTRAP_FILE: &str = "/aq/in/continuation/bootstrap.json";
/// [`SANDBOX_BOOTSTRAP_FILE`]'s directory and file relative to `/aq/in`.
const INPUT_BOOTSTRAP_DIR: &str = "continuation";
const INPUT_BOOTSTRAP_FILE: &str = "continuation/bootstrap.json";

/// The node-side bootstrap instructions of `attempt` when it launches as an
/// installed successor: a worker-owned sibling of the prepared checkout (like
/// its checkpoint directory), never inside the Git worktree. The pane driver
/// uploads it to [`SANDBOX_BOOTSTRAP_FILE`].
pub fn bootstrap_input(workspace: &Path, attempt: Uuid) -> PathBuf {
    workspace
        .with_extension(format!("aq-continuation-{attempt}"))
        .join("bootstrap.json")
}

/// The `/aq/in` entries for `attempt`'s bootstrap instructions, when
/// [`install`] placed them; none for an ordinary launch.
pub fn bootstrap_input_entries(workspace: &Path, attempt: Uuid) -> Result<Vec<TreeEntry>> {
    let data = match std::fs::read(bootstrap_input(workspace, attempt)) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("successor bootstrap instructions unreadable"),
    };
    Ok(vec![
        TreeEntry::Dir {
            path: INPUT_BOOTSTRAP_DIR.into(),
            mode: 0o700,
        },
        TreeEntry::File {
            path: INPUT_BOOTSTRAP_FILE.into(),
            mode: 0o600,
            data,
        },
    ])
}

/// Install a woken successor's hydrated retained source (`layout(dir)`) into
/// the attempt's prepared worktree, the one the launch uploads to its sandbox,
/// before the launch boundary. The tree is changed in place (its directory
/// identity and Git metadata stay), through the same tree application the
/// copy-back uses: retained files replace the fresh checkout's and files the
/// retained source lacks are removed. The bootstrap instructions go to
/// [`bootstrap_input`] beside the worktree, never into it, so no commit of
/// the workspace can carry them. HEAD and the checkout's branch are not moved:
/// retained Git metadata, when the source holds any, must name exactly the
/// checkout's HEAD, so the retained work stays uncommitted on the granted
/// head. Any refusal comes before the first write; any mismatch afterwards
/// refuses too. A refusal refuses the launch, never a fresh-source launch.
pub fn install(dir: &Path, worktree: &Path, attempt: Uuid, git: &Path) -> Result<()> {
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
    ensure!(
        checkout_head(git, worktree)? == head,
        "checkout HEAD moved while installing retained source; launch refused"
    );
    // Apart from the bootstrap instructions (outside it), the installed tree
    // is exactly the hydrated one: no bootstrap directory in the worktree.
    ensure!(
        tree(&hydrated, true)? == tree(worktree, false)?,
        "installed workspace differs from the hydrated retained source; launch refused"
    );
    // Last, so a refused install leaves no instructions for the driver.
    let target = bootstrap_input(worktree, attempt);
    std::fs::create_dir_all(target.parent().context("bootstrap directory")?)?;
    crate::guardian::durable_replace(&target, &bootstrap)?;
    Ok(())
}

/// The hydrated layout's bootstrap directory, which a retained source may
/// also hold from an earlier install inside the workspace: never installed.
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

/// A workspace without its root `.git` (and, with `skip_reserved`, without
/// the bootstrap directory), as the copy-back installs it (files at least
/// owner read-write).
fn tree(root: &Path, skip_reserved: bool) -> Result<BTreeMap<String, Node>> {
    Ok(collect_streamed(root)?
        .into_iter()
        .filter(|entry| !(skip_reserved && reserved(entry.path())))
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
