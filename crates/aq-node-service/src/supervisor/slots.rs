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
}

impl<B: SlotBackend, C: ControlSource> Shared<B, C> {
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
        let mut run = SlotRun {
            slot,
            node_id,
            stopping,
            pause,
            failures: Failures::new(&self.sup.config.retry),
            resume,
            holds: true,
            recovery_failures: 0,
        };
        run.run(&self).await
    }
}

impl SlotRun {
    async fn run<B: SlotBackend, C: ControlSource>(&mut self, shared: &Shared<B, C>) -> bool {
        while !*self.stopping.borrow() {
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
            Ok(Settlement::Ready) => {
                self.recovery_failures = 0;
                shared.observe_slot(slot, None);
                SlotAction::Attempt
            }
            Ok(Settlement::Held) => {
                self.recovery_failures = 0;
                self.await_held(shared, None).await
            }
            Ok(Settlement::RetryHeld) => {
                self.recovery_failures = 0;
                let delay = advance_backoff(&mut self.failures.fault, max);
                self.await_held(shared, Some(delay)).await
            }
            Err(e) => {
                self.recovery_failures = self.recovery_failures.saturating_add(1);
                if self.recovery_failures >= retry.recovery_pass_limit {
                    // Bounded: a specific, recorded reason instead of `recovery_retry` for
                    // good. Like any hold it keeps the slot's state and the attempt's
                    // sandbox (settle archived and released nothing), and is rechecked.
                    shared.mark_held(slot, &exhausted_reason(&e, self.recovery_failures));
                    return self.await_held(shared, None).await;
                }
                let _ = std::fs::remove_file(shared.sup.layout.slot_held(slot));
                shared.observe_slot(slot, Some("recovery_retry"));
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
                let text = format!("{e:#}");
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
