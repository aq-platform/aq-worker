use super::*;
use crate::native::{
    launch::{LocalPhaseHost, PhaseControlRelay},
    result::ResultStopCause,
    runner::{
        profile::TerminalProfile,
        publish_output::{ControlPublisher, OutputPublisher},
    },
};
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

#[derive(Default)]
pub(crate) struct DriveOptions {
    pub(crate) transfer: Option<TransferClient>,
    pub(crate) clock: Option<QualifiedClock>,
    pub(crate) local_renewal: bool,
    pub(crate) pre_stop: Option<PreStop>,
    pub(crate) parking: Option<crate::native::runner::parking::Parking>,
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
    ) -> Result<()> {
        let mut state = Observation {
            control: None,
            clock: options.clock,
            result_enabled: options.transfer.is_some(),
            local_renewal: options.local_renewal,
            gate_pending: false,
        };
        // The guardian's first local permit already runs during setup. Renew
        // independently of Started HTTP, gate observation and result polling.
        let driver_dir = self.host.claude_driver_dir();
        let operation = tokio::select! {
            result = self.observe(relay, &mut shutdown, &mut state, options.parking) => result,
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
            Ok(Observed::Parking(result)) => return result,
            Ok(Observed::Stopping(cause)) => Ok(cause),
            Err(error) => Err(error),
        };
        // P16: a host this worker renews locally outlives the worker. A service stop leaves
        // it running, and the next start re-adopts it (service recovery).
        if options.local_renewal && *shutdown.borrow() {
            self.host.detach_channel()?;
            return Err(Detached(self.host.attempt_id()).into());
        }
        let (mut cause, operation) = match operation {
            Ok(cause) => (cause, Ok(())),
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
        let intake = self.stop(options.pre_stop).await?;
        // Flush even after an operation error. Preserve the earliest error if the flush also fails.
        let flush = match state.control {
            Some(control) => control.flush_control_receipts().await,
            None => Ok(()),
        };
        let operation = operation.and(flush);
        let stopped = self.report_stopped(state.gate_pending).await;
        if let Some(transfer) = options.transfer {
            self.record_result(cause, &transfer, (stopped, intake))
                .await?;
        } else {
            intake?;
            stopped?;
        }
        operation
    }
    async fn observe(
        &self,
        relay_client: RelayHttp,
        shutdown: &mut watch::Receiver<bool>,
        state: &mut Observation,
        parking: Option<crate::native::runner::parking::Parking>,
    ) -> Result<Observed> {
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
            receipt = terminal_profile.report_started(pipeline, id) => { receipt?; },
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
        let _publisher = OutputPublisher::start(relay);
        let (result_enabled, local_renewal) = (state.result_enabled, state.local_renewal);
        let monitor = async {
            let Some((parking, harness)) = parking.zip(host.suspension_checkpoint()?) else {
                return self
                    .monitor(controller.as_ref(), shutdown, result_enabled, local_renewal)
                    .await
                    .map(Observed::Stopping);
            };
            let mut last = None;
            loop {
                let packet = tokio::select! {
                    outcome = self.monitor(controller.as_ref(), shutdown, result_enabled, local_renewal) => {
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
    }
    async fn monitor(
        &self,
        controller: Option<&ControlPublisher>,
        shutdown: &mut watch::Receiver<bool>,
        result_enabled: bool,
        local_renewal: bool,
    ) -> Result<ResultStopCause> {
        let (pipeline, host, id, deadline_ns) = (
            &self.pipeline,
            &self.host,
            self.host.attempt_id(),
            self.deadline_ns,
        );
        let mut next_poll = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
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
        terminal_profile.report_stopped(pipeline, id).await
    }
    async fn record_result(
        &self,
        cause: ResultStopCause,
        transfer: &TransferClient,
        status: (Result<()>, Result<()>),
    ) -> Result<()> {
        let (stopped, intake_closed) = status;
        let (pipeline, id) = (&self.pipeline, self.host.attempt_id());
        if stopped.is_err() {
            let _ = pipeline
                .result_needs_reconciliation(id, aq_agent_result_local::RecoveryCode::StopUnknown)
                .await;
        }
        stopped?;
        intake_closed?;
        let Some(result) = pipeline.retain_stopped_result(id, cause).await? else {
            let _ = pipeline.retain_branch_head_if_pushed(id).await;
            anyhow::bail!("explicit local result claim absent; stopped attempt retained");
        };
        let source = pipeline.retain_result_source(&result, transfer).await;
        if source.is_err() {
            let _ = pipeline.retain_branch_head_if_pushed(id).await;
            let _ = pipeline
                .result_needs_reconciliation(
                    id,
                    aq_agent_result_local::RecoveryCode::SourceRetentionUnknown,
                )
                .await;
        }
        source?;
        let report = pipeline.record_result_report(&result).await;
        if report.is_err() {
            let _ = pipeline
                .result_needs_reconciliation(id, aq_agent_result_local::RecoveryCode::ReportUnknown)
                .await;
        }
        report?;
        pipeline.end_result_source(&result).await;
        Ok(())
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
