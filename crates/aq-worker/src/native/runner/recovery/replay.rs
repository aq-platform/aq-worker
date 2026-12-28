use super::*;
use crate::native::journal::launch::NativeHostHistory;
pub(super) enum Receipt {
    Started(aq_phase_terminal_protocol::StartedReceipt),
    Stopped(aq_phase_terminal_protocol::StoppedReceipt),
    RefreshStarted(aq_phase_terminal_protocol::refresh_v1::StartedReceipt),
    RefreshStopped(aq_phase_terminal_protocol::refresh_v1::StoppedReceipt),
    Result(aq_session_protocol::Digest, result_record::Receipt),
    ReportUploadPending(aq_session_protocol::Digest),
}
impl Receipt {
    pub(super) fn retain(self, journal: &mut Journal, id: Uuid) -> Result<()> {
        match self {
            Self::Started(r) => journal.phase_started_receipt(id, r),
            Self::Stopped(r) => journal.phase_stopped_receipt(id, r),
            Self::RefreshStarted(r) => journal.refresh_started_receipt(id, r),
            Self::RefreshStopped(r) => journal.refresh_stopped_receipt(id, r),
            Self::Result(digest, r) => journal.retain_result_receipt(id, &digest, r),
            Self::ReportUploadPending(digest) => journal.result_report_upload_pending(id, &digest),
        }
    }
}

#[cfg(test)]
pub(super) async fn replay(
    client: &NativeClient,
    attempt: &Attempt,
    mut retain: impl FnMut(Receipt) -> Result<()>,
) -> Result<ReconcileDisposition> {
    replay_stop(client, attempt, &mut retain).await?;
    replay_result(client, attempt, retain).await
}

pub(super) async fn replay_stop(
    client: &NativeClient,
    attempt: &Attempt,
    retain: &mut impl FnMut(Receipt) -> Result<()>,
) -> Result<()> {
    // A missing or mixed history cannot change on retry: the service holds the slot (R1).
    let profile = TerminalProfile::for_attempt(attempt);
    let profile = profile.map_err(|e| RecoveryHold("journal_inconsistent", e))?;
    let host = attempt.native_host.as_ref().unwrap();
    ensure!(
        host.stopped.is_some(),
        "native recovery requires retained physical stop"
    );
    replay_terminal(client, host, profile, retain).await
}
async fn replay_terminal(
    client: &NativeClient,
    host: &NativeHostHistory,
    profile: TerminalProfile,
    retain: &mut impl FnMut(Receipt) -> Result<()>,
) -> Result<()> {
    let evidence = crate::native::launch::services::evidence(host, false);
    match profile {
        TerminalProfile::Frozen => {
            let terminal = host.terminal.as_ref().unwrap();
            let stopped = terminal
                .stopped
                .as_ref()
                .context("native Stopped outbox absent")?;
            if terminal.started.receipt.is_none() {
                retain(Receipt::Started(
                    client
                        .with_service_provisioning(evidence.await?)
                        .phase_terminal_started(&terminal.started.request)
                        .await?,
                ))?;
            } else if stopped.receipt.is_none() {
                replay_gate(client, host).await;
            }
            if stopped.receipt.is_none() {
                retain(Receipt::Stopped(
                    client.phase_terminal_stopped(&stopped.request).await?,
                ))?;
            }
        }
        TerminalProfile::Refresh => {
            let terminal = host.refresh_terminal.as_ref().unwrap();
            let stopped = terminal
                .stopped
                .as_ref()
                .context("native Stopped outbox absent")?;
            if terminal.started.receipt.is_none() {
                retain(Receipt::RefreshStarted(
                    client
                        .with_service_provisioning(evidence.await?)
                        .refresh_terminal_started(&terminal.started.request)
                        .await?,
                ))?;
            } else if stopped.receipt.is_none() {
                replay_gate(client, host).await;
            }
            if stopped.receipt.is_none() {
                retain(Receipt::RefreshStopped(
                    client.refresh_terminal_stopped(&stopped.request).await?,
                ))?;
            }
        }
    }
    Ok(())
}
// A restart can intervene between the Started ACK and the PG marker.
// This is additive evidence, never a reason to withhold a physical stop.
async fn replay_gate(client: &NativeClient, host: &NativeHostHistory) {
    if let Err(error) = crate::native::launch::services::report_gate(client, host).await {
        tracing::warn!(attempt_id = %host.intent.binding.attempt_id, %error, "could not replay retained PostgreSQL evidence");
    }
}
pub(super) async fn replay_result(
    client: &NativeClient,
    attempt: &Attempt,
    mut retain: impl FnMut(Receipt) -> Result<()>,
) -> Result<ReconcileDisposition> {
    let Some(history) = &attempt.result else {
        return Ok(ReconcileDisposition::StopReported);
    };
    history.validate()?;
    if history.receipt.is_some() {
        return Ok(ReconcileDisposition::ResultRecorded);
    }
    if history.report.is_none() {
        return Ok(ReconcileDisposition::StopReported);
    }
    let (digest, receipt) = match crate::native::result::send_report(client, history).await {
        Ok(sent) => sent,
        Err(error) => {
            if crate::native::result::report_failure_code(&error)
                == local::RecoveryCode::ReportUploadPending
            {
                let digest = history.report.as_ref().unwrap().digest.clone();
                match retain(Receipt::ReportUploadPending(digest)) {
                    Ok(()) => tracing::warn!(%error,
                        "report_upload_pending: retained report will be resent on recovery or restart"),
                    Err(mark_error) => tracing::warn!(%error, %mark_error,
                        "report_upload_pending not journaled; the report intent is retained"),
                }
            }
            return Err(error);
        }
    };
    retain(Receipt::Result(digest, receipt))?;
    Ok(ReconcileDisposition::ResultRecorded)
}
