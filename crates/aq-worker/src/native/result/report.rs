//! Exact B1 report intent and history-only response-loss reconciliation.
use super::*;
use aq_admission::{
    Label, result_record,
    transport::{ResultReport, WorkerIdentity},
};
impl InputPipeline {
    pub async fn record_result_report(
        &self,
        stopped: &DurableStoppedResult,
    ) -> Result<result_record::Receipt> {
        let receipt = record_report(&Live(self, stopped), &self.client).await?;
        let history = snapshot(&Live(self, stopped)).await?;
        if let Some(ack) = history.acknowledgment()?
            && stopped.custody.storage.write_ack(&ack).is_err()
        {
            tracing::warn!(attempt_id=%stopped.attempt_id(),"B1 result retained; local acknowledgement projection unavailable");
        }
        Ok(receipt)
    }
    /// Replays ONLY the exact saved report, with current machine authentication.
    /// Reopening a journal can call this history method, but cannot create a
    /// result channel, execute, capture source, replace IDs or alter the body.
    pub async fn replay_result_report(&self, id: Uuid) -> Result<result_record::Receipt> {
        replay_report(self, id, &self.client).await
    }
}
pub(super) async fn record_report<O: StoppedOwner>(
    o: &O,
    client: &NativeClient,
) -> Result<result_record::Receipt> {
    let id = o.attempt_id();
    let previous = snapshot(o).await?;
    o.journal(move |journal| {
        let a = journal.state().result_attempt(id)?;
        let h = a.result.as_ref().context("result history absent")?;
        if h.report.is_some() {
            return Ok(());
        }
        ensure!(
            h.digest()? == previous.digest()?,
            "result report CAS changed"
        );
        let report = build_report(a, h)?;
        let bytes = serde_json::to_vec(&report)?;
        ensure!(
            bytes.len() <= MAX_REPORT_BYTES,
            "result report exceeds protected envelope; original scope retained"
        );
        let digest = result_record::report_digest(&report)?;
        let expected = h.digest()?;
        journal.update_result(id, &expected, |h, revision| {
            h.report = Some(ReportIntent {
                request: report,
                bytes,
                digest,
                recorded_revision: revision,
            });
            Ok(())
        })?;
        Ok(())
    })
    .await?;
    o.verify()?;
    replay_report(o, id, client).await
}
fn build_report(a: &crate::native::journal::Attempt, h: &ResultHistory) -> Result<ResultReport> {
    let c = &h.scope.binding;
    let claim = h
        .claim
        .as_ref()
        .context("explicit result claim required")?
        .submission()?;
    ensure!(
        h.source.has_confirmed_retention(),
        "confirmed source retention receipt required before result report"
    );
    ensure!(
        a.source.as_ref().is_none_or(|s| s.worktree.is_none())
            || h.source.commit_tree_changed.is_some(),
        "final worktree tree comparison required before result report"
    );
    let receipts = h.source.receipt_ids()?;
    let stop = h.stop.as_ref().context("actual result stop required")?;
    let (stopped, _) = crate::native::journal::result_terminal_stop(a)?;
    let aq_session_protocol::SessionIdentity::Remote {
        node_id, boot_id, ..
    } = c.launch.session
    else {
        anyhow::bail!("result worker identity absent")
    };
    let report = ResultReport {
        schema_version: 1,
        operation_id: c.operation_id,
        identity: WorkerIdentity { node_id, boot_id },
        binding: c.launch.clone(),
        report_id: c.report_id,
        supersedes: None,
        outcome: stop.outcome,
        stop: stopped.evidence.clone(),
        source_receipt_ids: receipts,
        // This producer owns no complete effect ledger. Empty is an
        // honest known-ID claim, never proof of effect quiescence.
        pending_effect_ids: vec![],
        conclusion: Label::new(h.source.result_conclusion(claim.conclusion.as_str()))?,
        agent_turns: stopped.agent_turns,
    };
    result_record::validate_report(&report)?;
    Ok(report)
}
async fn replay_report<J: ResultJournal>(
    j: &J,
    id: Uuid,
    client: &NativeClient,
) -> Result<result_record::Receipt> {
    let history = j
        .journal(move |j| j.state().result_history(id).cloned())
        .await?;
    history.validate()?;
    if let Some(receipt) = history.receipt {
        return Ok(receipt);
    }
    let (expected, receipt) = send_report(client, &history).await?;
    let saved = receipt.clone();
    j.journal(move |journal| journal.retain_result_receipt(id, &expected, saved))
        .await?;
    Ok(receipt)
}

pub(in crate::native) async fn send_report(
    client: &NativeClient,
    history: &ResultHistory,
) -> Result<(Digest, result_record::Receipt)> {
    let intent = history
        .report
        .as_ref()
        .context("no retained result report to reconcile")?;
    ensure!(
        intent.bytes == serde_json::to_vec(&intent.request)?,
        "result request bytes changed"
    );
    let receipt = client
        .report(
            &intent.request,
            &history.scope.binding.expected_outcome,
            &history
                .stop
                .as_ref()
                .context("result actual stop absent")?
                .stopped_receipt,
            history.source.pushed_headers(),
        )
        .await?;
    Ok((intent.digest.clone(), receipt))
}
