//! Settle the operator's terminal-retention fence when AQ no longer owns the attempt.
use super::*;
use aq_worker::native::result::terminal_retention as tr;
use serde::{Deserialize, Serialize};

const RELEASED: &str = "terminal-retention-released.json";

#[derive(Serialize, Deserialize)]
pub(in crate::service) struct Kept {
    pub(in crate::service) attempt_id: Uuid,
    disposition: String,
    reference: String,
    commit: String,
}

pub(in crate::service) fn released(root: &Path) -> Result<Option<Kept>> {
    tr::read(&root.join(RELEASED))?
        .map(|bytes| {
            let kept: Kept = serde_json::from_slice(&bytes)?;
            ensure!(
                !kept.attempt_id.is_nil()
                    && kept.reference == aq_node_git::kept_ref(kept.attempt_id)
                    && tr::valid_checkpoint(&kept.commit)
                    && kept.disposition == "superseded_terminal_retention_retained_locally",
                "invalid locally retained terminal disposition"
            );
            Ok(kept)
        })
        .transpose()
}

/// The disposition is durable before either outbox name is removed. A restart repeats this
/// cleanup instead of reopening lifecycle recovery for an attempt AQ already released.
pub(super) fn clear(root: &Path) -> Result<()> {
    let kept = released(root)?.context("terminal retention disposition absent")?;
    for kind in ["receipt", "request"] {
        match std::fs::remove_file(tr::path(root, kept.attempt_id, kind)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    tr::open_state_dir(root)?.sync_all()?;
    Ok(())
}

pub(super) async fn recover(
    cfg: &NativeConfig,
    worker: &WorkerConfig,
    ctx: &SlotContext,
    why: String,
    resuming: bool,
) -> Result<RecoverOutcome> {
    let attempt = tr::journaled_attempt(&cfg.state_dir)?.context("terminal retention absent")?;
    // A live source claim must resume its push/report pipeline under the existing
    // policy unless reconciliation independently confirms release. In particular, an
    // old input-retention request must not fence a later copied-back output claim.
    let released_claim = if resuming {
        if !stopped_attempt_released(cfg, worker, attempt)
            .await
            .unwrap_or(false)
        {
            return Ok(RecoverOutcome::Held(why));
        }
        true
    } else {
        false
    };
    let exchange = async {
        if released_claim {
            return Ok(());
        }
        let held = lock_recovery_scope(cfg)?;
        let journal = Journal::open(
            &cfg.state_dir.join("journal"),
            worker.node_id,
            cfg.capacity.clone(),
        )?;
        let a = journal
            .state()
            .attempts
            .get(&attempt)
            .context("terminal attempt absent")?;
        let manifest = a
            .source
            .as_ref()
            .and_then(|s| s.manifest.as_ref())
            .context("terminal source absent")?;
        let identity = if a.result.as_ref().is_some_and(|h| h.source.pushed.is_some()) {
            tr::Identity::for_pushed_attempt(a, worker.node_id)?
        } else {
            tr::Identity::from_attempt(a, worker.node_id, &manifest.checkpoint.hex)?
        };
        let client = NativeClient::from_config(worker)?;
        tr::Operation::open(&cfg.state_dir, &held, identity)?
            .acknowledge_with(|bytes| client.confirm_terminal_retention(bytes))
            .await
            .map(|_| ())
    };
    let keep = async {
        let _held = lock_recovery_scope(cfg)?;
        let journal = Journal::open(
            &cfg.state_dir.join("journal"),
            worker.node_id,
            cfg.capacity.clone(),
        )?;
        ensure!(
            journal.state().attempts.len() == 1,
            "terminal slot contains other attempts"
        );
        let a = journal
            .state()
            .attempts
            .get(&attempt)
            .context("terminal attempt absent")?;
        let worktree = a
            .source
            .as_ref()
            .and_then(|s| s.worktree.clone())
            .context("terminal linked checkout absent")?;
        // A copied-back claim may need a commit; preserved/quarantined sandbox bytes
        // stay out of the original checkout, as in the owed-push path.
        let claimed = claimed_worktree_needs_retention(a);
        cfg.git_node(worker)
            .context("terminal node Git absent")?
            .keep_owed(worktree, attempt, claimed, a.reservation.git_author.clone())
            .await
    };
    settle(
        &cfg.state_dir,
        attempt,
        why,
        exchange,
        async {
            if released_claim {
                Ok(true)
            } else {
                stopped_attempt_released(cfg, worker, attempt).await
            }
        },
        keep,
    )
    .await
    .with_context(|| format!("slot {} terminal retention", ctx.slot))
    .context(aq_node_service::RecoveringAttempt(attempt))
}

async fn settle(
    root: &Path,
    attempt: Uuid,
    why: String,
    exchange: impl Future<Output = Result<()>>,
    confirm: impl Future<Output = Result<bool>>,
    keep: impl Future<Output = Result<aq_node_git::KeptOwed>>,
) -> Result<RecoverOutcome> {
    let result = exchange.await;
    let refused = result.as_ref().err().is_some_and(|e| {
        e.downcast_ref::<tr::Refusal>()
            .is_some_and(|r| r.attempt_id == attempt)
            || e.downcast_ref::<aq_worker::native::http::HttpStatus>()
                .is_some_and(|s| s.0 == reqwest::StatusCode::FORBIDDEN)
            || e.downcast_ref::<aq_node_service::LinkError>()
                .is_some_and(|e| e.status == 403)
    });
    // A matching refusal or an already confirmed receipt may be superseded by a release.
    // Transport failures never become final, even if reconciliation would answer Released.
    let released = super::super::owed_push::confirmed_refusal(
        attempt,
        result.is_ok() || refused,
        false,
        confirm,
    )
    .await;
    if !released {
        return Ok(match result {
            Ok(()) => RecoverOutcome::Held(why),
            Err(e) => RecoverOutcome::RetryHeld(format!("{why}: {e:#}")),
        });
    }
    let kept = keep.await?;
    let record = Kept {
        attempt_id: attempt,
        disposition: "superseded_terminal_retention_retained_locally".into(),
        reference: kept.reference,
        commit: kept.commit,
    };
    write_private(&root.join(RELEASED), &serde_json::to_vec(&record)?)?;
    tr::open_state_dir(root)?.sync_all()?;
    tracing::warn!(%attempt, disposition = %record.disposition, reference = %record.reference,
        commit = %record.commit, "released terminal retention commit kept locally");
    clear(root)?;
    Ok(RecoverOutcome::Released)
}

#[cfg(test)]
mod tests;
