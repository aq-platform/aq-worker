//! The slot's side of aq-server dd06277d: which retained attempt's worktree still owes its
//! task ref a push, and the push that settles it, through the node's Git and the slot's
//! credential. The supervisor frees the slot only once nothing is owed.
use super::*;
use aq_worker::native::runner::{OwedSource, owed_source_candidates};

impl NativeSlotBackend {
    fn owed_candidates(&self, ctx: &SlotContext) -> Result<(Vec<OwedSource>, NativeConfig)> {
        let cfg = self.native_config(ctx)?;
        Ok((owed_source_candidates(&cfg, ctx.node_id)?, cfg))
    }
    fn node_git(&self, ctx: &SlotContext, cfg: &NativeConfig) -> Result<Arc<aq_node_git::Node>> {
        let worker = WorkerConfig::load(&ctx.enrollment)?;
        (cfg.git_client(&worker)?.node)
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
}
