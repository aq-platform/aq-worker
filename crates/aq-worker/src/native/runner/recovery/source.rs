//! A result whose live source capture or transfer failed after Stopped (`SourceRetentionUnknown`):
//! its claim and stop are journaled, its source receipt or push and its report are not.
use super::*;
use crate::native::result::{finish_salvage, salvage_roots};

/// Whether the attempt's result stopped with `SourceRetentionUnknown` and no report intent (a
/// preserved quarantine claim is salvage's). No other recovery path reports such a result.
pub fn source_retention_unknown(a: &Attempt) -> bool {
    a.result.as_ref().is_some_and(|h| {
        h.failure == Some(local::RecoveryCode::SourceRetentionUnknown)
            && (h.report.is_none() && h.stop.is_some())
            && h.claim.as_ref().is_some_and(|c| !preserved(&c.bytes))
    })
}

/// Re-runs the result's source steps from the retained stopped workspace, then sends its exact
/// report, as the live owner does. Every checkpoint, export, transfer and report step reuses
/// the operation its journal froze before the effect, so a crashed or failed pass resumes and
/// a receipt the server already holds is adopted. A source is never invented: a workspace that
/// is gone or whose head moved since its checkpoint was frozen holds the attempt.
pub(super) async fn recover_source(
    worker: &WorkerConfig,
    config: &NativeConfig,
    (held, journal): (&std::fs::File, Journal),
    id: Uuid,
) -> Result<ReconcileDisposition> {
    let a = attempt_of(&journal, id)?;
    let h = a.result.as_ref().context("result history absent")?;
    let roots = salvage_roots(h).map_err(|e| RecoveryHold("result_source_workspace_missing", e))?;
    let git = config.git_client(worker)?;
    if let (Some(frozen), None) = (h.source.head.clone(), &h.source.checkpoint) {
        let create = a.source.as_ref().and_then(|s| s.operations.get("create"));
        let allocation = create.and_then(|o| o.result.clone());
        let allocation = allocation.context("result original workspace allocation absent")?;
        let (git, scope) = (git.clone(), h.scope.clone());
        let head = tokio::task::spawn_blocking(move || {
            git.stopped_checkpoint_head(&scope.source, &scope.workspace, &allocation)
        });
        let head = head.await??;
        if head != frozen {
            let why = anyhow::anyhow!(
                "stopped workspace head {} is not the checkpoint's {}",
                head.hex,
                frozen.hex
            );
            return Err(RecoveryHold("result_source_workspace_changed", why).into());
        }
    }
    let transfer = crate::transfer_client::TransferClient::from_config(worker, 1)?;
    let client = NativeClient::from_config(worker)?;
    check_root(config, held)?;
    Box::pin(finish_salvage(
        journal, id, None, roots, git, &transfer, &client,
    ))
    .await?;
    tracing::warn!(attempt_id = %id, "stopped result source retained and its report recorded");
    Ok(ReconcileDisposition::ResultRecorded)
}
