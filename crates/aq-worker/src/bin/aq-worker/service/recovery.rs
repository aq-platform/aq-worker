pub(super) mod terminal_retention;

use super::*;
use aq_admission::{
    control::{CurrentPhase, ReconcileEntry},
    transport::{JournalEvidence, Reconcile, ReconcileAttempt},
};
use aq_worker::native::{
    http::NativeClient,
    journal::canonical_digest,
    runner::{
        Readopted, claimed_worktree_needs_retention, push_lost_work, source_retention_unknown,
        unconfirmed_worktree_claim,
    },
};
use recover_checkout::detach;

struct Recovery<'a> {
    backend: &'a NativeSlotBackend,
    ctx: SlotContext,
    worker: WorkerConfig,
    cfg: NativeConfig,
    link: ServerLink,
}

impl NativeSlotBackend {
    pub(super) async fn recover_attempts(&self, ctx: SlotContext) -> Result<RecoverOutcome> {
        let pending = detach::pending(&ctx.state_dir)?;
        let worker = WorkerConfig::load(&ctx.enrollment)?;
        let cfg = self.native_config(&ctx)?;
        let enrollment = EnrollmentFile::load(&ctx.enrollment)?;
        ensure!(
            enrollment.node_id == ctx.node_id
                && enrollment.node_id == worker.node_id
                && enrollment.server_url == worker.server_url,
            "enrollment scope changed during recovery"
        );
        if terminal_retention::released(&cfg.state_dir)?.is_some() {
            terminal_retention::clear(&cfg.state_dir)?;
            return Ok(RecoverOutcome::Released);
        }
        // An operator `--terminal-retention` confirmation without a detach intent retains
        // its original hold. A normal pushed worktree attempt that crashed while obtaining
        // its terminal-retention receipt or reporting its result must continue recovery.
        if pending.is_none()
            && let Some(why) = terminal_retention_hold(&ctx.state_dir)?
        {
            let resuming = claimed_worktree_resuming(&cfg, worker.node_id);
            let outcome = Box::pin(terminal_retention::recover(
                &cfg, &worker, &ctx, why, resuming,
            ))
            .await?;
            if !resuming || !matches!(outcome, RecoverOutcome::Held(_)) {
                return Ok(outcome);
            }
        }
        let link = ServerLink::from_enrollment(&enrollment)?;
        if let Some(binding) = pending
            && unconfirmed_worktree_claim(&cfg, worker.node_id)?.is_none()
        {
            return Ok(Box::pin(detach::confirm(&cfg, &worker, &link, binding.attempt_id)).await);
        }
        let recovery = Recovery {
            backend: self,
            ctx,
            worker,
            cfg,
            link,
        };
        let attempts = retained_attempts(&recovery.cfg, recovery.worker.node_id)?;
<<<<<<< HEAD
        let mut outcome = RecoverOutcome::Clean;
        for attempt in attempts {
            match aq_worker::native::runner::recover_parking(
                &recovery.worker,
                &recovery.cfg,
                attempt,
            )
            .await
            {
                Ok(true) => return Ok(RecoverOutcome::Parked),
                Ok(false) => {}
                Err(error) if error.is::<aq_worker::native::runner::ParkingHeld>() => {
                    return Ok(RecoverOutcome::Held(error.to_string()));
                }
                Err(error) => {
                    return Ok(RecoverOutcome::Held(format!(
                        "suspension_held: attempt {attempt}: {error:#}"
                    )));
                }
            }
            recovery.notify(attempt).await;
            // A failed recovery names its attempt: a bounded-out hold says which one.
            let recovered = recovery.one(attempt).await;
            match recovered.map_err(|e| e.context(aq_node_service::RecoveringAttempt(attempt)))? {
                held @ RecoverOutcome::Held(_) => return Ok(held),
                RecoverOutcome::Clean => {}
                RecoverOutcome::Reported if outcome != RecoverOutcome::Clean => {}
                next => outcome = next,
=======
        let recovery = &recovery;
        recover_slot(
            attempts,
            |attempt| async move { recovery.one(attempt).await },
        )
        .await
    }
}

pub(super) async fn recover_slot<F>(
    attempts: Vec<Uuid>,
    mut recover: impl FnMut(Uuid) -> F,
) -> Result<RecoverOutcome>
where
    F: Future<Output = Result<RecoverOutcome>> + Send,
{
    let mut slot = SlotRecovery::default();
    for attempt in attempts {
        let recovered = recover(attempt).await;
        slot.add(held_if_permanent(recovered.map_err(|e| {
            e.context(aq_node_service::RecoveringAttempt(attempt))
        })));
    }
    slot.finish()
}

/// The slot's recovery over all its attempts. A held or failed attempt does not stop the
/// recovery of the others; the slot is then held with the first hold, or else retried with
/// the first error.
pub(super) struct SlotRecovery {
    outcome: RecoverOutcome,
    held: Option<RecoverOutcome>,
    failed: Option<anyhow::Error>,
}
impl Default for SlotRecovery {
    fn default() -> Self {
        Self {
            outcome: RecoverOutcome::Clean,
            held: None,
            failed: None,
        }
    }
}
impl SlotRecovery {
    pub(super) fn add(&mut self, recovered: Result<RecoverOutcome>) {
        match recovered {
            Ok(exhausted @ RecoverOutcome::Exhausted(_)) => self.held = Some(exhausted),
            Ok(held @ (RecoverOutcome::Held(_) | RecoverOutcome::RetryHeld(_))) => {
                self.held.get_or_insert(held);
            }
            Err(e) => self.failed = self.failed.take().or(Some(e)),
            Ok(RecoverOutcome::Clean) => {}
            Ok(_) if self.outcome == RecoverOutcome::Released => {}
            Ok(RecoverOutcome::Reported) if self.outcome != RecoverOutcome::Clean => {}
            Ok(next) => self.outcome = next,
        }
    }
    pub(super) fn finish(self) -> Result<RecoverOutcome> {
        match (self.held, self.failed) {
            (Some(held), _) => Ok(held),
            (None, Some(e)) => Err(e),
            (None, None) => Ok(self.outcome),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceFailure {
    Transient,
    Refused,
    Other,
}
impl SourceFailure {
    pub(super) fn classify(cause: &str) -> Self {
        // Also recognize the untagged causes saved by earlier workers. Git errors arrive
        // as redacted command diagnostics, and source transport errors omit request URLs.
        let status = [
            "source transfer endpoint returned ",
            "native endpoint returned ",
            "The requested URL returned error: ",
            "RPC failed; HTTP ",
            "LFS candidate transfer refused (",
        ]
        .into_iter()
        .find_map(|prefix| {
            cause
                .split_once(prefix)?
                .1
                .split_whitespace()
                .next()?
                .trim_end_matches(')')
                .parse::<reqwest::StatusCode>()
                .ok()
        });
        if let Some(status) = status {
            if status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT {
                return Self::Transient;
            }
            if status.is_client_error() {
                return Self::Refused;
>>>>>>> refs/remotes/central/main
            }
        }
        let cause = cause.to_ascii_lowercase();
        if [
            "connection refused",
            "connection reset",
            "connection was reset",
            "couldn't connect to server",
            "timed out",
            "timeout",
            "source transport exchange unconfirmed",
            "source response body unconfirmed",
            "transport failed; disposition unknown",
            "retry the stored operation",
            "lfs candidate transfer failed",
            "lfs candidate reply interrupted",
        ]
        .iter()
        .any(|text| cause.contains(text))
        {
            Self::Transient
        } else if cause.contains("refused (http 403)") {
            Self::Refused
        } else {
            Self::Other
        }
    }

    pub(super) fn saved(last: &str) -> (Self, &str) {
        if let Some(cause) = last.strip_prefix("transient\n") {
            (Self::Transient, cause)
        } else if let Some(cause) = last.strip_prefix("refused\n") {
            (Self::Refused, cause)
        } else {
            (Self::classify(last), last)
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Transient => "transient\n",
            Self::Refused => "refused\n",
            Self::Other => "",
        }
    }
}

/// Recovery of a result whose source capture or transfer failed live: its `result_source_*`
/// hold names the attempt, and its failed passes are counted in the slot's state (so across
/// restarts too). Transient errors keep the supervisor's backoff after the hold starts.
/// A refusal requires confirmation of release before the workspace can be archived.
pub(super) async fn source_retries(
    state: &Path,
    attempt: Uuid,
    limit: u32,
    recover: impl Future<Output = Result<RecoverOutcome>> + Send,
    released: impl Future<Output = Result<bool>> + Send,
) -> Result<RecoverOutcome> {
    let file = state.join(format!("result-source-{attempt}.failures"));
    let saved = match std::fs::read_to_string(&file) {
        Ok(saved) => saved,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let (count, last) = saved.split_once('\n').unwrap_or((saved.as_str(), ""));
    if let Some(why) = last.strip_prefix("held\n") {
        return Ok(RecoverOutcome::Held(why.to_owned()));
    }
    let passes: u32 = if count.is_empty() {
        0
    } else {
        count.trim().parse()?
    };
    let (kind, cause) = SourceFailure::saved(last);
    let save = |passes, tagged_cause: &str| -> Result<()> {
        write_private(&file, format!("{passes}\n{tagged_cause}").as_bytes())?;
        std::fs::File::open(state)?.sync_all()?;
        Ok(())
    };
    let (passes, kind, cause, error) = if passes >= limit {
        let cause = if cause.is_empty() {
            "last pass interrupted"
        } else {
            cause
        };
        (passes, kind, cause.to_owned(), None)
    } else {
        // Count the pass before any effect and preserve its previous cause across interruption.
        let passes = passes.saturating_add(1);
        save(passes, last)?;
        let e = match recover.await {
            Ok(outcome) => {
                // A deliberate hold is rechecked by the supervisor. It is not a failed
                // pass and must not consume the error budget or freeze that recheck.
                save(passes.saturating_sub(1), last)?;
                return Ok(outcome);
            }
            Err(e) => e,
        };
        if let Some(RecoveryHold(code, cause)) = e.downcast_ref::<RecoveryHold>() {
            let reason = if code.starts_with("result_source_") {
                held_attempt(code, attempt)
            } else {
                (*code).to_owned()
            };
            let why = format!("{reason}: {}", bounded_cause(&format!("{cause:#}")));
            save(passes, &format!("held\n{why}"))?;
            return Ok(RecoverOutcome::Held(why));
        }
        let cause = format!("{e:#}");
        let kind = SourceFailure::classify(&cause);
        let cause = bounded_cause(&cause);
        save(passes, &format!("{}{cause}", kind.tag()))?;
        (passes, kind, cause, Some(e))
    };
    if kind == SourceFailure::Refused
        && released.await.unwrap_or_else(|e| {
            tracing::warn!(%attempt, "source release check failed: {e:#}");
            false
        })
    {
        return Ok(RecoverOutcome::Released);
    }
    if passes < limit
        && let Some(e) = error
    {
        return Err(e);
    }
    let code = held_attempt("result_source_retention_failed", attempt);
    Ok(RecoverOutcome::Exhausted(format!(
        "{code}: {limit} recovery passes used: {cause}"
    )))
}

pub(super) fn bounded_cause(cause: &str) -> String {
    cause
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(240)
        .collect()
}

/// Whether `a` reached a launch: a host or a result is recorded for it.
pub(super) fn launched(a: &aq_worker::native::journal::Attempt) -> bool {
    a.native_host.is_some() || a.result.is_some()
}

pub(super) fn terminal_retention_hold(current: &Path) -> Result<Option<String>> {
    let Some(attempt) = recover_checkout::terminal_retention::journaled_attempt(current)? else {
        return Ok(None);
    };
    // Keep the operator's reason only if it identifies this journaled attempt.
    let why = std::fs::read_to_string(current.with_file_name("held"))
        .ok()
        .filter(|why| hold_attempt(why) == Some(attempt))
        .unwrap_or_else(|| held_attempt("terminal_retention_journaled", attempt));
    Ok(Some(why))
}

/// A worktree claim can resume recovery even if the terminal-retention outbox
/// predates its final push. An already pushed claim can resume its report.
fn claimed_worktree_resuming(cfg: &NativeConfig, node_id: Uuid) -> bool {
    let Ok(_held) = lock_recovery_scope(cfg) else {
        return false;
    };
    let Ok(journal) = Journal::open(
        &cfg.state_dir.join("journal"),
        node_id,
        cfg.capacity.clone(),
    ) else {
        return false;
    };
    journal.state().attempts.values().any(|a| {
        claimed_worktree_needs_retention(a)
            || (a.source.as_ref().is_some_and(|s| s.worktree.is_some())
                && a.result
                    .as_ref()
                    .is_some_and(|h| h.source.pushed.is_some() && h.claim.is_some()))
    })
}
impl Recovery<'_> {
    async fn readopt(&self, attempt: Uuid) -> Result<Option<Readopted>> {
        let Some(session) = self.backend.sessions.get(&self.ctx.node_id) else {
            return Ok(None);
        };
        Box::pin(readopt_running(
            &self.worker,
            &self.cfg,
            attempt,
            session.boot_id,
        ))
        .await
    }
    /// Tells the server why a launched attempt was interrupted. An attempt that never launched
    /// (no host or result recorded) gets no notice: nothing of it was interrupted, and its
    /// launch failure was declined (`aq_node_service::LaunchFailure`).
    async fn notify(&self, attempt: Uuid) {
        match self.launched(attempt) {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => tracing::warn!(%attempt, "handoff notice: {e:#}"),
        }
        let notice = HandoffNotice {
            schema_version: 1,
            attempt_id: attempt,
            reason: restart_reason(&self.ctx, attempt),
        };
        if !self.backend.notified.lock().unwrap().contains(&attempt) {
            match self.link.handoff(&notice).await {
                Ok(()) => drop(self.backend.notified.lock().unwrap().insert(attempt)),
                Err(e) => tracing::warn!(%attempt, "handoff notice: {e:#}"),
            }
        }
    }

    fn launched(&self, attempt: Uuid) -> Result<bool> {
        let _held = lock_recovery_scope(&self.cfg)?;
        let root = self.cfg.state_dir.join("journal");
        let journal = Journal::open(&root, self.worker.node_id, self.cfg.capacity.clone())?;
        let recorded =
            (journal.state().attempts.get(&attempt)).context("native recovery attempt absent")?;
        Ok(launched(recorded))
    }

    async fn one(&self, attempt: Uuid) -> Result<RecoverOutcome> {
        // A predecessor parked on an owner wait reports its retained suspension; it is
        // not restarted, so it gets no restart handoff notice.
        match aq_worker::native::runner::resume_owner_wait(&self.worker, &self.cfg, attempt).await {
            Ok(true) => return Ok(RecoverOutcome::Reported),
            Ok(false) => {}
            Err(error) => {
                let reason = held_attempt("owner_wait_parking", attempt);
                return Ok(RecoverOutcome::Held(format!("{reason}: {error:#}")));
            }
        }
        // Resume retained parking before re-adoption or salvage can touch the predecessor.
        let _readopted = self.readopt(attempt).await?;
        if _readopted.is_none() {
            self.notify(attempt).await;
            forget_agent_channel(&self.cfg, attempt);
        }
        let (binding, frozen_output, source_unknown, stopped, worktree_pending) = {
            let _held = lock_recovery_scope(&self.cfg)?;
            let root = self.cfg.state_dir.join("journal");
            let capacity = self.cfg.capacity.clone();
            let journal = Journal::open(&root, self.worker.node_id, capacity)?;
            let recorded = (journal.state().attempts.get(&attempt))
                .context("native recovery attempt absent")?;
            let binding = recorded
                .source
                .as_ref()
                .filter(|s| s.worktree.is_none())
                .and_then(|s| s.manifest.as_ref())
                .map(|m| m.source.clone());
            let source_unknown = source_retention_unknown(recorded);
            let frozen_output = !source_unknown
                && (recorded.result.as_ref())
                    .is_some_and(|h| h.report.is_none() && h.source.export.is_some());
            let stopped = recorded
                .native_host
                .as_ref()
                .is_some_and(|h| h.stopped.is_some())
                && recorded.result.as_ref().is_none_or(|h| h.receipt.is_none());
            (
                binding,
                frozen_output,
                source_unknown,
                stopped,
                claimed_worktree_needs_retention(recorded),
            )
        };
        if worktree_pending {
            // The retained checkout must survive a refused publication, and an old
            // source-retry hold must not prevent the new source reconciliation path.
            // The supervisor retries under the slot's normal recovery backoff.
            return self.recover(attempt, false, false).await;
        }
        // R4: keep the salvage future small when the retry state owns it.
        let recover = Box::pin(async {
            if !source_unknown && let Some(binding) = binding {
                let git = self.cfg.git_client(&self.worker)?;
                tokio::task::spawn_blocking(move || {
                    git.registering(&binding, || git.validate_binding(&binding))
                })
                .await?
                .with_context(|| format!("register the repository of attempt {attempt}"))?;
            }
            self.recover(attempt, frozen_output, !source_unknown).await
        });
        // Missing provider telemetry does not change a retained physical stop. Apply
        // the same durable retry policy to interrupted salvage as to failed live capture.
        if source_unknown || (stopped && !frozen_output) {
            source_retries(
                &self.cfg.state_dir,
                attempt,
                self.backend.source_pass_limit(self.ctx.node_id),
                recover,
                // R4: keep the native control exchange off the slot's stack.
                Box::pin(self.source_attempt_released(attempt)),
            )
            .await
        } else {
            recover.await
        }
    }

    async fn source_attempt_released(&self, attempt: Uuid) -> Result<bool> {
        stopped_attempt_released(&self.cfg, &self.worker, attempt).await
    }

    async fn recover(
        &self,
        attempt: Uuid,
        frozen_output: bool,
        allow_terminal_detach: bool,
    ) -> Result<RecoverOutcome> {
        if frozen_output {
            return Ok(Box::pin(detach::confirm(
                &self.cfg,
                &self.worker,
                &self.link,
                attempt,
            ))
            .await);
        }
        // R4: boxed (as are the recovery futures inside): about 78 KiB inline.
        let salvaged = Box::pin(salvage_interrupted(&self.worker, &self.cfg, attempt)).await;
        if allow_terminal_detach
            && let Some(refusal) = salvaged
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<aq_node_git::PublicationRefused>())
        {
            ensure!(
                refusal.attempt == attempt,
                "publication refusal names a different attempt"
            );
            return Ok(Box::pin(detach::confirm(
                &self.cfg,
                &self.worker,
                &self.link,
                attempt,
            ))
            .await);
        }
        if let Some((proof, why)) = unproven(&salvaged) {
            return self.unproven_attempt(attempt, proof, why).await;
        }
        disposition(attempt, salvaged)
    }
    async fn unproven_attempt(
        &self,
        attempt: Uuid,
        proof: Option<aq_protocol::StopProof>,
        why: String,
    ) -> Result<RecoverOutcome> {
        // R15: a held slot is rechecked, and the proof asked for again. It holds once nothing of
        // the dead guardian is left in the unit, whoever else still runs there. Not a failed
        // pass: what is left may be the agent, which no pass count may give up.
        let Some(proof) = proof else {
            return Ok(RecoverOutcome::Held(why));
        };
        let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) =
            &self.cfg.executor
        else {
            return Ok(RecoverOutcome::Held(why));
        };
        let docker = settings.host.docker_local.clone();
        let stop = async || {
            let mut backend =
                aq_worker::backend::docker_local::DockerLocalBackend::connect_unix(docker).await?;
            stop_attempt_sandboxes(&mut backend, self.worker.node_id, attempt).await
        };
        // R4: boxed, the copy-back and the push are large futures.
        let save = async || Box::pin(push_lost_work(&self.worker, &self.cfg, attempt)).await;
        let post = async |r| self.link.lost_attempt(&r).await;
        let claimed = claimed_attempts(&self.cfg, self.worker.node_id)?.contains(&attempt);

        Ok(release_lost(
            stop,
            save,
            post,
            &self.ctx.state_dir,
            LostAttempt {
                attempt,
                proof,
                claim_unreported: claimed,
                why: &why,
                push_limit: self.backend.source_pass_limit(self.ctx.node_id),
            },
        )
        .await)
    }
}

/// Whether the server confirms it released the slot journal's ended `attempt` (a reconcile
/// under its original IDs answers `Released`). The answer is the proof: no local stop record is
/// needed, so an attempt whose guardian was lost can be confirmed too.
pub(super) async fn stopped_attempt_released(
    cfg: &NativeConfig,
    worker: &WorkerConfig,
    attempt: Uuid,
) -> Result<bool> {
    let request = {
        let _held = lock_recovery_scope(cfg)?;
        let journal = Journal::open(
            &cfg.state_dir.join("journal"),
            worker.node_id,
            cfg.capacity.clone(),
        )?;
        let state = journal.state();
        let a = state
            .attempts
            .get(&attempt)
            .context("native recovery attempt absent")?;
        let host = a
            .native_host
            .as_ref()
            .context("native recovery host absent")?;
        let reservation = &a.reservation;
        Reconcile {
            schema_version: 1,
            operation_id: Uuid::new_v4(),
            identity: state.identity.clone(),
            after_attempt: None,
            limit: 1,
            attempts: vec![ReconcileAttempt {
                binding: reservation.offer.offered.offer.binding.clone(),
                guardian_id: reservation.guardian_id,
                launch_id: reservation.launch_id,
                last_grant_id: Some(host.intent.grant_id),
                journal: JournalEvidence::Recorded {
                    revision: state.revision,
                    digest: canonical_digest(state)?,
                },
            }],
        }
    };
    confirmed_release(&NativeClient::from_config(worker)?, &request).await
}

pub(super) async fn confirmed_release(client: &NativeClient, request: &Reconcile) -> Result<bool> {
    let page = client.reconcile(request).await?;
    if let [ReconcileEntry::Refused { code, .. }] = page.attempts.as_slice() {
        bail!("the server refused to reconcile the attempt: {code:?}");
    }
    Ok(
        matches!(page.attempts.as_slice(), [ReconcileEntry::Current { authority }]
        if matches!(authority.phase, CurrentPhase::Released { .. })),
    )
}

pub(super) fn disposition(
    attempt: Uuid,
    salvaged: Result<SalvageDisposition>,
) -> Result<RecoverOutcome> {
    // The server released this attempt (its task was cancelled as the agent finished):
    // its result can never be recorded. Leave it for the archive instead of retrying
    // forever, which kept the slot from taking any other work.
    let released = |e: &anyhow::Error| {
        (e.downcast_ref::<aq_worker::native::http::HttpStatus>())
            .is_some_and(|s| s.0 == reqwest::StatusCode::GONE)
    };
    if salvaged.as_ref().err().is_some_and(released) {
        tracing::warn!(%attempt, "the server released this attempt and will no longer accept its result");
        return Ok(RecoverOutcome::Released);
    }
    // The server granted this execution and the worker closed it before any launch
    // intent (for example a refused manifest). No host, sandbox or result exists, so
    // nothing can still write for it and holding the slot protects nothing: one such
    // refusal used to take the whole worker out for good. It is archived with the
    // slot's state; a launch that recorded an intent is never released this way.
    if never_launched(&salvaged) {
        tracing::error!(
            %attempt,
            "granted execution was never launched (no launch intent, host or result recorded). \
             Archiving local state and releasing the slot. The server checks for safe claim \
             release after the launch deadline or grant expiry."
        );
        return Ok(RecoverOutcome::Clean);
    }
    Ok(match salvaged? {
        // The reason names its attempt, so `service status` gives the owner the exact
        // recovery command (`hold_code` reads the reason back).
        // A refused copy-back also names its (bounded, printable) path for the owner.
        SalvageDisposition::Unsalvageable(why, path) => RecoverOutcome::Held(match path {
            Some(path) => format!("{}: path {path}", held_attempt(why, attempt)),
            None => held_attempt(why, attempt),
        }),
        SalvageDisposition::Salvaged => RecoverOutcome::Salvaged,
        SalvageDisposition::AlreadyReported
        | SalvageDisposition::NotStarted
        | SalvageDisposition::SourceRetained => RecoverOutcome::Reported,
    })
}
