//! Join the frozen launch decision with the driver's gate observation.
use super::{InputPipeline, NativeClient, NativeHostHistory};
use anyhow::Result;
pub use aq_sandbox_archive::services::*;
use aq_sandbox_archive::task_postgres::GateOutcome;

/// Host Running proves the driver started. Never wait to announce it or
/// convert the absence of the later database marker into a refusal.
pub(crate) fn initial_evidence(history: &NativeHostHistory) -> Option<ServiceProvisioning> {
    let plan = history.intent.provisioning.as_ref()?;
    if plan.postgres_gate {
        return None;
    }
    plan.evidence(None)
}

/// Replay the identical Started request with its optional evidence outside
/// the signed envelope. No new authority or journal transition is involved.
pub(crate) async fn report_gate(client: &NativeClient, history: &NativeHostHistory) -> Result<()> {
    if !history
        .intent
        .provisioning
        .as_ref()
        .is_some_and(|p| p.postgres_gate)
    {
        return Ok(());
    }
    // A retained physical stop or driver exit ends the wait even if staging
    // failed before PostgreSQL could run. Use the normal unavailable outcome.
    let client = client.with_service_provisioning(evidence(history, true).await?);
    match (&history.terminal, &history.refresh_terminal) {
        (Some(t), None) => {
            client.phase_terminal_started(&t.started.request).await?;
        }
        (None, Some(t)) => {
            client.refresh_terminal_started(&t.started.request).await?;
        }
        _ => anyhow::bail!("expected one retained terminal profile"),
    }
    Ok(())
}

impl InputPipeline {
    pub(crate) async fn report_gate(&self, history: &NativeHostHistory) -> Result<()> {
        report_gate(&self.client, history).await
    }
}

/// Read the driver's retained final gate observation, including on recovery.
/// Host Running by itself only proves that the Docker driver started.
pub(crate) async fn evidence(
    history: &NativeHostHistory,
    wait: bool,
) -> Result<Option<ServiceProvisioning>> {
    let Some(plan) = &history.intent.provisioning else {
        return Ok(None);
    };
    if !plan.postgres_gate {
        return Ok(plan.evidence(None));
    }
    let dir = super::claude_driver_dir(&history.intent.host_root, history.intent.launch_id);
    loop {
        // The driver writes its marker before exit.json. Read the marker
        // last so a concurrent exit cannot hide a successful provisioning.
        let finished = !wait
            || history.stopped.is_some()
            || dir.join("exit.json").exists()
            || super::boot_ns()?
                >= history
                    .intent
                    .deadline_ns
                    .min(history.intent.hard_deadline_ns);
        let gate = GateOutcome::load(&dir)?;
        if finished || gate.is_some() {
            return Ok(plan.evidence(gate.as_ref()));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}
