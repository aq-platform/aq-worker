//! A slot is never freed while its stopped attempt still owes a source push (aq-server
//! dd06277d: task 5cd7c5ec's finished work was discarded when its slot was freed before any
//! checkpoint reached the task branch).
//!
//! Before `current` is archived, the backend names an attempt whose work is neither on its
//! task ref nor durably retained ([`SlotBackend::owed_push`]), and the supervisor settles it
//! ([`SlotBackend::push_owed`]). A failed push holds the slot as
//! `result_source_retention_failed` and is retried with the fault backoff. After
//! `recovery_pass_limit` failed pushes the give-up is recorded (the hold reason and
//! `owed-push-<attempt>.given-up.json` beside the journal) and the workspace stays in
//! a reconciliation archive. The supervisor may retry the archived generation after a fix.
use super::*;

/// Owed pushes one settle pass works through before it gives the slot back to its backoff.
const PUSHES_PER_PASS: usize = 8;

fn failures_file(state_dir: &Path, attempt: Uuid) -> PathBuf {
    state_dir.join(format!("owed-push-{attempt}.failures"))
}
/// Where a give-up is recorded, in `current` (and so in its archive once a push lands).
fn given_up_record(state_dir: &Path, attempt: Uuid) -> PathBuf {
    state_dir.join(format!("owed-push-{attempt}.given-up.json"))
}

impl<B: SlotBackend, C: ControlSource> Shared<B, C> {
    /// `None` once nothing is owed (the slot may be archived); otherwise how the slot is held.
    pub(super) async fn settle_owed_push(&self, ctx: &SlotContext) -> Option<Settlement> {
        let backend = &self.sup.backend;
        let mut settled = None;
        for _ in 0..PUSHES_PER_PASS {
            let attempt = match backend.owed_push(ctx).await {
                Ok(None) => return None,
                Ok(Some(attempt)) => attempt,
                Err(e) => {
                    let e = e.context("could not check for an owed source push");
                    return Some(self.owed_push_failed(ctx, Uuid::nil(), &e));
                }
            };
            if settled == Some(attempt) {
                let e = anyhow::anyhow!("the push landed but the work is still owed");
                return Some(self.owed_push_failed(ctx, attempt, &e));
            }
            if let Err(e) = backend.push_owed(ctx, attempt).await {
                return Some(self.owed_push_failed(ctx, attempt, &e));
            }
            let _ = std::fs::remove_file(failures_file(&ctx.state_dir, attempt));
            tracing::info!(slot = ctx.slot, %attempt, "owed source push landed");
            settled = Some(attempt);
        }
        let e = anyhow::anyhow!("more than {PUSHES_PER_PASS} owed source pushes");
        Some(self.owed_push_failed(ctx, Uuid::nil(), &e))
    }

    /// Counts the failed push (durably, in `current`) and holds the slot: retried with the
    /// fault backoff until the pass limit, then a recorded give-up that keeps the workspace.
    fn owed_push_failed(&self, ctx: &SlotContext, attempt: Uuid, e: &anyhow::Error) -> Settlement {
        let (slot, limit) = (ctx.slot, self.sup.config.retry.recovery_pass_limit);
        let file = failures_file(&ctx.state_dir, attempt);
        let previous = std::fs::read_to_string(&file).unwrap_or_default();
        let failed = (previous.lines().next())
            .and_then(|n| n.trim().parse::<u32>().ok())
            .unwrap_or(0)
            .saturating_add(1);
        let save = |path: &Path, bytes: &[u8]| -> Result<()> {
            write_private(path, bytes)?;
            std::fs::File::open(&ctx.state_dir)?.sync_all()?;
            Ok(())
        };
        if let Err(error) = save(&file, format!("{failed}\n{e:#}").as_bytes()) {
            tracing::warn!(slot, %attempt, "owed push failure not counted: {error:#}");
        }
        if failed < limit {
            let cause = format!("owed source push failed ({failed} of {limit}), retried: {e:#}");
            tracing::warn!(slot, %attempt, "slot kept for its owed source push: {e:#}");
            self.mark_held(slot, &retention_failure_reason(attempt, &cause));
            return Settlement::RetryHeld;
        }
        let record = given_up_record(&ctx.state_dir, attempt);
        if !record.exists() {
            let given_up = serde_json::json!({
                "schema_version": 1,
                "attempt_id": attempt,
                "failed_pushes": failed,
                "reason": format!("{e:#}"),
                "workspace": ctx.state_dir,
                "note": "the slot archives this workspace for a later recovery request",
            });
            match save(&record, given_up.to_string().as_bytes()) {
                Ok(()) => {
                    tracing::error!(slot, %attempt, %given_up, "owed source push given up; the workspace is kept")
                }
                Err(error) => {
                    tracing::warn!(slot, %attempt, "owed push give-up not recorded: {error:#}")
                }
            }
        }
        let cause = format!(
            "owed source push given up after {failed} failed pushes; workspace kept for recovery: {e:#}"
        );
        let reason = retention_failure_reason(attempt, &cause);
        match self.archive_reconciliation(ctx, &reason) {
            Ok(()) => Settlement::Archived,
            Err(error) => {
                tracing::warn!(slot, %error, "could not archive owed source");
                self.mark_held(slot, &reason);
                Settlement::Held
            }
        }
    }
}
