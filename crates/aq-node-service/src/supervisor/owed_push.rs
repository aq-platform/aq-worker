//! A slot is never freed while its stopped attempt still owes a source push (aq-server
//! dd06277d: task 5cd7c5ec's finished work was discarded when its slot was freed before any
//! checkpoint reached the task branch).
//!
//! Before `current` is archived, the backend names an attempt whose work is neither on its
//! task ref nor durably retained ([`SlotBackend::owed_push`]), and the supervisor settles it
//! ([`SlotBackend::push_owed`]). A failed push holds the slot as
//! `result_source_retention_failed` and is retried with the fault backoff. After
//! `recovery_pass_limit` failed pushes the give-up is recorded (the hold reason and
//! `owed-push-<attempt>.given-up.json` beside the journal), the workspace moves to a
//! reconciliation archive and the slot is freed. The supervisor may retry the archived
//! generation after a fix. Before that the slot is freed only after a push lands, once the
//! server refused it for good (aq-worker e6f06260), or once the server released the slot.
//!
//! After the server's release order no failure holds the slot: the push is tried once, and
//! whatever it fails with, the commit is kept as below. If even that cannot be done within
//! `recovery_pass_limit` passes, the workspace itself is what is kept: it is archived whole
//! (an archive without a retention receipt is never pruned) and the slot is freed.
//!
//! A refusal is final only when the attempt no longer holds its task (superseded or settled):
//! the backend says so ([`SlotBackend::owed_push_final`]) for a typed refusal the server
//! confirms. The unpushed commit is then kept
//! durably ([`SlotBackend::keep_owed`]: `refs/aq-kept/<attempt>` in the node repository), the
//! disposition `superseded_push_retained_locally` is logged and recorded
//! (`owed-push-<attempt>.kept.json`, archived with `current`), the server is told
//! (`Shared::queue_kept`), and the slot is freed. A network
//! error, timeout, 5xx or unconfirmed refusal is never final.
use super::*;

/// The disposition of an owed push the server refused for good, its commit kept locally.
pub(super) const SUPERSEDED_PUSH_RETAINED_LOCALLY: &str = "superseded_push_retained_locally";

/// The disposition of an owed push after a server release whose commit could not be kept.
const KEPT_IN_ARCHIVE: &str = "unpushed_workspace_archived";
/// The name's end of a kept push's record.
pub(super) const KEPT_RECORD: &str = ".kept.json";

/// Owed pushes one settle pass works through before it gives the slot back to its backoff.
const PUSHES_PER_PASS: usize = 8;

fn failures_file(state_dir: &Path, attempt: Uuid) -> PathBuf {
    state_dir.join(format!("owed-push-{attempt}.failures"))
}
/// Where a give-up is recorded, in `current` (and so in its archive once a push lands).
fn given_up_record(state_dir: &Path, attempt: Uuid) -> PathBuf {
    state_dir.join(format!("owed-push-{attempt}.given-up.json"))
}
/// Where a finally refused push's disposition is recorded, in `current` (and so its archive).
fn kept_record(state_dir: &Path, attempt: Uuid) -> PathBuf {
    state_dir.join(format!("owed-push-{attempt}{KEPT_RECORD}"))
}

impl<B: SlotBackend, C: ControlSource> Shared<B, C> {
    /// `None` once nothing is owed (the slot may be archived); otherwise how the slot is held.
    pub(super) async fn settle_owed_push(&self, ctx: &SlotContext) -> Option<Settlement> {
        let backend = &self.sup.backend;
        let released = ctx.state_dir.join(SERVER_RELEASED).exists();
        let mut settled = None;
        for _ in 0..PUSHES_PER_PASS {
            let attempt = match backend.owed_push(ctx).await {
                Ok(None) => return None,
                Ok(Some(attempt)) => attempt,
                Err(e) => {
                    let e = e.context("could not check for an owed source push");
                    let attempt = self.known_attempt(ctx, Some(&e));
                    if !released {
                        return Some(self.owed_push_failed(ctx, attempt, &e));
                    }
                    return match self.keep_push(ctx, attempt, &e, released).await {
                        Ok(()) => None,
                        Err(kept) => self.unkept_push(ctx, attempt, &e, kept, released),
                    };
                }
            };
            if settled == Some(attempt) {
                if released {
                    // Pushed or kept already; the rest of the workspace is archived with the slot.
                    return None;
                }
                let e = anyhow::anyhow!("the push was settled but the work is still owed");
                return Some(self.owed_push_failed(ctx, attempt, &e));
            }
            if let Err(e) = backend.push_owed(ctx, attempt).await {
                if !released && !backend.owed_push_final(ctx, attempt, &e).await {
                    return Some(self.owed_push_failed(ctx, attempt, &e));
                }
                if let Err(kept) = self.keep_push(ctx, attempt, &e, released).await {
                    return self.unkept_push(ctx, attempt, &e, kept, released);
                }
            } else {
                tracing::info!(slot = ctx.slot, %attempt, "owed source push landed");
            }
            settled = Some(attempt);
        }
        let e = anyhow::anyhow!("more than {PUSHES_PER_PASS} owed source pushes");
        Some(self.owed_push_failed(
            ctx,
            settled.unwrap_or_else(|| self.known_attempt(ctx, Some(&e))),
            &e,
        ))
    }

    /// A push that ends without landing, its commit not kept: retried and held, except that a
    /// slot the server released is freed with its workspace archived once the passes are used.
    fn unkept_push(
        &self,
        ctx: &SlotContext,
        attempt: Uuid,
        push: &anyhow::Error,
        kept: anyhow::Error,
        released: bool,
    ) -> Option<Settlement> {
        let e = kept.context(format!("ended push ({push:#}) not kept"));
        if !released {
            return Some(self.owed_push_failed(ctx, attempt, &e));
        }
        if self.count_failed_push(ctx, attempt, &e).is_none() {
            return Some(Settlement::RetryHeld);
        }
        let record = serde_json::json!({
            "schema_version": 1,
            "attempt_id": attempt,
            "disposition": KEPT_IN_ARCHIVE,
            "kept_in": "slot_archive",
            "server_released": true,
            "refusal": format!("{e:#}"),
        });
        if let Err(e) = write_private(
            &kept_record(&ctx.state_dir, attempt),
            record.to_string().as_bytes(),
        ) {
            tracing::warn!(slot = ctx.slot, %attempt, "archived push not recorded: {e:#}");
        }
        tracing::error!(slot = ctx.slot, %attempt, %record, "released slot freed; its unpushed work is only in its archive");
        None
    }

    /// Ends a push that will not land: its commit is kept locally and the disposition recorded.
    async fn keep_push(
        &self,
        ctx: &SlotContext,
        attempt: Uuid,
        refusal: &anyhow::Error,
        released: bool,
    ) -> Result<()> {
        let kept = self.sup.backend.keep_owed(ctx, attempt).await?;
        let record = serde_json::json!({
            "schema_version": 1,
            "attempt_id": attempt,
            "disposition": SUPERSEDED_PUSH_RETAINED_LOCALLY,
            "kept_in": "local_ref",
            "reference": kept.reference,
            "commit": kept.commit,
            "server_released": released,
            "refusal": format!("{refusal:#}"),
        });
        let path = kept_record(&ctx.state_dir, attempt);
        write_private(&path, record.to_string().as_bytes())?;
        std::fs::File::open(&ctx.state_dir)?.sync_all()?;
        tracing::warn!(
            slot = ctx.slot,
            %attempt,
            disposition = SUPERSEDED_PUSH_RETAINED_LOCALLY,
            reference = %kept.reference,
            commit = %kept.commit,
            server_released = released,
            "the owed source push ended without landing (the server refused it for good or \
             released the slot); its commit is kept locally and the slot is freed: {refusal:#}"
        );
        Ok(())
    }

    /// Holds the slot for a failed push, retried with the fault backoff until the pass limit;
    /// then the workspace is archived for reconciliation.
    fn owed_push_failed(&self, ctx: &SlotContext, attempt: Uuid, e: &anyhow::Error) -> Settlement {
        let Some(reason) = self.count_failed_push(ctx, attempt, e) else {
            return Settlement::RetryHeld;
        };
        match self.archive_reconciliation(ctx, &reason) {
            Ok(()) => Settlement::Archived,
            Err(error) => {
                tracing::warn!(slot = ctx.slot, %error, "could not archive owed source");
                self.mark_held(ctx.slot, &reason);
                Settlement::Held
            }
        }
    }

    /// Counts the failed push (durably, in `current`). `None` while it is retried; at the pass
    /// limit the give-up is recorded and its reason returned.
    fn count_failed_push(
        &self,
        ctx: &SlotContext,
        attempt: Uuid,
        e: &anyhow::Error,
    ) -> Option<String> {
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
            self.mark_retrying(slot, &retention_failure_reason(attempt, &cause));
            return None;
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
        Some(retention_failure_reason(attempt, &cause))
    }
}
