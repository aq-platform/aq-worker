use super::*;
use crate::native::runner::parking::{LiveParking, ParkingHeld};
use crate::native::{
    launch::{LocalPhaseHost, PhaseControlRelay},
    result::{ResultStopCause, StoppedCustody, UnclaimedRetention, UnclaimedStop},
    runner::{
        profile::TerminalProfile,
        publish_output::{ControlPublisher, OutputPublisher},
    },
};
use crate::sandbox_driver::completion::{self, Wait};
use crate::transfer_client::TransferClient;
use aq_session_host::terminal_io::QualifiedClock;
use std::time::Duration;

/// The service stopped while this attempt's host ran: the host was left running for the
/// next service start to re-adopt. Nothing was stopped or reported.
#[derive(Debug)]
pub struct Detached(pub Uuid);
impl std::fmt::Display for Detached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "attempt {} left running for re-adoption", self.0)
    }
}
impl std::error::Error for Detached {}

/// A stop without a result claim whose worktree source was retained centrally: the
/// checkpoint commit pushed to the attempt's task branch and confirmed by the server's
/// terminal-retention receipt, with the stop's process outcome (never Success).
#[derive(Debug)]
pub struct UnclaimedStopReport {
    pub outcome: aq_admission::transport::ProcessOutcome,
    pub retained: UnclaimedRetention,
    pub final_message: aq_handoff_note::final_message::PostStatus,
}
/// The unclaimed stop's worktree source could not be retained. The attempt keeps its
/// stopped state (and any sandbox), so the slot stays held and recovery retries.
#[derive(Debug)]
pub struct UnclaimedRetentionFailed(pub Uuid);
impl UnclaimedStopReport {
    /// The executor's record of the stop it reports without a claim.
    pub fn record(&self) {
        tracing::warn!(
            attempt_id = %self.retained.attempt_id,
            outcome = ?self.outcome,
            head = %self.retained.head.hex,
            final_message = ?self.final_message,
            pushed = ?self.retained.pushed,
            terminal_retention = %self.retained.terminal_retention.id.as_str(),
            "stopped without a result claim; retained head reported"
        );
    }
}
impl std::fmt::Display for UnclaimedRetentionFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "result_source_retention_failed: attempt {} ended without a result claim and its worktree source was not retained; the slot stays held for recovery",
            self.0
        )
    }
}
impl std::error::Error for UnclaimedRetentionFailed {}

/// Parking retains separate custody and must never authorize result-claim cleanup.
#[derive(Debug)]
pub(crate) enum DriveOutcome {
    Reported,
    Unclaimed(Box<UnclaimedStopReport>),
    Parked,
}

#[derive(Default)]
pub(crate) struct DriveOptions {
    pub(crate) transfer: Option<TransferClient>,
    pub(crate) clock: Option<QualifiedClock>,
    pub(crate) local_renewal: bool,
    pub(crate) pre_stop: Option<PreStop>,
<<<<<<< HEAD
    pub(crate) lifecycle: Option<LiveParking>,
=======
    pub(crate) parking: Option<crate::native::runner::parking::Parking>,
    /// After the physical stop of an attempt without a result claim and before its worktree
    /// is retained (docker-local: copy the stopped sandbox's work back).
    pub(crate) before_unclaimed_retention: Option<PreStop>,
>>>>>>> refs/remotes/central/main
}
#[derive(Debug)]
pub(crate) enum DriveDisposition {
    Completed,
    Parked,
}

pub(crate) struct RunningHost {
    pipeline: Arc<InputPipeline>,
    host: LocalPhaseHost,
    deadline_ns: u64,
}
enum Observed {
    Stopping(ResultStopCause),
    Parking(Result<()>),
}
struct Observation {
    control: Option<PhaseControlRelay>,
    clock: Option<QualifiedClock>,
    result_enabled: bool,
    local_renewal: bool,
    gate_pending: bool,
}
impl RunningHost {
    pub(crate) fn new(
        pipeline: Arc<InputPipeline>,
        host: LocalPhaseHost,
        deadline_ns: u64,
    ) -> Self {
        Self {
            pipeline,
            host,
            deadline_ns,
        }
    }
    pub(crate) async fn drive(
        self,
        relay: RelayHttp,
        mut shutdown: watch::Receiver<bool>,
        options: DriveOptions,
<<<<<<< HEAD
    ) -> Result<DriveDisposition> {
=======
    ) -> Result<DriveOutcome> {
>>>>>>> refs/remotes/central/main
        let mut state = Observation {
            control: None,
            clock: options.clock,
            result_enabled: options.transfer.is_some(),
            local_renewal: options.local_renewal,
            gate_pending: false,
        };
<<<<<<< HEAD
        let operation = self
            .observe(relay, &mut shutdown, &mut state, options.lifecycle)
            .await;
=======
        // The guardian's first local permit already runs during setup. Renew
        // independently of Started HTTP, gate observation and result polling.
        let driver_dir = self.host.claude_driver_dir();
        let mut mail = self
            .pipeline
            .open_mail(&self.host)
            .inspect_err(|_| tracing::warn!("attempt mail journal unavailable"))
            .ok();
        let mail_shutdown = shutdown.clone();
        let stops_on_shutdown = !options.local_renewal;
        let operation = tokio::select! {
            result = self.observe(relay, &mut shutdown, &mut state, options.parking) => result,
            error = completion::watch_driver(driver_dir.as_deref(), self.host.attempt_id()) => Err(error),
            () = async {
                let Some(mail) = &mut mail else { return std::future::pending::<()>().await; };
                mail.run_inbox(|| {
                    if (*mail_shutdown.borrow() && stops_on_shutdown) || crate::native::http::boot_ns().map_or(true, |now| now >= self.deadline_ns) {
                        crate::native::runner::sandbox::mail::AttemptInput::Rejecting
                    } else { self.host.mail_input() }
                }).await;
            } => unreachable!(),
            () = renew_permit(self.host.renewal_interval().unwrap_or(Duration::from_secs(30)), |sequence| {
                let renewed = self.host.renew_local(sequence);
                if let Err(error) = &renewed {
                    tracing::warn!(attempt_id = %self.host.attempt_id(), sequence, "local host permit renewal refused: {error:#}");
                }
                // A stop for an expired permit names this (recovery's salvage note).
                if let Some(dir) = &driver_dir {
                    crate::native::launch::record_permit_renewal(dir, sequence, &renewed);
                }
            }), if options.local_renewal => unreachable!(),
        };
        let operation = match operation {
            Ok(Observed::Parking(result)) => return result.map(|()| DriveOutcome::Parked),
            Ok(Observed::Stopping(cause)) => Ok(cause),
            Err(error) => Err(error),
        };
        // P16: a host this worker renews locally outlives the worker. A service stop leaves
        // it running, and the next start re-adopts it (service recovery).
        if options.local_renewal && *shutdown.borrow() {
            // The attempt is still Running: replay outstanding mail on readoption.
            self.host.detach_channel()?;
            return Err(Detached(self.host.attempt_id()).into());
        }
>>>>>>> refs/remotes/central/main
        let (mut cause, operation) = match operation {
            Ok(Some(cause)) => (cause, Ok(())),
            Ok(None) => return Ok(DriveDisposition::Parked),
            Err(error) if error.is::<ParkingHeld>() => return Err(error),
            Err(error) => (ResultStopCause::Failure, Err(error)),
        };
        if options.local_renewal
            && matches!(
                cause,
                ResultStopCause::Natural | ResultStopCause::ResultRecorded
            )
        {
            cause = driver_proven_cause(cause, self.host.claude_driver_succeeded());
        }
        // Physical stop normally closes the channel. Keep its existing owner until
        // retention and the best-effort comment have finished; no new authority.
        let comment_channel = self.host.take_stopped_comment_channel()?;
        let intake = tokio::select! {
            stopped = completion::bounded(driver_dir.as_deref(), self.host.attempt_id(),
                Wait::StopReport, self.stop(options.pre_stop)) => stopped?,
            () = async {
                if let Some(mail) = &mut mail {
                    mail.run_inbox(|| crate::native::runner::sandbox::mail::AttemptInput::Rejecting).await;
                } else { std::future::pending::<()>().await; }
            } => unreachable!(),
        };
        if let Some(mail) = &mut mail {
            mail.reject_pending().await;
        }
<<<<<<< HEAD
        operation.map(|()| DriveDisposition::Completed)
=======
        let attempt = self.host.attempt_id();
        completion::bounded_owned(driver_dir, attempt, Wait::SourceRetention, async move {
            // Flush even after an operation error. Preserve the earliest error if the flush also fails.
            let flush = match state.control {
                Some(control) => control.flush_control_receipts().await,
                None => Ok(()),
            };
            let operation = operation.and(flush);
            let stopped = self.report_stopped(state.gate_pending).await;
            let mut unclaimed = if let Some(transfer) = options.transfer {
                self.record_result(
                    cause,
                    &transfer,
                    (stopped, intake),
                    options.before_unclaimed_retention,
                )
                .await?
            } else {
                intake?;
                stopped?;
                None
            };
            if let Some(report) = &mut unclaimed {
                let root = comment_channel
                    .as_ref()
                    .and_then(|c| c.directory().parent())
                    .map(|p| p.to_owned());
                super::super::final_message::complete_report(
                    report,
                    root,
                    self.host.stopped_comment_transcript(),
                )
                .await;
            }
            drop(comment_channel);
            operation.map(|()| match unclaimed {
                Some(report) => DriveOutcome::Unclaimed(Box::new(report)),
                None => DriveOutcome::Reported,
            })
        })
        .await
>>>>>>> refs/remotes/central/main
    }

    async fn observe(
        &self,
        relay_client: RelayHttp,
        shutdown: &mut watch::Receiver<bool>,
        state: &mut Observation,
<<<<<<< HEAD
        lifecycle: Option<LiveParking>,
    ) -> Result<Option<ResultStopCause>> {
=======
        parking: Option<crate::native::runner::parking::Parking>,
    ) -> Result<Observed> {
>>>>>>> refs/remotes/central/main
        let Self {
            pipeline,
            host,
            deadline_ns,
        } = self;
        let (id, deadline_ns) = (host.attempt_id(), *deadline_ns);
        let relay = pipeline.start_phase_output(host, relay_client)?;
        let snapshot = pipeline.snapshot().await?;
        let attempt = snapshot
            .attempts
            .get(&id)
            .context("native Running attempt absent")?;
        let terminal_profile = TerminalProfile::for_attempt(attempt)?;
        let history = attempt.native_host.as_ref().context("native host absent")?;
        tokio::select! {
            // P19: an outage delays the report; it does not stop the running agent.
            receipt = aq_node_service::native_transport::resend_while_unreachable(
                deadline_ns,
                || terminal_profile.report_started(pipeline, id),
                crate::native::http::boot_ns,
            ) => { receipt?; },
            _ = stop_requested(shutdown, deadline_ns) => {
                anyhow::bail!("stop requested while Started publication outcome is unknown");
            }
        }
        state.gate_pending = history
            .intent
            .provisioning
            .as_ref()
            .is_some_and(|p| p.postgres_gate);
        let control = if let Some(clock) = state.clock {
            Some(pipeline.start_phase_control(host, &relay, clock).await?)
        } else {
            None
        };
        state.control = control.clone();
        let controller = control.map(ControlPublisher::start);
<<<<<<< HEAD
        let _publisher = OutputPublisher::start(relay);
        let mut renewals = state.local_renewal.then(Renewals::new);
        let Some(parking) = lifecycle else {
            return self
                .monitor(controller, shutdown, state, &mut renewals)
                .await
                .map(Some);
        };
        let dispatch = parking.dispatch();
        let packet = tokio::select! {
            biased;
            directive = dispatch.observe() => directive,
            outcome = self.monitor(controller, shutdown, state, &mut renewals) => return outcome.map(Some),
        };
        // Once admitted, parking owns stop and publication. The normal result path
        // must not end the predecessor while the parking receipt is outstanding.
        let prepare = async {
            let packet = packet?;
            let snapshot = pipeline.snapshot().await?;
            let endpoint = host.suspension_checkpoint()?;
            Ok::<_, anyhow::Error>((packet, snapshot, endpoint))
        }
        .await
        .map_err(|error| ParkingHeld::new(id, error))?;
        let (packet, snapshot, endpoint) = prepare;
        let attempt = snapshot
            .attempts
            .get(&id)
            .context("native parking attempt absent")
            .map_err(|error| ParkingHeld::new(id, error))?;
        let renew_while_waiting = async {
            if let Some(renewals) = &mut renewals {
                loop {
                    tokio::time::sleep_until(renewals.next_renewal.into()).await;
                    if !host
                        .observe()
                        .is_ok_and(|observation| observation.phase == HostPhase::Running)
                    {
                        break;
                    }
                    renewals.renew(host, deadline_ns);
                }
            }
            std::future::pending::<std::convert::Infallible>().await
        };
        tokio::select! {
            result = parking.park(packet, attempt, endpoint) => result.map(|()| None),
            never = renew_while_waiting => match never {},
        }
=======
        let publisher = OutputPublisher::start(relay);
        let (result_enabled, local_renewal) = (state.result_enabled, state.local_renewal);
        let monitor = async {
            let Some((parking, harness)) = parking.zip(host.suspension_checkpoint()?) else {
                return self
                    .monitor(
                        &publisher,
                        controller.as_ref(),
                        shutdown,
                        result_enabled,
                        local_renewal,
                    )
                    .await
                    .map(Observed::Stopping);
            };
            let mut last = None;
            loop {
                let packet = tokio::select! {
                    outcome = self.monitor(&publisher, controller.as_ref(), shutdown, result_enabled, local_renewal) => {
                        return outcome.map(Observed::Stopping);
                    }
                    packet = crate::hibernation::http::observe_suspension(&parking.transport.client, &parking.binding, last.as_ref()) => packet,
                };
                let id = host.attempt_id();
                let wait = match &packet.body.message {
                    aq_lifecycle_protocol::Message::Suspend(intent) => {
                        intent.continuation.wait.wait_id
                    }
                    _ => unreachable!("observer returned a non-suspension directive"),
                };
                let result = parking
                    .live(pipeline.clone(), harness.clone(), packet.clone())
                    .await;
                match result {
                    Ok(parked) => {
                        let outcome = crate::native::runner::parking::verify_parked(&parked);
                        if outcome.is_ok() {
                            tracing::info!(
                                attempt_id = %id, wait_id = %wait,
                                continuation_id = %parked.report.continuation.continuation_id,
                                parking_message_id = %parked.receipt.message_id,
                                "retained owner-wait parking acknowledged"
                            );
                        }
                        return Ok(Observed::Parking(outcome));
                    }
                    Err(error) => {
                        tracing::warn!(%id, %wait, "owner-wait parking held: {error:#}");
                        if !matches!(harness.fence(), Ok(None)) {
                            return Ok(Observed::Parking(Err(
                                error.context("owner-wait parking held")
                            )));
                        }
                    }
                }
                last = Some(packet);
            }
        };
        tokio::pin!(monitor);
        if state.gate_pending {
            tokio::select! {
                stop = &mut monitor => return stop,
                report = pipeline.report_gate(history) => match report {
                    Ok(()) => state.gate_pending = false,
                    Err(error) => tracing::warn!(%id, %error, "PostgreSQL evidence deferred until stop"),
                }
            }
        }
        monitor.await
>>>>>>> refs/remotes/central/main
    }
    async fn monitor(
        &self,
        publisher: &OutputPublisher,
        controller: Option<&ControlPublisher>,
        shutdown: &mut watch::Receiver<bool>,
<<<<<<< HEAD
        state: &Observation,
        timers: &mut Option<Renewals>,
=======
        result_enabled: bool,
        local_renewal: bool,
>>>>>>> refs/remotes/central/main
    ) -> Result<ResultStopCause> {
        let (pipeline, host, id, deadline_ns) = (
            &self.pipeline,
            &self.host,
            self.host.attempt_id(),
            self.deadline_ns,
        );
<<<<<<< HEAD
        loop {
            // Node-owned (sandboxed) hosts also observe owner cancellation
            // through the node poll; the session host stops the harness.
            if let Some(timers) = timers
                && timers.cancelled(pipeline, id).await
            {
                return Ok(ResultStopCause::Cancelled);
            }
            if let Some(timers) = timers {
                timers.renew(host, deadline_ns);
=======
        let mut next_poll = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            publisher.check()?;
            host.check_observation_upload()?;
            if local_renewal && tokio::time::Instant::now() >= next_poll {
                next_poll = tokio::time::Instant::now() + Duration::from_secs(5);
                match tokio::time::timeout(Duration::from_secs(4), pipeline.poll_cancellation(id))
                    .await
                {
                    Ok(Ok(Some(cancellation))) => {
                        tracing::warn!(attempt_id = %id, %cancellation, "owner cancellation observed; stopping the harness");
                        return Ok(ResultStopCause::Cancelled);
                    }
                    Ok(Ok(None)) => {}
                    _ => tracing::debug!(attempt_id = %id, "cancellation poll unavailable"),
                }
>>>>>>> refs/remotes/central/main
            }
            if controller
                .as_ref()
                .is_some_and(|c| c.authentication_required())
            {
                anyhow::bail!("Codex interactive authentication required; session quarantined");
            }
            let cancelled = *shutdown.borrow();
            if let Some(stop) = loop_stop_cause(
                cancelled,
                || Ok(crate::native::http::boot_ns()? >= deadline_ns),
                || Ok(host.observe()?.phase == HostPhase::Running),
                result_enabled.then(|| pipeline.poll_result_claim(id)),
            )
            .await?
            {
                return Ok(stop);
            }
            tokio::select! {
                _=tokio::time::sleep(Duration::from_millis(250))=>{},
                changed=shutdown.changed()=>{if changed.is_err(){break;}}
            }
        }
        Ok(ResultStopCause::Failure)
    }
    async fn stop(&self, pre_stop: Option<PreStop>) -> Result<Result<()>> {
        // Stop what the host's proof does not cover (the sandbox) first, so the
        // host's short stop grace cannot leave it running behind a Stopped report.
        let outside_stopped = match pre_stop {
            Some(stop) => stop().await,
            None => Ok(()),
        };
        let (pipeline, id) = (&self.pipeline, self.host.attempt_id());
        // Creating this future fences launch/current transport synchronously.
        // Physical cleanup must not wait for a slow local projection fsync.
        let stop = pipeline.stop_phase_host(id);
        let (intake_closed, stopped_physical) =
            tokio::join!(pipeline.close_result_intake(id), stop);
        // Neither a relay error nor an uncertain ACK can bypass real stop.
        match stopped_physical? {
            NativeStopOutcome::StoppedPendingJournal(_) => {
                pipeline.persist_phase_host_stop(id).await?
            }
            NativeStopOutcome::Unknown => {
                pipeline.persist_phase_host_uncertain(id).await?;
                anyhow::bail!("native stop uncertain; retained history requires reconciliation")
            }
        }
        if let Err(error) = outside_stopped {
            // The host is stopped, but a sandbox may still run: never report
            // Stopped (the server then records no stop, so B4 cannot release the
            // task). reconcile-native replays Stopped once the sandbox stop is
            // confirmed.
            pipeline.persist_phase_host_uncertain(id).await?;
            return Err(
                error.context("sandbox stop uncertain; Stopped withheld for reconciliation")
            );
        }
        Ok(intake_closed)
    }
    async fn report_stopped(&self, gate_pending: bool) -> Result<()> {
        let (pipeline, id) = (&self.pipeline, self.host.attempt_id());
        let state = pipeline.snapshot().await?;
        let attempt = state
            .attempts
            .get(&id)
            .context("native stopped attempt absent")?;
        let terminal_profile = TerminalProfile::for_attempt(attempt)?;
        if gate_pending
            && let Some(history) = &attempt.native_host
            && let Err(error) = pipeline.report_gate(history).await
        {
            tracing::warn!(%id, %error, "could not replay retained PostgreSQL evidence");
        }
        // Until it is settled the slot is listed, so the server cannot settle the stopped
        // attempt as if its slot were freed before its source push and result.
        pipeline.finishing().await;
        terminal_profile.report_stopped(pipeline, id).await
    }
    async fn record_result(
        &self,
        cause: ResultStopCause,
        transfer: &TransferClient,
        status: (Result<()>, Result<()>),
        before_unclaimed_retention: Option<PreStop>,
    ) -> Result<Option<UnclaimedStopReport>> {
        let (stopped, intake_closed) = status;
        let (pipeline, id) = (&self.pipeline, self.host.attempt_id());
        if stopped.is_err() {
            let _ = pipeline
                .result_needs_reconciliation(id, aq_agent_result_local::RecoveryCode::StopUnknown)
                .await;
        }
        stopped?;
        intake_closed?;
        let result = match pipeline.retain_stopped_custody(id, cause).await? {
            StoppedCustody::Claimed(result) => result,
            StoppedCustody::Unclaimed(stop) => {
                return self
                    .retain_unclaimed(stop, before_unclaimed_retention)
                    .await
                    .map(Some);
            }
            StoppedCustody::Absent => {
                let _ = pipeline.retain_branch_head_if_pushed(id).await;
                anyhow::bail!("explicit local result claim absent; stopped attempt retained");
            }
        };
        let source = pipeline.retain_result_source(&result, transfer).await;
        if source.is_err() {
            let _ = pipeline
                .result_needs_reconciliation(
                    id,
                    aq_agent_result_local::RecoveryCode::SourceRetentionUnknown,
                )
                .await;
        }
        source?;
        let directory = self.host.claude_driver_dir();
        let report = completion::bounded(
            directory.as_deref(),
            id,
            Wait::NativeUpload,
            pipeline.record_result_report(&result),
        )
        .await;
        if let Err(error) = &report {
            // A retryable refusal that outlasted the resends is `ReportUploadPending`: the
            // journaled report is sent again by the next recovery or restart.
            let code = crate::native::result::report_failure_code(error);
            let _ = pipeline.result_needs_reconciliation(id, code).await;
        }
        report?;
        pipeline.end_result_source(&result).await;
        Ok(None)
    }
    /// A stop without a result claim (natural exit, failure or kill, expiry, a freed slot):
    /// after the physical stop and the Stopped report, and before the slot can be released,
    /// commit the worktree (uncommitted changes included), push it to the attempt's task
    /// branch and durably journal the server's terminal-retention receipt. No claim and no
    /// result report are made. A failure keeps the attempt (the slot stays held).
    async fn retain_unclaimed(
        &self,
        stop: UnclaimedStop,
        before: Option<PreStop>,
    ) -> Result<UnclaimedStopReport> {
        let (pipeline, id) = (&self.pipeline, self.host.attempt_id());
        let outcome = stop.outcome();
        let retained = async {
            if let Some(before) = before {
                before()
                    .await
                    .context("restore the stopped attempt's work before retention")?;
            }
            pipeline.retain_unclaimed_source(&stop).await
        }
        .await;
        match retained {
            Ok(Some(retained)) => {
                tracing::warn!(
                    attempt_id = %id,
                    ?outcome,
                    head = %retained.head.hex,
                    "attempt ended without a result claim; its worktree source is pushed and retained"
                );
                Ok(UnclaimedStopReport {
                    outcome,
                    retained,
                    final_message: aq_handoff_note::final_message::PostStatus::NoChannel,
                })
            }
            // No linked worktree: a bundle capture needs a claim (unchanged).
            Ok(None) => {
                anyhow::bail!("explicit local result claim absent; stopped attempt retained")
            }
            Err(error) => {
                tracing::error!(attempt_id = %id, ?outcome, "unclaimed stop source retention failed: {error:#}");
                Err(error.context(UnclaimedRetentionFailed(id)))
            }
        }
    }
}

async fn renew_permit(interval: Duration, mut renew: impl FnMut(u64)) {
    let mut sequence = 1;
    loop {
        tokio::time::sleep(interval).await;
        sequence += 1;
        renew(sequence);
    }
}

#[tokio::test(start_paused = true)]
async fn slow_setup_renews_the_original_permit_until_cleanup() {
    let mut sequences = Vec::new();
    tokio::select! {
        () = renew_permit(Duration::from_secs(30), |sequence| sequences.push(sequence)) => unreachable!(),
        () = tokio::time::sleep(Duration::from_secs(155)) => {}
    }
    assert_eq!(sequences, [2, 3, 4, 5, 6]);
}
