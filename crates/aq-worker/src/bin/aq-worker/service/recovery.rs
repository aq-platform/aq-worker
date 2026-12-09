use super::*;
use aq_worker::native::runner::source_retention_unknown;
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
        // A confirmation without a detach intent retains the original hold.
        if pending.is_none()
            && let Some(why) = terminal_retention_hold(&ctx.state_dir)?
        {
            return Ok(RecoverOutcome::Held(why));
        }
        let worker = WorkerConfig::load(&ctx.enrollment)?;
        let cfg = self.native_config(&ctx)?;
        let enrollment = EnrollmentFile::load(&ctx.enrollment)?;
        ensure!(
            enrollment.node_id == ctx.node_id
                && enrollment.node_id == worker.node_id
                && enrollment.server_url == worker.server_url,
            "enrollment scope changed during recovery"
        );
        let link = ServerLink::from_enrollment(&enrollment)?;
        if let Some(binding) = pending {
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
            // A failed recovery names its attempt: a bounded-out hold says which one.
            let recovered = recovery.one(attempt).await;
            match recovered.map_err(|e| e.context(aq_node_service::RecoveringAttempt(attempt)))? {
                held @ RecoverOutcome::Held(_) => return Ok(held),
                RecoverOutcome::Clean => {}
                RecoverOutcome::Reported if outcome != RecoverOutcome::Clean => {}
                next => outcome = next,
            }
        }
        Ok(outcome)
=======
        let recovery = &recovery;
        recover_slot(attempts, |attempt| async move {
            recovery.notify(attempt).await;
            recovery.one(attempt).await
        })
        .await
>>>>>>> refs/remotes/central/main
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
    held: Option<String>,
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
            Ok(RecoverOutcome::Held(why)) => self.held = self.held.take().or(Some(why)),
            Err(e) => self.failed = self.failed.take().or(Some(e)),
            Ok(RecoverOutcome::Clean) => {}
            Ok(RecoverOutcome::Reported) if self.outcome != RecoverOutcome::Clean => {}
            Ok(next) => self.outcome = next,
        }
    }
    pub(super) fn finish(self) -> Result<RecoverOutcome> {
        match (self.held, self.failed) {
            (Some(why), _) => Ok(RecoverOutcome::Held(why)),
            (None, Some(e)) => Err(e),
            (None, None) => Ok(self.outcome),
        }
    }
}

/// Failed recoveries of a `SourceRetentionUnknown` result before it is held (below the
/// supervisor's bound, so this hold, not `recovery_exhausted`, names the cause).
pub(super) const SOURCE_RETRY_BOUND: u32 = aq_node_service::RECOVERY_RETRY_BOUND - 1;

/// Recovery of a result whose source capture or transfer failed live: its `result_source_*`
/// hold names the attempt, and its failed passes are counted in the slot's state (so across
/// restarts too). An error is retried with the supervisor's back-off until the bound, after
/// which the attempt is held as `result_source_retention_failed` instead of retried forever.
pub(super) async fn source_retries(
    state: &Path,
    attempt: Uuid,
    recover: impl Future<Output = Result<RecoverOutcome>> + Send,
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
    let exhausted = |cause| {
        let code = held_attempt("result_source_retention_failed", attempt);
        RecoverOutcome::Held(format!(
            "{code}: {SOURCE_RETRY_BOUND} recovery passes used: {cause}"
        ))
    };
    if passes >= SOURCE_RETRY_BOUND {
        let cause = if last.is_empty() {
            "last pass interrupted"
        } else {
            last
        };
        return Ok(exhausted(cause));
    }
    // Count the pass before any effect, including a process cut during recovery.
    let passes = passes + 1;
    write_private(&file, passes.to_string().as_bytes())?;
    std::fs::File::open(state)?.sync_all()?;
    let e = match recover.await {
        Ok(outcome) => return Ok(outcome),
        Err(e) => e,
    };
    let bounded = |e: &anyhow::Error| -> String {
        let cause = format!("{e:#}");
        let printable = cause.chars().map(|c| if c.is_control() { ' ' } else { c });
        printable.take(240).collect()
    };
    if let Some(RecoveryHold(code, cause)) = e.downcast_ref::<RecoveryHold>() {
        let reason = if code.starts_with("result_source_") {
            held_attempt(code, attempt)
        } else {
            (*code).to_owned()
        };
        let why = format!("{reason}: {}", bounded(cause));
        write_private(&file, format!("{passes}\nheld\n{why}").as_bytes())?;
        std::fs::File::open(state)?.sync_all()?;
        tracing::error!(%attempt, "result source recovery held: {why}");
        return Ok(RecoverOutcome::Held(why));
    }
    if passes < SOURCE_RETRY_BOUND {
        return Err(e);
    }
    let cause = bounded(&e);
    write_private(&file, format!("{passes}\n{cause}").as_bytes())?;
    std::fs::File::open(state)?.sync_all()?;
    Ok(exhausted(&cause))
}

pub(super) fn terminal_retention_hold(current: &Path) -> Result<Option<String>> {
    let Some(attempt) = recover_checkout::terminal_retention::journaled_attempt(current)? else {
        return Ok(None);
    };
    // Layout places the hold beside current. Preserve its reason and operator command.
    let why = std::fs::read_to_string(current.with_file_name("held"))
        .ok()
        .filter(|why| !why.trim().is_empty())
        .unwrap_or_else(|| held_attempt("terminal_retention_journaled", attempt));
    Ok(Some(why))
}
impl Recovery<'_> {
    async fn notify(&self, attempt: Uuid) {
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

    async fn one(&self, attempt: Uuid) -> Result<RecoverOutcome> {
        let (binding, frozen_output, source_unknown) = {
            let _held = lock_recovery_scope(&self.cfg)?;
            let root = self.cfg.state_dir.join("journal");
            let capacity = self.cfg.capacity.clone();
            let journal = Journal::open(&root, self.worker.node_id, capacity)?;
            let recorded = (journal.state().attempts.get(&attempt))
                .context("native recovery attempt absent")?;
            let binding = recorded
                .source
                .as_ref()
                .and_then(|s| s.manifest.as_ref())
                .map(|m| m.source.clone());
            let source_unknown = source_retention_unknown(recorded);
            let frozen_output = !source_unknown
                && (recorded.result.as_ref())
                    .is_some_and(|h| h.report.is_none() && h.source.export.is_some());
            (binding, frozen_output, source_unknown)
        };
        let recover = async {
            if !source_unknown && let Some(binding) = binding {
                let git = self.cfg.git_client(&self.worker)?;
                tokio::task::spawn_blocking(move || {
                    git.registering(&binding, || git.validate_binding(&binding))
                })
                .await?
                .with_context(|| format!("register the repository of attempt {attempt}"))?;
            }
            self.recover(attempt, frozen_output, source_unknown).await
        };
        if source_unknown {
            source_retries(&self.cfg.state_dir, attempt, recover).await
        } else {
            recover.await
        }
    }

<<<<<<< HEAD
    async fn one(&self, attempt: Uuid) -> Result<RecoverOutcome> {
        match aq_worker::native::runner::resume_owner_wait(&self.worker, &self.cfg, attempt).await {
            Ok(true) => return Ok(RecoverOutcome::Reported),
            Ok(false) => {}
            Err(error) => {
                let reason = held_attempt("owner_wait_parking", attempt);
                return Ok(RecoverOutcome::Held(format!("{reason}: {error:#}")));
            }
        }
        self.notify(attempt).await;
        // The worker lists no repositories: the one this attempt's offer named is registered
        // again from the offer, as it was when the attempt began.
        self.register_recorded_source(attempt)
            .await
            .with_context(|| format!("register the repository of attempt {attempt}"))?;
=======
    async fn recover(
        &self,
        attempt: Uuid,
        frozen_output: bool,
        source_unknown: bool,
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
>>>>>>> refs/remotes/central/main
        // R4: boxed (as are the recovery futures inside): about 78 KiB inline.
        let salvaged = Box::pin(salvage_interrupted(&self.worker, &self.cfg, attempt)).await;
        if !source_unknown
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
        let Some(proof) = proof else {
            tracing::error!(%attempt, "recovery held: {why}");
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
        let post = async |r| self.link.lost_attempt(&r).await;
        let claimed = claimed_attempts(&self.cfg, self.worker.node_id)?.contains(&attempt);

        Ok(release_lost(
            stop,
            post,
            &self.ctx.state_dir,
            LostAttempt {
                attempt,
                proof,
                claim_unreported: claimed,
                why: &why,
            },
        )
        .await)
    }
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
        tracing::warn!(%attempt, "the server released this attempt; its unreported result is archived, not retried");
        return Ok(RecoverOutcome::Clean);
    }
    // The server granted this execution and the worker closed it before any launch
    // intent (for example a refused manifest). No host, sandbox or result exists, so
    // nothing can still write for it and holding the slot protects nothing: one such
    // refusal used to take the whole worker out for good. It is archived with the
    // slot's state; a launch that recorded an intent is never released this way.
    if never_launched(&salvaged) {
        tracing::error!(%attempt, "granted execution was never launched (no launch intent, host or result recorded): its state is archived and the slot released. The worker cannot report this closure yet, so the server keeps the attempt and its task until an operator settles it");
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
        SalvageDisposition::AlreadyReported | SalvageDisposition::NotStarted => {
            RecoverOutcome::Reported
        }
    })
}
