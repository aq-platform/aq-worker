use super::*;

enum SlotAction {
    Attempt,
    Retry,
    Stop,
    Retire,
}

struct SlotRun {
    slot: u32,
    node_id: Uuid,
    stopping: watch::Receiver<bool>,
    pause: watch::Receiver<bool>,
    failures: Failures,
    // A held attempt reports during its delay. If it cannot stay up, wait here.
    resume: tokio::time::Instant,
    holds: bool,
    /// Failed recoveries in a row.
    recovery_failures: u32,
    hold_deadline: Option<tokio::time::Instant>,
    /// The server's release order the last settle pass began with.
    release: Option<String>,
    /// The server build the recovery failures were counted under.
    server_build: Option<String>,
}

impl<B: SlotBackend, C: ControlSource> Shared<B, C> {
    /// Kept until the server answers it (`send_declines`), across a server outage and a
    /// service restart.
    fn keep_decline(&self, slot: u32, decline: &WorkerDecline) {
        let dir = self.sup.layout.slot_declines(slot);
        let kept = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(anyhow::Error::from)
            .and_then(|()| {
                let path = dir.join(format!("{}.json", decline.attempt_id));
                write_private(&path, &serde_json::to_vec(decline)?)
            });
        if let Err(e) = kept {
            tracing::warn!(slot, attempt_id = %decline.attempt_id, "decline not kept: {e:#}");
        }
    }

    /// Sends every kept decline of `slot`. One the server answered (accepted, or refused
    /// because the attempt is granted, unknown or another node's) is done; one that did not
    /// reach the server is kept for the next pass.
    pub(super) async fn send_declines(&self, slot: u32) {
        let Ok(entries) = std::fs::read_dir(self.sup.layout.slot_declines(slot)) else {
            return;
        };
        for path in entries.flatten().map(|e| e.path()) {
            let read = std::fs::read(&path).map_err(anyhow::Error::from);
            let decline = read.and_then(|b| Ok(serde_json::from_slice::<WorkerDecline>(&b)?));
            let sent = match &decline {
                Ok(decline) => self.sup.control.decline(slot, decline).await,
                Err(e) => Err(anyhow::anyhow!("unreadable kept decline: {e:#}")),
            };
            if let Err(e) = &sent {
                let retry = decline.is_ok() && unanswered(e);
                tracing::warn!(slot, path = %path.display(), retry, "launch failure decline: {e:#}");
                if retry {
                    continue;
                }
            }
            let _ = std::fs::remove_file(&path);
        }
    }

    /// Queues a report of each commit `ctx`'s attempts kept on this node instead of pushing it,
    /// from the disposition records in `current`, before that is archived.
    pub(super) fn queue_kept(&self, ctx: &SlotContext) {
        let queued = || -> Result<()> {
            for entry in std::fs::read_dir(&ctx.state_dir)? {
                let path = entry?.path();
                let name = (path.file_name()).map(|n| n.to_string_lossy().into_owned());
                if !name.is_some_and(|n| {
                    n.ends_with(owed_push::KEPT_RECORD) || n == TERMINAL_RETENTION_RELEASED
                }) {
                    continue;
                }
                let record: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
                let text = |field: &str| record[field].as_str().map(str::to_owned);
                let report = KeptPushReport {
                    schema_version: 1,
                    attempt_id: (record["attempt_id"].as_str())
                        .context("a kept commit names its attempt")?
                        .parse()?,
                    reference: text("reference"),
                    commit: text("commit"),
                    reason: (text("refusal").or_else(|| text("disposition")))
                        .unwrap_or_default()
                        .chars()
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .take(1024)
                        .collect(),
                };
                let dir = self.sup.layout.slot_kept(ctx.slot);
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&dir)?;
                let file = dir.join(format!("{}.json", report.attempt_id));
                write_private(&file, &serde_json::to_vec(&report)?)?;
            }
            Ok(())
        };
        if let Err(e) = queued() {
            tracing::warn!(
                slot = ctx.slot,
                "kept commit not queued for the server: {e:#}"
            );
        }
    }

    /// Sends every queued kept-commit report of `slot`; one the server did not answer stays for
    /// the next pass. A 404 is a server without the route: this one refuses otherwise.
    pub(super) async fn send_kept(&self, slot: u32) {
        let Ok(entries) = std::fs::read_dir(self.sup.layout.slot_kept(slot)) else {
            return;
        };
        for path in entries.flatten().map(|e| e.path()) {
            let read = std::fs::read(&path).map_err(anyhow::Error::from);
            let report = read.and_then(|b| Ok(serde_json::from_slice::<KeptPushReport>(&b)?));
            let sent = match &report {
                Ok(report) => self.sup.control.kept_push(slot, report).await,
                Err(e) => Err(anyhow::anyhow!("unreadable kept-commit report: {e:#}")),
            };
            if let Err(e) = &sent {
                let missing = e
                    .downcast_ref::<LinkError>()
                    .is_some_and(|l| l.status == 404);
                let retry = report.is_ok() && (missing || unanswered(e));
                tracing::warn!(slot, path = %path.display(), retry, "kept-commit report: {e:#}");
                if retry {
                    continue;
                }
            }
            let _ = std::fs::remove_file(&path);
        }
    }

    /// Answers a release order (`order`, seen before the pass) that did not free the slot.
    fn note_release_held(&self, ctx: &SlotContext, order: &str, why: &str) {
        let note = format!("{order}\n{why}");
        if let Err(e) = write_private(&ctx.state_dir.join(RELEASE_HELD), note.as_bytes()) {
            tracing::warn!(slot = ctx.slot, "held release not recorded: {e:#}");
        }
    }

    async fn await_enrollment(
        &self,
        slot: u32,
        stopping: &mut watch::Receiver<bool>,
    ) -> Option<Uuid> {
        let retry = &self.sup.config.retry;
        let mut delay = Duration::from_millis(retry.fault_backoff_start_ms);
        let maximum = Duration::from_millis(retry.fault_backoff_max_ms);
        let enrollment = self.sup.layout.slot_enrollment(slot);
        loop {
            match EnrollmentFile::load(&enrollment) {
                Ok(f) => return Some(f.node_id),
                Err(e) => tracing::error!(slot, "slot waits for its enrollment: {e:#}"),
            }
            if !back_off(stopping, &mut delay, maximum).await {
                return None;
            }
        }
    }

    pub(super) async fn slot_loop(self: Arc<Self>, slot: u32) -> bool {
        let resume = tokio::time::Instant::now();
        let mut stopping = self.stopping.subscribe();
        let pause = self.pause.tx.subscribe();
        let Some(node_id) = self.await_enrollment(slot, &mut stopping).await else {
            return false;
        };
        self.observe_archived_recovery(slot);
        let mut run = SlotRun {
            slot,
            node_id,
            stopping,
            pause,
            failures: Failures::new(&self.sup.config.retry),
            resume,
            holds: true,
            recovery_failures: 0,
            hold_deadline: None,
            release: None,
            server_build: None,
        };
        run.run(&self).await
    }
}

/// Whether the server gave no lasting answer to a kept report: it is sent again.
fn unanswered(e: &anyhow::Error) -> bool {
    e.downcast_ref::<LinkError>()
        .is_none_or(|l| l.status >= 500 || matches!(l.status, 401 | 408 | 429))
}

impl SlotRun {
    async fn run<B: SlotBackend, C: ControlSource>(&mut self, shared: &Shared<B, C>) -> bool {
        while !*self.stopping.borrow() {
            // Before recovery and any back-off: the server closes a declined attempt at once.
            shared.send_declines(self.slot).await;
            shared.send_kept(self.slot).await;
            match self.next_action(shared).await {
                SlotAction::Retire => return true,
                SlotAction::Stop => return false,
                SlotAction::Retry => continue,
                SlotAction::Attempt => {}
            }
            let remaining = self.remaining();
            if !self.holds && !wait(&mut self.stopping, remaining).await {
                return false;
            }
            let result = shared
                .attempt(self.slot, self.node_id, self.remaining())
                .await;
            if !self.record(shared, result) {
                return false;
            }
        }
        false
    }

    fn remaining(&self) -> Duration {
        self.resume
            .saturating_duration_since(tokio::time::Instant::now())
    }

    async fn next_action<B: SlotBackend, C: ControlSource>(
        &mut self,
        shared: &Shared<B, C>,
    ) -> SlotAction {
        match self.settle(shared).await {
            SlotAction::Attempt => self.await_capacity(shared).await,
            other => other,
        }
    }

    async fn settle<B: SlotBackend, C: ControlSource>(
        &mut self,
        shared: &Shared<B, C>,
    ) -> SlotAction {
        let slot = self.slot;
        let retry = &shared.sup.config.retry;
        let max = Duration::from_millis(retry.fault_backoff_max_ms);
        let ctx = shared.ctx(slot, self.node_id, shared.sup.layout.current(slot));
        self.release = release_order(&ctx.state_dir);
        if let Some(build) = shared.sup.control.server_build() {
            // As the counts kept in `current`: a new server may have fixed the cause.
            if (self.server_build.replace(build.clone())).is_some_and(|old| old != build) {
                self.recovery_failures = 0;
            }
        }
        let settled = shared.settle(slot, self.node_id).await;
        // A pass that failed while the agent still runs (the server was unreachable, say) uses
        // up nothing: only a slot without a running agent is given up.
        let alive = shared.sup.backend.host_alive(&ctx);
        let failed = u32::from(!alive);
        if let Ok(Settlement::Unconfirmed(why)) = &settled {
            self.recovery_failures = self.recovery_failures.saturating_add(failed);
            if self.recovery_failures < shared.recovery_pass_limit() {
                shared.mark_retrying(slot, why);
            } else {
                shared.mark_held(slot, why);
            }
        }
        if let Some(order) = &self.release {
            match &settled {
                // A retried push frees a released slot by itself, at the latest at the pass limit:
                // the order is still being carried out.
                Ok(Settlement::Ready | Settlement::Archived | Settlement::RetryHeld) => {}
                Ok(_) => {
                    let why = shared.sup.layout.held_reason(slot).unwrap_or_default();
                    shared.note_release_held(&ctx, order, &why);
                }
                Err(e) => shared.note_release_held(&ctx, order, &format!("{e:#}")),
            }
        }
        match settled {
            Ok(Settlement::Ready | Settlement::Archived) => {
                self.recovery_failures = 0;
                self.hold_deadline = None;
                shared.observe_slot(slot, None);
                SlotAction::Attempt
            }
            Ok(Settlement::OwnerWaitHeld) => {
                self.recovery_failures = 0;
                self.hold_deadline = None;
                self.await_held(shared, None).await
            }
            Ok(Settlement::Held) => {
                self.recovery_failures = 0;
                if alive {
                    // The limit starts once the agent has ended.
                    self.hold_deadline = None;
                    return self.await_held(shared, None).await;
                }
                let now = tokio::time::Instant::now();
                let deadline = *self
                    .hold_deadline
                    .get_or_insert_with(|| now + Duration::from_millis(retry.recovery_hold_max_ms));
                if now >= deadline {
                    if let Some(why) = shared.sup.layout.held_reason(slot)
                        && self.archive_failed_recovery(shared, &why).is_ok()
                    {
                        return SlotAction::Attempt;
                    }
                    // An archive I/O failure must retain custody. Recheck after the
                    // ordinary fault delay before trying the already-expired limit again.
                    self.hold_deadline = None;
                    let next = self.await_held(shared, Some(max)).await;
                    self.hold_deadline = Some(deadline);
                    return next;
                }
                self.await_held(shared, None).await
            }
            Ok(outcome @ (Settlement::RetryHeld | Settlement::Unconfirmed(_))) => {
                if matches!(outcome, Settlement::RetryHeld) {
                    self.recovery_failures = self.recovery_failures.saturating_add(failed);
                }
                // A released slot's owed push ends by its own count (`unkept_push`).
                if self.release.is_none()
                    && self.recovery_failures >= shared.recovery_pass_limit()
                    && let Some(why) = shared.sup.layout.held_reason(slot)
                    && let Ok(()) = self.archive_failed_recovery(shared, &why)
                {
                    return SlotAction::Attempt;
                }
                let delay = advance_backoff(&mut self.failures.fault, max);
                self.await_held(shared, Some(delay)).await
            }
            Err(e) => {
                self.recovery_failures = self.recovery_failures.saturating_add(failed);
                let unconfirmed = shared
                    .sup
                    .backend
                    .unconfirmed_retention(&ctx)
                    .ok()
                    .flatten();
                let retention_hold = shared
                    .sup
                    .layout
                    .held_reason(slot)
                    .filter(|why| why.starts_with("result_source_retention_failed"));
                let observation_hold = shared
                    .sup
                    .layout
                    .held_reason(slot)
                    .filter(|why| why.starts_with("observation_refusal:"));
                if self.recovery_failures >= shared.recovery_pass_limit() {
                    let why = if let Some(attempt) = unconfirmed {
                        retention_failure_reason(
                            attempt,
                            &format!(
                                "{} recoveries failed, the last: {e:#}",
                                self.recovery_failures
                            ),
                        )
                    } else if retention_hold.is_some() {
                        retention_failure_reason(
                            shared.known_attempt(&ctx, Some(&e)),
                            &format!(
                                "{} recoveries failed, the last: {e:#}",
                                self.recovery_failures
                            ),
                        )
                    } else if let Some(why) = &observation_hold {
                        format!(
                            "{why}; recovery exhausted after {} passes",
                            self.recovery_failures
                        )
                    } else {
                        let attempt = shared.known_attempt(&ctx, Some(&e));
                        let e = if attempt.is_nil() {
                            e
                        } else {
                            e.context(RecoveringAttempt(attempt))
                        };
                        exhausted_reason(&e, self.recovery_failures)
                    };
                    return match self.archive_failed_recovery(shared, &why) {
                        Ok(()) => SlotAction::Attempt,
                        Err(_) => self.await_held(shared, None).await,
                    };
                }
                if let Some(attempt) = unconfirmed {
                    let why = retention_failure_reason(attempt, &format!("{e:#}"));
                    shared.mark_retrying(slot, &why);
                } else {
                    if retention_hold.is_none() && observation_hold.is_none() {
                        let _ = std::fs::remove_file(shared.sup.layout.slot_held(slot));
                    }
                    shared.observe_slot(slot, Some("recovery_retry"));
                }
                tracing::warn!(
                    slot,
                    failures = self.recovery_failures,
                    "recovery failed, retrying in {}s: {e:#}",
                    self.failures.fault.as_secs()
                );
                if !back_off(&mut self.stopping, &mut self.failures.fault, max).await {
                    return SlotAction::Stop;
                }
                SlotAction::Retry
            }
        }
    }

    fn archive_failed_recovery<B: SlotBackend, C: ControlSource>(
        &mut self,
        shared: &Shared<B, C>,
        reason: &str,
    ) -> Result<()> {
        let ctx = shared.ctx(
            self.slot,
            self.node_id,
            shared.sup.layout.current(self.slot),
        );
        if let Err(error) = shared.archive_reconciliation(&ctx, reason) {
            tracing::warn!(slot = self.slot, %error, "could not archive attempt for reconciliation");
            shared.mark_held(self.slot, reason);
            return Err(error);
        }
        self.recovery_failures = 0;
        self.hold_deadline = None;
        shared.observe_slot(self.slot, None);
        Ok(())
    }

    /// A held slot waits for its recheck: an operator's recorded handoff, the sandbox runtime
    /// reconnecting, or the timer. Recovery then decides again whether it can take work.
    async fn await_held<B: SlotBackend, C: ControlSource>(
        &mut self,
        shared: &Shared<B, C>,
        retry_delay: Option<Duration>,
    ) -> SlotAction {
        let ctx = shared.ctx(
            self.slot,
            self.node_id,
            shared.sup.layout.current(self.slot),
        );
        let backend = &*shared.sup.backend;
        let mut watch =
            HeldWatch::new(retry_delay.is_none() && backend.runtime_available(&ctx).await);
        if !await_recheck(
            &shared.sup.layout.recovery_recorded(self.slot),
            &mut watch,
            (backend, &ctx),
            &mut self.stopping,
            retry_delay,
            self.hold_deadline,
            self.release.as_deref(),
        )
        .await
        {
            return SlotAction::Stop;
        }
        SlotAction::Retry
    }

    async fn await_capacity<B: SlotBackend, C: ControlSource>(
        &mut self,
        shared: &Shared<B, C>,
    ) -> SlotAction {
        loop {
            if self.slot > *shared.target.borrow() {
                return SlotAction::Retire;
            }
            if *self.stopping.borrow() {
                return SlotAction::Stop;
            }
            let mut target = shared.target.subscribe();
            let paused = *self.pause.borrow();
            let ready = async {
                match paused {
                    true => std::future::pending().await,
                    false => shared.sup.backend.ready(self.node_id).await,
                }
            };
            tokio::select! { _ = ready => return SlotAction::Attempt, _ = self.pause.changed() => {}, _ = self.stopping.changed() => {}, _ = target.changed() => {} }
        }
    }

    fn record<B: SlotBackend, C: ControlSource>(
        &mut self,
        shared: &Shared<B, C>,
        result: Result<AttemptOutcome>,
    ) -> bool {
        let slot = self.slot;
        match result {
            Ok(AttemptOutcome::AttemptStopped) => {
                (self.failures, self.holds) = (Failures::new(&shared.sup.config.retry), true);
            }
            Ok(AttemptOutcome::Paused) => self.holds = true,
            Ok(AttemptOutcome::ShutdownBeforeAdmission) => return false,
            Err(e) if !self.remaining().is_zero() => {
                self.holds = false;
                tracing::warn!(
                    slot,
                    "the slot could not stay up while it waited; it waits {}s without reporting: {e:#}",
                    self.remaining().as_secs()
                );
            }
            Err(e) => {
                if let Some(decline) = LaunchFailure::decline(&e) {
                    shared.keep_decline(slot, &decline);
                }
                let text = format!("{e:#}");
                if e.chain()
                    .any(|cause| cause.to_string().starts_with("observation_refusal:"))
                {
                    let ctx = shared.ctx(slot, self.node_id, shared.sup.layout.current(slot));
                    let attempt = shared.known_attempt(&ctx, Some(&e));
                    shared.mark_retrying(slot, &format!(
                        "observation_refusal: attempt {attempt}: upload recovery window exhausted"
                    ));
                }
                let kind = FailureKind::of(&text);
                let delay = self.failures.pause(kind, &shared.sup.config.retry);
                tracing::warn!(
                    slot,
                    ?kind,
                    "attempt failed, retrying in {}s: {text}",
                    delay.as_secs()
                );
                // The server answered (a refusal, not a lost reply): recovery reads this.
                if ["returned 4", "returned 503"]
                    .iter()
                    .any(|s| text.contains(&format!("native endpoint {s}")))
                {
                    let _ = write_private(
                        &shared.sup.layout.current(slot).join(SERVER_REFUSED),
                        text.as_bytes(),
                    );
                }
                self.resume = tokio::time::Instant::now() + delay;
            }
        }
        true
    }
}
