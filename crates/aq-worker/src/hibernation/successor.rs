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
use super::continuation::{ContinuationBootstrap, SessionLauncher, Woken};
use super::http::LifecycleClient;
use super::{CentralRetention, CredentialLayout};
use anyhow::{Context, Result, ensure};
use aq_lifecycle_protocol::{Binding, Digest, Packet};
use std::path::{Path, PathBuf};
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
