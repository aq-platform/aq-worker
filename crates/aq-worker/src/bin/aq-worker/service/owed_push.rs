//! The slot's side of aq-server dd06277d: which retained attempt's worktree still owes its
//! task ref a push, and the push that settles it, through the node's Git and the slot's
//! credential. The supervisor frees the slot only once nothing is owed.
//!
//! aq-worker e6f06260: a push the server refuses because the attempt no longer holds its task
//! (superseded or settled) never lands. Such a refusal is final only as a typed refusal of this
//! attempt's publication (`aq_node_git::PublicationRefused`, HTTP 403) that the server confirms,
//! by releasing the slot or by a reconcile that answers `Released`; its commit is then kept
//! under `refs/aq-kept/<attempt>` in the node repository.
use super::*;
use aq_node_service::KeptPush;
use aq_worker::native::runner::{OwedSource, owed_source_candidates};

impl NativeSlotBackend {
    fn owed_candidates(&self, ctx: &SlotContext) -> Result<(Vec<OwedSource>, NativeConfig)> {
        let cfg = self.native_config(ctx)?;
        Ok((owed_source_candidates(&cfg, ctx.node_id)?, cfg))
    }
    fn node_git(&self, ctx: &SlotContext, cfg: &NativeConfig) -> Result<Arc<aq_node_git::Node>> {
        let worker = WorkerConfig::load(&ctx.enrollment)?;
        cfg.git_node(&worker)
            .context("an attempt worktree is retained but node Git is not configured")
    }
    pub(super) async fn owed_source_push(&self, ctx: &SlotContext) -> Result<Option<Uuid>> {
        let (candidates, cfg) = self.owed_candidates(ctx)?;
        if candidates.is_empty() {
            return Ok(None);
        }
        let node = self.node_git(ctx, &cfg)?;
        for c in candidates {
            let owes = node.owes_push(c.worktree.clone(), c.attempt, c.claimed);
            if owes
                .await
                .with_context(|| format!("worktree of attempt {}", c.attempt))?
            {
                return Ok(Some(c.attempt));
            }
        }
        Ok(None)
    }
    pub(super) async fn push_owed_source(&self, ctx: &SlotContext, attempt: Uuid) -> Result<()> {
        let (candidates, cfg) = self.owed_candidates(ctx)?;
        let owed = (candidates.into_iter().find(|c| c.attempt == attempt))
            .with_context(|| format!("attempt {attempt} owes no source push"))?;
        let node = self.node_git(ctx, &cfg)?;
        let pushed = node
            .push_owed(owed.worktree, attempt, owed.claimed, owed.author)
            .await?;
        tracing::warn!(%attempt, ?pushed, "owed source push landed before the slot was freed");
        Ok(())
    }
    pub(super) async fn owed_push_refused_for_good(
        &self,
        ctx: &SlotContext,
        attempt: Uuid,
        error: &anyhow::Error,
        released: bool,
    ) -> bool {
        let confirm = async {
            let cfg = self.native_config(ctx)?;
            let worker = WorkerConfig::load(&ctx.enrollment)?;
            recovery::stopped_attempt_released(&cfg, &worker, attempt).await
        };
        final_refusal(attempt, error, released, confirm).await
    }
    pub(super) async fn keep_owed_source(
        &self,
        ctx: &SlotContext,
        attempt: Uuid,
    ) -> Result<KeptPush> {
        let (candidates, cfg) = self.owed_candidates(ctx)?;
        let owed = (candidates.into_iter().find(|c| c.attempt == attempt))
            .with_context(|| format!("attempt {attempt} owes no source push"))?;
        let node = self.node_git(ctx, &cfg)?;
        let kept = node
            .keep_owed(owed.worktree, attempt, owed.claimed, owed.author)
            .await?;
        Ok(KeptPush {
            reference: kept.reference,
            commit: kept.commit,
        })
    }
}

/// Whether a failed owed push of `attempt` is final: only a refusal of this attempt's
/// publication (HTTP 403) the server confirms, by its slot release (`released`) or by
/// `confirm` (asked only for such a refusal). A 5xx, a reset or refused connection, a timeout,
/// any other failure and an unconfirmed 403 are not: the push is retried and the slot held.
pub(super) async fn final_refusal(
    attempt: Uuid,
    error: &anyhow::Error,
    released: bool,
    confirm: impl Future<Output = Result<bool>>,
) -> bool {
    let refused = (error.chain())
        .filter_map(|e| e.downcast_ref::<aq_node_git::PublicationRefused>())
        .any(|refusal| refusal.attempt == attempt);
    confirmed_refusal(attempt, refused, released, confirm).await
}

/// Shared confirmation gate for source publication and terminal-retention refusals.
pub(super) async fn confirmed_refusal(
    attempt: Uuid,
    refused: bool,
    released: bool,
    confirm: impl Future<Output = Result<bool>>,
) -> bool {
    if !refused {
        return false;
    }
    if released {
        return true;
    }
    match confirm.await {
        Ok(confirmed) => confirmed,
        Err(e) => {
            tracing::warn!(%attempt, "retention refusal not confirmed by the server: {e:#}");
            false
        }
    }
}
