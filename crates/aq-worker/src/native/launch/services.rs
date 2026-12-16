//! Join the frozen launch decision with the driver's gate observation.
use anyhow::Result;
pub use aq_sandbox_archive::services::*;
use aq_sandbox_archive::task_postgres::GateOutcome;

/// Read the driver's retained final gate observation, including on recovery.
/// Host Running by itself only proves that the Docker driver started.
pub(crate) async fn evidence(
    history: &crate::native::journal::launch::NativeHostHistory,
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
        if let Some(gate) = GateOutcome::load(&dir)? {
            return Ok(plan.evidence(Some(&gate)));
        }
        if !wait
            || history.stopped.is_some()
            || dir.join("exit.json").exists()
            || super::boot_ns()?
                >= history
                    .intent
                    .deadline_ns
                    .min(history.intent.hard_deadline_ns)
        {
            return Ok(plan.evidence(None));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}
