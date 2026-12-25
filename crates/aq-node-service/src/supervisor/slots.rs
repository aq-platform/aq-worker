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
                let retry = decline.is_ok()
                    && e.downcast_ref::<LinkError>()
                        .is_none_or(|l| l.status >= 500 || matches!(l.status, 401 | 408 | 429));
                tracing::warn!(slot, path = %path.display(), retry, "launch failure decline: {e:#}");
                if retry {
                    continue;
                }
            }
            let _ = std::fs::remove_file(&path);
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
        };
        run.run(&self).await
    }
}

impl SlotRun {
    async fn run<B: SlotBackend, C: ControlSource>(&mut self, shared: &Shared<B, C>) -> bool {
        while !*self.stopping.borrow() {
            // Before recovery and any back-off: the server closes a declined attempt at once.
            shared.send_declines(self.slot).await;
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
        match shared.settle(slot, self.node_id).await {
            Ok(Settlement::Ready | Settlement::Archived) => {
                self.recovery_failures = 0;
                self.hold_deadline = None;
                shared.observe_slot(slot, None);
                SlotAction::Attempt
            }
            Ok(Settlement::Held) => {
                self.recovery_failures = 0;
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
            Ok(Settlement::RetryHeld) => {
                self.recovery_failures = self.recovery_failures.saturating_add(1);
                if self.recovery_failures >= retry.recovery_pass_limit
                    && let Some(why) = shared.sup.layout.held_reason(slot)
                    && let Ok(()) = self.archive_failed_recovery(shared, &why)
                {
                    return SlotAction::Attempt;
                }
                let delay = advance_backoff(&mut self.failures.fault, max);
                self.await_held(shared, Some(delay)).await
            }
            Err(e) => {
                self.recovery_failures = self.recovery_failures.saturating_add(1);
                let ctx = shared.ctx(slot, self.node_id, shared.sup.layout.current(slot));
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
                if self.recovery_failures >= retry.recovery_pass_limit {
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
                    shared.mark_held(slot, &why);
                } else if let Some(why) = retention_hold.or(observation_hold) {
                    shared.observe_slot(slot, Some(&why));
                } else {
                    let _ = std::fs::remove_file(shared.sup.layout.slot_held(slot));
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
                    shared.mark_held(slot, &format!(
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
