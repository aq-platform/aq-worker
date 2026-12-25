//! The per-attempt agent channel (spec 0006 §5.1, docker-local placement).
//!
//! The node creates `<channel root>/<attempt>/aq.sock` and the sandbox driver
//! bind-mounts the directory (never the socket file) at `/aq/channel`. For
//! each connection the channel applies the B6b framing rules, refuses paths
//! outside the agent prefixes with `channel_refused`, removes any caller
//! `Authorization` and `cf-access-*` headers, injects the attempt credential
//! (and Access headers when configured) and forwards to the fixed origin.
//!
//! Lifetime (0006 §5.4): the credential is issued before the socket exists,
//! so a channel that opens is usable; it rotates before expiry and never past
//! `not_after_ms`; it closes on [`AgentChannel::close`], at `not_after_ms`, on
//! a terminal issuance refusal and when the server answers `session_revoked`.
//! A 401 `unauthorized` or `session_expired` makes the node re-issue at once
//! (at most once per credential version, spaced by the retry interval): the
//! server's revocation and closure paths drop the verifier and answer
//! `unauthorized`, and that issuance answers `session_revoked`, which closes.
//! Closing removes the socket directory, so later calls fail at connect
//! (`channel_closed` in the CLI). Logs carry method, path, status and
//! duration, never headers or bodies.
use crate::{
    Accept, AccessHeaders, AttemptIdentity, CredentialIssuer, IssueError, Issued, NodeIssuer,
    SOCKET_NAME, UNAVAILABLE,
    forward::{Credentials, Failure, Forwarder, Origins, Rules, Seen, Taken, Upstream},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use std::{
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
    sync::{Notify, watch},
    task::JoinHandle,
};
use uuid::Uuid;
use zeroize::Zeroizing;

/// Upper bound on one forwarded exchange; `question wait` style reads are
/// bounded by the server well inside it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
/// How long in-flight calls may finish after a close.
const CLOSE_GRACE: Duration = Duration::from_secs(1);
/// Retry spacing after an unavailable rotation, and the first spacing of
/// the re-issuance an upstream 401 asks for.
const RETRY: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(5)
};
/// 401-driven re-issues back off exponentially from [`RETRY`] up to this
/// multiple of it (320 s in production), until a scheduled rotation.
const STALE_BACKOFF_MAX: u32 = 64;

/// The newest credential version an upstream 401 was answered for. Versions
/// only grow, so a late 401 for an older version never hides a newer one.
#[derive(Default)]
pub(crate) struct StaleSignal {
    version: AtomicU64,
    notify: Notify,
}
impl StaleSignal {
    pub(crate) fn raise(&self, version: u64) {
        self.version.fetch_max(version, Ordering::SeqCst);
        self.notify.notify_one();
    }
    /// Whether a 401 has been answered for `held`, the version held now.
    pub(crate) fn raised_for(&self, held: u64) -> bool {
        self.version.load(Ordering::SeqCst) == held
    }
}

pub struct ChannelConfig {
    pub attempt_id: Uuid,
    /// The attempt's own directory, `<channel root>/<attempt>`. Its parent
    /// must exist; it is created (mode 0711) or reused after a node restart.
    pub directory: PathBuf,
    /// The node's configured aq-server origin.
    pub origin: String,
    /// Access headers for a production upstream; never for the local server.
    pub access: Option<AccessHeaders>,
    /// Unix ms: the earlier of the grant expiry and the hard deadline. No
    /// credential is used past it.
    pub not_after_ms: u64,
}

struct Credential {
    token: Zeroizing<String>,
    version: u64,
    issued_at_ms: u64,
    expires_at_ms: u64,
}

struct Shared {
    attempt_id: Uuid,
    upstream: Upstream,
    access: Option<AccessHeaders>,
    credential: RwLock<Credential>,
    closed: watch::Sender<bool>,
    /// Closed by the drop of a channel that keeps its directory: the serving task leaves it.
    detached: std::sync::atomic::AtomicBool,
    /// An upstream 401 for a credential version: re-issue now if that is
    /// still the held version (bounded).
    stale: StaleSignal,
    not_after_ms: u64,
    suspension: std::sync::OnceLock<Arc<dyn crate::SuspensionEndpoint>>,
    exchanges: tokio::sync::RwLock<()>,
    #[cfg(feature = "environment-try")]
    checkpoint: RwLock<Option<(crate::Checkpoint, bool)>>,
    #[cfg(feature = "environment-try")]
    fetch: RwLock<Option<crate::Fetch>>,
    #[cfg(feature = "environment-try")]
    checkpointing: Arc<tokio::sync::Mutex<()>>,
}
impl Credentials for Shared {
    fn suspension(&self) -> Option<crate::forward::Suspension<'_>> {
        Some(crate::forward::Suspension {
            endpoint: self.suspension.get()?.clone(),
            exchanges: &self.exchanges,
            closed: &self.closed,
            #[cfg(feature = "environment-try")]
            checkpointing: &self.checkpointing,
        })
    }
    fn take(&self) -> Option<Taken> {
        let credential = self.credential.read().ok()?;
        let bearer = Zeroizing::new(format!("Bearer {}", credential.token.as_str()));
        let mut value = HeaderValue::from_str(&bearer).ok()?;
        value.set_sensitive(true);
        let mut taken = Taken {
            headers: vec![(AUTHORIZATION, value)],
            protected: vec![Zeroizing::new(credential.token.as_bytes().to_vec())],
            version: Some(credential.version),
        };
        if let Some(access) = &self.access {
            taken.headers.extend(access.headers().ok()?);
            let values = access.values().map(|v| Zeroizing::new(v.to_vec()));
            taken.protected.extend(values);
        }
        Some(taken)
    }
    fn version(&self) -> Option<u64> {
        self.credential.read().ok().map(|c| c.version)
    }
    /// Bounded by the request timeout, so it fails as `checkpoint_push_failed`
    /// before the exchange itself times out.
    #[cfg(feature = "environment-try")]
    fn checkpoint(&self, record: Option<crate::CommitRecord>) -> Option<crate::CheckpointFuture> {
        let (push, record_only) = self.checkpoint.read().ok()?.clone()?;
        if record_only && record.as_ref().is_none_or(|r| r.merge.is_some()) {
            return None;
        }
        let Ok(guard) = self.checkpointing.clone().try_lock_owned() else {
            return Some(Box::pin(async { Err(crate::CheckpointError::Busy) }));
        };
        Some(Box::pin(async move {
            let late = Err(crate::CheckpointError::PushFailed);
            let pushed = push(crate::CheckpointGuard(guard), record);
            tokio::time::timeout(REQUEST_TIMEOUT, pushed)
                .await
                .unwrap_or(late)
        }))
    }
    /// Shares the checkpoint's one-at-a-time guard: a fetch never runs beside
    /// a snapshot or record of the same attempt.
    #[cfg(feature = "environment-try")]
    fn fetch(&self, reference: String) -> Option<crate::CheckpointFuture> {
        let fetch = self.fetch.read().ok()?.clone()?;
        let Ok(guard) = self.checkpointing.clone().try_lock_owned() else {
            return Some(Box::pin(async { Err(crate::CheckpointError::Busy) }));
        };
        Some(Box::pin(async move {
            let late = Err(crate::CheckpointError::PushFailed);
            let fetched = fetch(crate::CheckpointGuard(guard), reference);
            tokio::time::timeout(REQUEST_TIMEOUT, fetched)
                .await
                .unwrap_or(late)
        }))
    }
}
impl Shared {
    fn close(&self, why: &'static str) {
        if !self.closed.send_replace(true) {
            tracing::info!(target: "aq_agent_channel", attempt_id = %self.attempt_id, reason = why, "agent channel closed");
        }
    }
}

struct Socket(UnixListener);
impl Accept for Socket {
    type Stream = UnixStream;
    async fn accept(&mut self) -> std::io::Result<Option<UnixStream>> {
        Ok(Some(self.0.accept().await?.0))
    }
}

pub struct AgentChannel {
    shared: Arc<Shared>,
    directory: PathBuf,
    serve: Option<JoinHandle<()>>,
    rotate: Option<JoinHandle<()>>,
    _lock: std::fs::File,
    /// Set by [`AgentChannel::keep_directory`]: the directory outlives this channel.
    keep: bool,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn accepted(issued: &Issued, held: u64, now: u64) -> bool {
    issued.valid_shape() && issued.version > held && issued.expires_at_ms > now
}

pub(crate) fn open_dir(directory: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory)
}

/// Exclusive, non-blocking `flock` on the directory: held for the channel's
/// life, it marks the directory live; it is released when the node dies.
fn try_lock(dir: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Create (0711) or reuse the attempt directory, lock it, then bind
/// `aq.sock` in it through the directory's descriptor
/// (`/proc/self/fd/N/aq.sock`), so a long node state path never meets the
/// 108-byte `sun_path` bound and the bind cannot follow a swapped-in symlink.
///
/// [`sweep`] removes only a directory it holds locked, so it may remove one
/// this call has created but not yet locked. After locking, the directory
/// must still be the one named `directory`, or the claim starts over. A
/// sweep holds its lock only while it removes; a live channel holds it for
/// good, and then the claim fails. Returns the locked directory.
async fn claim(directory: &Path) -> Result<(UnixListener, std::fs::File)> {
    let euid = unsafe { libc::geteuid() };
    verify_channel_root(directory, euid)?;
    for _ in 0..50 {
        match std::fs::DirBuilder::new().mode(0o711).create(directory) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(error.into());
            }
            _ => {}
        }
        let dir = match open_dir(directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            other => other.context("channel directory is not the node's own directory")?,
        };
        if !try_lock(&dir) {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        if !is_at(directory, &dir) {
            continue; // swept between creation and lock
        }
        let listener = bind_socket(&dir, euid)?;
        return Ok((listener, dir));
    }
    bail!("another channel owns this attempt directory")
}

fn verify_channel_root(directory: &Path, euid: u32) -> Result<()> {
    let parent = directory.parent().context("channel directory parent")?;
    let meta = std::fs::symlink_metadata(parent).context("channel root absent")?;
    ensure!(
        meta.is_dir() && meta.uid() == euid && meta.mode() & 0o022 == 0,
        "channel root must be a directory owned by the node user and not group/world writable"
    );
    Ok(())
}

fn bind_socket(dir: &std::fs::File, euid: u32) -> Result<UnixListener> {
    use std::os::{fd::AsRawFd, unix::fs::FileTypeExt};
    let held = dir.metadata()?;
    ensure!(
        held.is_dir() && held.uid() == euid,
        "channel directory is not the node's own directory"
    );
    ensure!(
        unsafe { libc::fchmod(dir.as_raw_fd(), 0o711) } == 0,
        "channel directory mode"
    );
    let path = format!("/proc/self/fd/{}/{SOCKET_NAME}", dir.as_raw_fd());
    if let Ok(old) = std::fs::symlink_metadata(&path) {
        ensure!(
            old.file_type().is_socket(),
            "channel directory holds a non-socket aq.sock"
        );
        std::fs::remove_file(&path)?;
    }
    let listener = std::os::unix::net::UnixListener::bind(&path)?;
    // The sandbox's agent user is unmapped (rootless) or another uid: it
    // reaches the socket as "other". Only this attempt's mount exposes it.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
    listener.set_nonblocking(true)?;
    Ok(UnixListener::from_std(listener)?)
}

/// The node's own aq-server connection as its enrollment (`worker.toml`)
/// gives it: `server_url`, the node credential and the Cloudflare Access
/// service token. Issuance and every forwarded request use all three, so the
/// channel reaches exactly what the node itself reaches. Memory only.
#[derive(Clone)]
pub struct NodeLink {
    origin: String,
    node_credential: Zeroizing<String>,
    access: Option<AccessHeaders>,
}
impl std::fmt::Debug for NodeLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NodeLink {{ origin: {:?}, <redacted> }}", self.origin)
    }
}
impl NodeLink {
    pub fn new(
        server_url: &str,
        node_credential: &str,
        cf_client_id: Option<&str>,
        cf_client_secret: Option<&str>,
    ) -> Result<Self> {
        crate::node_origin(server_url)?;
        let access = match (cf_client_id, cf_client_secret) {
            (None, None) => None,
            (Some(id), Some(secret)) => Some(AccessHeaders::new(id.into(), secret.into())?),
            _ => bail!("incomplete machine authentication configuration"),
        };
        Ok(Self {
            origin: server_url.into(),
            node_credential: Zeroizing::new(node_credential.into()),
            access,
        })
    }
    /// The node's origin, credential and Access headers, for other node-authenticated calls.
    pub(crate) fn parts(&self) -> (&str, &str, Option<&AccessHeaders>) {
        (&self.origin, &self.node_credential, self.access.as_ref())
    }
    /// Issue the attempt's credential and open its channel in `directory`.
    pub async fn open(
        &self,
        attempt: AttemptIdentity,
        directory: PathBuf,
        not_after_ms: u64,
    ) -> Result<AgentChannel> {
        let issuer = NodeIssuer::new(
            &self.origin,
            &self.node_credential,
            self.access.clone(),
            attempt,
        )
        .map_err(|error| anyhow::anyhow!("{UNAVAILABLE}: {error:#}"))?;
        let config = ChannelConfig {
            attempt_id: attempt.attempt_id,
            directory,
            origin: self.origin.clone(),
            access: self.access.clone(),
            not_after_ms,
        };
        AgentChannel::open(config, Arc::new(issuer)).await
    }
}

impl AgentChannel {
    /// Issue the credential, then create the socket and start serving. Any
    /// failure is `agent_channel_unavailable`: the launch must not proceed.
    pub async fn open(config: ChannelConfig, issuer: Arc<dyn CredentialIssuer>) -> Result<Self> {
        Self::open_inner(config, issuer)
            .await
            .map_err(|error| anyhow::anyhow!("{UNAVAILABLE}: {error:#}"))
    }
    async fn open_inner(config: ChannelConfig, issuer: Arc<dyn CredentialIssuer>) -> Result<Self> {
        let upstream = Upstream::new(&config.origin, Origins::Node, REQUEST_TIMEOUT)?;
        let now = now_ms();
        ensure!(config.not_after_ms > now, "the attempt grant has ended");
        let issued = issuer.issue(0).await?;
        ensure!(
            accepted(&issued, 0, now),
            "issued credential shape, version or expiry refused"
        );
        let (listener, lock) = claim(&config.directory).await?;
        let shared = Arc::new(Shared {
            attempt_id: config.attempt_id,
            upstream,
            access: config.access,
            credential: RwLock::new(Credential {
                token: issued.token,
                version: issued.version,
                issued_at_ms: now,
                expires_at_ms: issued.expires_at_ms,
            }),
            closed: watch::channel(false).0,
            detached: false.into(),
            stale: StaleSignal::default(),
            not_after_ms: config.not_after_ms,
            suspension: Default::default(),
            exchanges: Default::default(),
            #[cfg(feature = "environment-try")]
            checkpoint: RwLock::new(None),
            #[cfg(feature = "environment-try")]
            fetch: RwLock::new(None),
            #[cfg(feature = "environment-try")]
            checkpointing: Arc::default(),
        });
        let (serving, ended) = (shared.clone(), shared.clone());
        let directory = config.directory.clone();
        let serve = tokio::spawn(async move {
            let closed = serving.closed.subscribe();
            crate::serve(
                Socket(listener),
                closed,
                crate::ServeLimits {
                    slots: 16,
                    grace: CLOSE_GRACE,
                },
                move |stream| handle(serving.clone(), stream),
            )
            .await;
            // However the channel closed, later calls fail at connect.
            if !ended.detached.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = remove(&directory);
            }
        });
        let rotate = tokio::spawn(rotate(shared.clone(), issuer));
        tracing::info!(target: "aq_agent_channel", attempt_id = %config.attempt_id, "agent channel open");
        Ok(Self {
            shared,
            directory: config.directory,
            serve: Some(serve),
            rotate: Some(rotate),
            _lock: lock,
            keep: false,
        })
    }
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn socket_path(&self) -> PathBuf {
        self.directory.join(SOCKET_NAME)
    }
    pub fn credential_version(&self) -> u64 {
        self.shared.credential.read().map_or(0, |c| c.version)
    }
    pub fn is_closed(&self) -> bool {
        *self.shared.closed.borrow()
    }
    pub fn set_suspension(&self, endpoint: Arc<dyn crate::SuspensionEndpoint>) -> Result<()> {
        self.shared
            .suspension
            .set(endpoint)
            .map_err(|_| anyhow::anyhow!("suspension endpoint already installed"))
    }
    /// Resolves once the channel has closed for any reason.
    pub fn closed(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut closed = self.shared.closed.subscribe();
        async move {
            let _ = closed.wait_for(|c| *c).await;
        }
    }
    /// Sets the attempt's `aq environment try` checkpoint (aq-server spec 0017
    /// §6.2). Without one, a try's `commit` is dropped before forwarding.
    #[cfg(feature = "environment-try")]
    pub fn set_checkpoint(&self, checkpoint: crate::Checkpoint) {
        self.set_snapshot(checkpoint, false);
    }
    /// Installs local commit recording without attesting an environment try.
    #[cfg(feature = "environment-try")]
    pub fn set_recorder(&self, checkpoint: crate::Checkpoint) {
        self.set_snapshot(checkpoint, true);
    }
    /// Installs the agent's branch fetch ([`crate::FETCH_PATH`]).
    #[cfg(feature = "environment-try")]
    pub fn set_fetcher(&self, fetch: crate::Fetch) {
        if let Ok(mut held) = self.shared.fetch.write() {
            *held = Some(fetch);
        }
    }
    #[cfg(feature = "environment-try")]
    fn set_snapshot(&self, checkpoint: crate::Checkpoint, record_only: bool) {
        if let Ok(mut held) = self.shared.checkpoint.write() {
            *held = Some((checkpoint, record_only));
        }
    }
    /// Stop accepting (cancel, closure, revocation). Never blocks.
    pub fn close(&self) {
        self.shared.close("stopped by the node");
    }
    /// Stops serving but leaves the socket directory, which the sandbox has mounted, for a
    /// later node process to open again in place (re-adoption of a running agent). Until
    /// then the agent's calls fail at connect.
    pub fn detach(mut self) {
        self.keep_directory();
    }
    /// Resolves once the serving task has ended, aborted or not.
    #[cfg(test)]
    pub(crate) fn serving(&self) -> impl std::future::Future<Output = ()> + use<> {
        let serve = self.serve.as_ref().unwrap().abort_handle();
        async move {
            while !serve.is_finished() {
                tokio::task::yield_now().await;
            }
        }
    }
    /// From now on dropping the channel detaches it; only [`AgentChannel::stop`] and its own
    /// closure remove the directory.
    pub fn keep_directory(&mut self) {
        self.keep = true;
    }
    /// Close, wait for the serving tasks and remove the socket directory.
    pub async fn stop(mut self) -> Result<()> {
        self.close();
        if let Some(rotate) = self.rotate.take() {
            rotate.abort();
        }
        if let Some(serve) = self.serve.take() {
            let _ = serve.await;
        }
        remove(&self.directory)
    }
}
impl Drop for AgentChannel {
    fn drop(&mut self) {
        // Said before the close: an abort does not interrupt a serving task that is running,
        // and that task may still reach its removal.
        (self.shared.detached).store(self.keep, std::sync::atomic::Ordering::SeqCst);
        for task in [self.rotate.take(), self.serve.take()]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
        self.shared.close("dropped");
        if !self.keep {
            let _ = remove(&self.directory);
        }
    }
}

fn remove(directory: &Path) -> Result<()> {
    match std::fs::remove_dir_all(directory) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

async fn handle(shared: Arc<Shared>, mut stream: UnixStream) {
    let started = Instant::now();
    let request_id = uuid::Uuid::new_v4();
    let mut seen = Seen::default();
    let rules = Rules {
        host: None,
        replace_authorization: true,
        agent_paths: true,
    };
    let outcome = tokio::time::timeout(
        REQUEST_TIMEOUT + Duration::from_secs(5),
        Forwarder {
            upstream: &shared.upstream,
            rules: &rules,
            credentials: &*shared,
        }
        .forward(&mut stream, &mut seen),
    )
    .await
    .unwrap_or(Err(Failure::Upstream));
    let done = outcome.unwrap_or_else(|failure| failure_response(failure, &seen.path, request_id));
    let status = done.status;
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.write_all(&done.response)).await;
    let _ = stream.shutdown().await;
    drain_refused_input(&mut stream).await;
    tracing::info!(target: "aq_agent_channel", attempt_id = %shared.attempt_id,
        request_id = %request_id, method = %seen.method, path = %seen.path, status,
        duration_ms = started.elapsed().as_millis() as u64, "agent channel request");
    match done.refused.as_deref() {
        // The server has revoked the verifier (cancel, closure, disposition).
        Some("session_revoked") => shared.close("the server revoked the attempt credential"),
        // The held credential no longer authenticates: revoked (the server
        // drops the verifier), or a rotation response was lost. Re-issuing
        // tells which; the rotation task bounds it.
        // A caller-chosen API version gets `unauthorized` from the command
        // surface whatever the credential; it never asks for a re-issue.
        Some("unauthorized" | "session_expired") if !done.foreign_version => {
            shared.stale.raise(done.version.unwrap_or(0));
        }
        _ => {}
    }
}

async fn drain_refused_input(stream: &mut UnixStream) {
    // Drain what a refused caller still sends, so closing with unread input
    // does not reset the connection before it reads the refusal.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        let mut sink = [0u8; 8192];
        let mut left = crate::forward::MAX_BODY;
        while left > 0 {
            match tokio::io::AsyncReadExt::read(stream, &mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left = left.saturating_sub(n),
            }
        }
    })
    .await;
}

pub(crate) fn failure_response(
    failure: Failure,
    path: &str,
    request_id: uuid::Uuid,
) -> crate::forward::Forwarded {
    let (status, code, message, effect) = match &failure {
        Failure::Refused(why) => (403, "channel_refused", *why, "not_applied"),
        #[cfg(feature = "environment-try")]
        Failure::Record(crate::CheckpointError::RecordFailed { landed, .. }) => (
            502,
            "commit_failed",
            "workspace recording failed; inspect the cause and recording ref outcome",
            match landed {
                Some(true) => "applied",
                Some(false) => "not_applied",
                None => "unknown",
            },
        ),
        #[cfg(feature = "environment-try")]
        Failure::Record(crate::CheckpointError::Failed(_)) => (
            502,
            "commit_failed",
            "the node could not prepare the workspace snapshot",
            "not_applied",
        ),
        #[cfg(feature = "environment-try")]
        Failure::Record(crate::CheckpointError::MergeRefused(reason))
        | Failure::Checkpoint(crate::CheckpointError::MergeRefused(reason)) => {
            (422, "merge_refused", reason.as_str(), "not_applied")
        }
        #[cfg(feature = "environment-try")]
        Failure::Fetch(crate::CheckpointError::FetchRefused(reason)) => {
            (422, "fetch_refused", reason.as_str(), "not_applied")
        }
        #[cfg(feature = "environment-try")]
        Failure::Fetch(crate::CheckpointError::Busy) => (
            502,
            "fetch_failed",
            "a try, commit or fetch is already in progress for this attempt; nothing was fetched",
            "not_applied",
        ),
        #[cfg(feature = "environment-try")]
        Failure::Fetch(_) => (
            502,
            "fetch_failed",
            "the node could not fetch the branch; retry",
            "not_applied",
        ),
        Failure::Framing => (
            400,
            "channel_refused",
            "the request framing was refused",
            "not_applied",
        ),
        Failure::CommitRouteRefused { code, .. } => {
            (426, *code, crate::COMMIT_UPGRADE_MESSAGE, "none")
        }
        #[cfg(feature = "environment-try")]
        Failure::Checkpoint(crate::CheckpointError::Refused) => (
            422,
            "checkpoint_refused",
            "the workspace holds a credential-shaped value; nothing was pushed or sent to aq-server",
            "not_applied",
        ),
        #[cfg(feature = "environment-try")]
        Failure::Checkpoint(
            crate::CheckpointError::PushFailed
            | crate::CheckpointError::FetchRefused(_)
            | crate::CheckpointError::Failed(_)
            | crate::CheckpointError::RecordFailed { .. },
        ) => (
            502,
            "checkpoint_push_failed",
            "the node could not push the workspace for this try; nothing was sent to aq-server",
            "not_applied",
        ),
        #[cfg(feature = "environment-try")]
        Failure::Checkpoint(crate::CheckpointError::Busy) => (
            502,
            "checkpoint_push_failed",
            "a try is already in progress for this attempt; nothing was sent to aq-server",
            "not_applied",
        ),
        #[cfg(feature = "environment-try")]
        Failure::Record(crate::CheckpointError::Refused) => (
            422,
            "commit_refused",
            "the commit message or workspace contains refused content",
            "not_applied",
        ),
        #[cfg(feature = "environment-try")]
        Failure::Record(
            crate::CheckpointError::PushFailed | crate::CheckpointError::FetchRefused(_),
        ) => (
            502,
            "commit_failed",
            "the node could not confirm the workspace commit; retry the same snapshot",
            "unknown",
        ),
        #[cfg(feature = "environment-try")]
        Failure::Record(crate::CheckpointError::Busy) => (
            502,
            "commit_failed",
            "a try or commit is already in progress for this attempt; nothing was recorded",
            "not_applied",
        ),
        Failure::Upstream => (
            502,
            "channel_upstream_failed",
            "aq-server did not answer through the channel; for a mutation, check the operation before retrying",
            "unknown",
        ),
    };
    // A refusal is a commands-1 `Refusal` (spec 0006 §6.8): the CLI
    // reads only that shape. An upstream failure is not a refusal.
    let mut body = serde_json::json!({"code": code, "message": message, "effect": effect});
    body["request_id"] = serde_json::json!(request_id);
    if let Failure::CommitRouteRefused {
        replacement_route, ..
    } = &failure
    {
        body["route"] = serde_json::json!(crate::COMMIT_PATH);
        body["retryable"] = serde_json::json!(false);
        if let Some(route) = replacement_route {
            body["replacement_route"] = serde_json::json!(route);
        }
    }
    #[cfg(feature = "environment-try")]
    if path == crate::COMMIT_PATH {
        body["cause_code"] = serde_json::json!(code);
    }
    #[cfg(feature = "environment-try")]
    match &failure {
        Failure::Record(crate::CheckpointError::RecordFailed {
            cause,
            commit,
            head,
            landed,
        }) => {
            body["cause_code"] = serde_json::json!(cause);
            body["commit"] = serde_json::json!(commit);
            body["observed_head"] = serde_json::json!(head);
            body["landed"] = serde_json::json!(landed);
            body["observed_ref"] = serde_json::json!("HEAD");
        }
        Failure::Record(crate::CheckpointError::Failed(cause)) => {
            body["cause_code"] = serde_json::json!(cause);
        }
        Failure::Record(crate::CheckpointError::PushFailed) => {
            body["cause_code"] = serde_json::json!("checkpoint_unconfirmed");
        }
        _ => {}
    }
    if effect == "not_applied" {
        body["command"] = serde_json::json!(command_name(path));
        body["grant"] = serde_json::Value::Null;
        body["held"] = serde_json::json!([]);
    }
    let body = body.to_string();
    let head = format!(
        "HTTP/1.1 {status} Channel\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    crate::forward::Forwarded {
        status,
        response: [head.into_bytes(), body.into_bytes()].concat(),
        refused: None,
        version: None,
        foreign_version: false,
        not_applied: effect == "not_applied",
    }
}

/// The command a refused request named: the last path segment under the
/// commands prefix, else the path itself (bounded; never empty).
fn command_name(path: &str) -> String {
    let name = path
        .strip_prefix("/api/v1/commands/")
        .filter(|n| !n.is_empty() && !n.contains('/'))
        .unwrap_or(path);
    let name: String = name.chars().take(128).collect();
    if name.is_empty() {
        "channel".into()
    } else {
        name
    }
}

/// Rotate at two thirds of each credential's life; close at `not_after_ms`
/// or on a terminal refusal. Issuance runs under the node credential, so a
/// rotation that runs late (a stalled node) still renews: calls in the gap
/// fail with the server's `session_expired`, and the channel stays usable.
///
/// - **Stale credential.** An upstream 401 for the held version re-issues at
///   once, at most once per held version. The spacing from the previous
///   issuance starts at [`RETRY`] and doubles with each such re-issue up to
///   [`STALE_BACKOFF_MAX`] times it; a scheduled rotation resets it. A
///   sandbox that provokes 401s therefore forces only a few rotations per
///   rotation period. A revoked or closed attempt answers the re-issue with
///   `session_revoked`, and the channel closes.
/// - **Lost response.** The server commits a rotation before it answers, and
///   keeps no idempotency record. If an issuance came back unavailable, the
///   server may hold `expected + 1` and answer the retry `id_conflict`. Only
///   then is the next issuance fenced on `expected + 1`. An `id_conflict`
///   that no unavailable issuance precedes is the fence doing its job: close.
async fn rotate(shared: Arc<Shared>, issuer: Arc<dyn CredentialIssuer>) {
    let mut closed = shared.closed.subscribe();
    let mut rotation = Rotation::new(issuer.as_ref());
    loop {
        let Some((version, due)) = rotation.due(&shared) else {
            return shared.close("credential lock");
        };
        let wait = Duration::from_millis(due.saturating_sub(now_ms()));
        tokio::select! {
            _ = closed.wait_for(|c| *c) => return,
            _ = tokio::time::sleep(wait) => {}
            _ = shared.stale.notify.notified(), if !rotation.stale => {
                rotation.stale = rotation.probed != Some(version) && shared.stale.raised_for(version);
                continue;
            }
        }
        let now = now_ms();
        if now >= shared.not_after_ms {
            return shared.close("the attempt grant ended");
        }
        if !rotation.issue(&shared, version, now).await {
            return shared.close("credential rotation was refused");
        }
    }
}

struct Rotation<'a> {
    issuer: &'a dyn CredentialIssuer,
    retry_at: Option<u64>,
    // Server versions committed whose responses were lost.
    lost: u64,
    uncertain: bool,
    stale: bool,
    probed: Option<u64>,
    last_issue: u64,
    spacing: u64,
}

impl<'a> Rotation<'a> {
    fn new(issuer: &'a dyn CredentialIssuer) -> Self {
        Self {
            issuer,
            retry_at: None,
            lost: 0,
            uncertain: false,
            stale: false,
            probed: None,
            last_issue: 0,
            spacing: RETRY.as_millis() as u64,
        }
    }

    fn due(&self, shared: &Shared) -> Option<(u64, u64)> {
        let stale_at = self.stale.then(|| self.last_issue + self.spacing);
        rotation_due(shared, self.retry_at, stale_at)
    }

    async fn issue(&mut self, shared: &Shared, version: u64, now: u64) -> bool {
        let reissue = std::mem::take(&mut self.stale);
        let base = RETRY.as_millis() as u64;
        if reissue {
            self.probed = Some(version);
            self.spacing = stale_spacing(self.spacing);
        }
        self.last_issue = now;
        let expected = version + self.lost;
        match self.issuer.issue(expected).await {
            Ok(issued) if accepted(&issued, expected, now) => {
                shared.install_credential(issued, now);
                (self.retry_at, self.lost, self.uncertain) = (None, 0, false);
                if !reissue {
                    self.spacing = base;
                }
            }
            Err(IssueError::Refused(code)) if code == "id_conflict" && self.uncertain => {
                // Our unanswered issuance was committed: fence on its version.
                (self.retry_at, self.lost, self.uncertain) = (Some(now), self.lost + 1, false);
            }
            Ok(_) | Err(IssueError::Refused(_)) => return false,
            Err(IssueError::Unavailable) => {
                self.retry_at = Some(now + base);
                self.uncertain = true;
            }
        }
        true
    }
}

/// The spacing before the next 401-driven re-issue: double, up to the cap.
pub(crate) fn stale_spacing(spacing: u64) -> u64 {
    (spacing * 2).min(RETRY.as_millis() as u64 * u64::from(STALE_BACKOFF_MAX))
}

impl Shared {
    fn install_credential(&self, issued: Issued, now: u64) {
        if let Ok(mut credential) = self.credential.write() {
            *credential = Credential {
                token: issued.token,
                version: issued.version,
                issued_at_ms: now,
                expires_at_ms: issued.expires_at_ms,
            };
        }
        tracing::info!(target: "aq_agent_channel", attempt_id = %self.attempt_id, version = issued.version, "agent credential rotated");
    }
}

fn rotation_due(
    shared: &Shared,
    retry_at: Option<u64>,
    stale_at: Option<u64>,
) -> Option<(u64, u64)> {
    let c = shared.credential.read().ok()?;
    // A credential that already reaches the grant end is never renewed.
    let due = if c.expires_at_ms >= shared.not_after_ms {
        shared.not_after_ms
    } else {
        retry_at.unwrap_or(c.issued_at_ms + (c.expires_at_ms - c.issued_at_ms) * 2 / 3)
    };
    let due = stale_at.map_or(due, |stale_at| due.min(stale_at));
    Some((c.version, due.min(shared.not_after_ms)))
}

/// Removes the stale attempt directories under `root`: those no live channel
/// holds locked (their node process is gone; today `reconcile-native` stops
/// those sandboxes). Live channels and foreign entries are left alone.
/// The worker no longer sweeps: a running agent's directory waits there for
/// re-adoption ([`AgentChannel::detach`]), and [`AgentChannel::open`] rebinds
/// inside an existing one.
/// A directory an open is still creating may be removed; the open's claim
/// notices and creates it again.
pub fn sweep(root: &Path) -> Result<usize> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut removed = 0;
    for entry in entries {
        let path = entry?.path();
        let named = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| Uuid::parse_str(n).is_ok());
        let Ok(dir) = open_dir(&path) else { continue };
        if named && sweep_one(&path, &dir)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Remove `path` if `dir` (opened from it) is unlocked and still the
/// directory at `path`. Another sweep may have removed it since it was opened
/// and a claim created and locked a new one there; locking the old handle
/// then succeeds, but the path is no longer its directory.
pub(crate) fn sweep_one(path: &Path, dir: &std::fs::File) -> Result<bool> {
    if !try_lock(dir) || !is_at(path, dir) {
        return Ok(false);
    }
    remove(path)?;
    Ok(true)
}

/// Whether the directory `dir` is the one named `path` (same device and inode).
fn is_at(path: &Path, dir: &std::fs::File) -> bool {
    let (Ok(held), Ok(named)) = (dir.metadata(), std::fs::symlink_metadata(path)) else {
        return false;
    };
    named.dev() == held.dev() && named.ino() == held.ino()
}
