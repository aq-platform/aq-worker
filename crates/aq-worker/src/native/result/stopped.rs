//! Actual stopped custody. A deserialized anchor cannot construct this owner.
use super::*;
#[derive(Debug)]
pub struct StoppedSubmissionPending(pub Uuid);
impl std::fmt::Display for StoppedSubmissionPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped attempt has a pending local result submission")
    }
}
impl std::error::Error for StoppedSubmissionPending {}
#[derive(Clone, Copy, Debug)]
pub enum ResultStopCause {
    Natural,
    Cancelled,
    Expired,
    Failure,
    /// The worker ended a still-running session because its explicit in-session
    /// result claim was durably recorded. This is not a deadline expiry.
    ResultRecorded,
    /// MS1 docker-local: the node-side driver proved the harness exited 0 in
    /// its sandbox (backend runner exit) and the workspace was copied back,
    /// before submitting the claim. The only cause that reports Success.
    HarnessSucceeded,
}
impl ResultStopCause {
    /// Retained process outcome. The tmux server wait status leaves natural pane
    /// exit and a stop after a claim as Unknown. The claim independently carries
    /// the completed work.
    pub fn process_outcome(self) -> aq_admission::transport::ProcessOutcome {
        use aq_admission::transport::ProcessOutcome;
        match self {
            Self::Cancelled => ProcessOutcome::Cancelled,
            Self::Expired => ProcessOutcome::Expired,
            // A failed execution is reported as failed, never as unknown.
            Self::Failure => ProcessOutcome::Failed,
            Self::HarnessSucceeded => ProcessOutcome::Success,
            Self::Natural | Self::ResultRecorded => ProcessOutcome::Unknown,
        }
    }
    /// Outcome of a stop that left no result claim. Without a claim nothing proves
    /// completed work, so this is never Success (a driver-proven exit becomes Unknown).
    pub fn unclaimed_outcome(self) -> aq_admission::transport::ProcessOutcome {
        use aq_admission::transport::ProcessOutcome;
        match self.process_outcome() {
            ProcessOutcome::Success => ProcessOutcome::Unknown,
            other => other,
        }
    }
}
/// Retains the actual opaque kernel StoppedProof and original result/input owner.
/// No Clone/Deserialize/reopen. It grants source capture only, never execution.
pub struct DurableStoppedResult {
    pub(super) custody: Arc<Custody>,
    pub(super) proof: aq_session_host::StoppedProof,
}
impl DurableStoppedResult {
    pub fn attempt_id(&self) -> Uuid {
        self.custody.scope.id
    }
    pub(super) fn verify(&self, pipeline: &InputPipeline) -> Result<()> {
        let c = &self.custody;
        ensure!(
            c.pipeline
                .upgrade()
                .is_some_and(|p| Arc::ptr_eq(&p.owned, &pipeline.owned)),
            "result stopped owner dropped/foreign"
        );
        c.roots.verify()?;
        c.storage.verify()?;
        ensure!(
            self.proof.observation().kernel_wait_echild,
            "result stopped writers uncertain"
        );
        let a = pipeline
            .owned
            .lock()
            .map_err(|_| anyhow::anyhow!("result original owner poisoned"))?;
        let h = a.journal.state().result_history(c.scope.id)?;
        let digest = crate::native::journal::canonical_digest(&self.proof)?;
        ensure!(
            h.scope.binding == c.binding
                && h.stop.as_ref().is_some_and(|s| s.proof_digest == digest),
            "result stop anchor differs from actual retained proof"
        );
        Ok(())
    }
}
impl DurableStoppedResult {
    fn record(
        &self,
        journal: &mut crate::native::journal::Journal,
        proof_digest: Digest,
        cause: ResultStopCause,
    ) -> Result<Option<ResultHistory>> {
        let id = self.attempt_id();
        let a = journal.state().result_attempt(id)?;
        let old = a.result.as_ref().context("result history absent")?;
        let stopped = a
            .native_host
            .as_ref()
            .and_then(|h| h.stopped.as_ref())
            .context("result physical stop not durable")?;
        ensure!(
            proof_digest == stopped.proof_digest && self.proof.observation().kernel_wait_echild,
            "result actual stopped proof differs"
        );
        let (_, receipt) = crate::native::journal::result_terminal_stop(a)?;
        if old.claim.is_none() {
            if stopped_submission(old)?.is_some() {
                return Err(StoppedSubmissionPending(id).into());
            }
            return Ok(None);
        }
        if matches!(cause, ResultStopCause::Expired) {
            ensure!(
                boot_ns()? >= self.custody.scope.deadline,
                "result premature expiry"
            );
        }
        let outcome = cause.process_outcome();
        if let Some(stop) = &old.stop {
            ensure!(
                stop.proof_digest == proof_digest && stop.stopped_receipt == receipt,
                "changed result stop replay"
            );
            return Ok(Some(old.clone()));
        }
        let digest = old.digest()?;
        let native_revision = stopped.recorded_revision;
        Ok(Some(journal.update_result(
            id,
            &digest,
            |h, revision| {
                h.stop = Some(StopAnchor {
                    proof_digest,
                    native_stopped_revision: native_revision,
                    recorded_revision: revision,
                    stopped_receipt: receipt,
                    outcome,
                });
                Ok(())
            },
        )?))
    }
}
pub(super) fn stopped_submission(history: &ResultHistory) -> Result<Option<wire::Submission>> {
    ensure!(history.intake_closed, "stopped result intake is open");
    Ok(super::retained_submission(&history.scope)?)
}
/// Stopped custody of an attempt that ended without a result claim (natural exit,
/// failure or kill, expiry, a freed slot). It retains the actual kernel StoppedProof and
/// the original result owner, and grants only the worktree checkpoint, push and
/// terminal-retention steps. It never creates a claim or a result report.
pub struct UnclaimedStop {
    pub(super) custody: Arc<Custody>,
    pub(super) proof: aq_session_host::StoppedProof,
    pub(super) outcome: aq_admission::transport::ProcessOutcome,
}
impl UnclaimedStop {
    pub fn attempt_id(&self) -> Uuid {
        self.custody.scope.id
    }
    /// The stop's process outcome (never Success).
    pub fn outcome(&self) -> aq_admission::transport::ProcessOutcome {
        self.outcome
    }
    pub(super) fn verify(&self, pipeline: &InputPipeline) -> Result<()> {
        let c = &self.custody;
        ensure!(
            c.pipeline
                .upgrade()
                .is_some_and(|p| Arc::ptr_eq(&p.owned, &pipeline.owned)),
            "result stopped owner dropped/foreign"
        );
        c.roots.verify()?;
        c.storage.verify()?;
        ensure!(
            self.proof.observation().kernel_wait_echild,
            "result stopped writers uncertain"
        );
        let a = pipeline
            .owned
            .lock()
            .map_err(|_| anyhow::anyhow!("result original owner poisoned"))?;
        let attempt = a.journal.state().result_attempt(c.scope.id)?;
        let h = attempt.result.as_ref().context("result history absent")?;
        let digest = crate::native::journal::canonical_digest(&self.proof)?;
        ensure!(
            h.scope.binding == c.binding
                && h.claim.is_none()
                && h.intake_closed
                && attempt
                    .native_host
                    .as_ref()
                    .and_then(|n| n.stopped.as_ref())
                    .is_some_and(|s| s.proof_digest == digest),
            "unclaimed stop differs from the actual retained proof"
        );
        Ok(())
    }
}
/// What a stop retained: the claim's custody, or for a stop without a claim the
/// unclaimed custody that retains the worktree source.
pub enum StoppedCustody {
    /// No result owner exists for this attempt (no result channel).
    Absent,
    Claimed(DurableStoppedResult),
    Unclaimed(UnclaimedStop),
}
impl InputPipeline {
    /// Retains the stop of a result attempt: the claim's custody when the agent claimed a
    /// result, else the unclaimed custody (after checking that no submission is pending).
    pub async fn retain_stopped_custody(
        &self,
        id: Uuid,
        cause: ResultStopCause,
    ) -> Result<StoppedCustody> {
        let Some(custody) = self.results.custody(id)? else {
            return Ok(StoppedCustody::Absent);
        };
        if let Some(claimed) = self.retain_stopped_result(id, cause).await? {
            return Ok(StoppedCustody::Claimed(claimed));
        }
        custody.roots.verify()?;
        let proof = self.launch.result_stopped(&custody.scope)?;
        let digest = crate::native::journal::canonical_digest(&proof)?;
        let stopped = self
            .storage(move |owner| {
                let a = owner.journal.state().result_attempt(id)?;
                let h = a.result.as_ref().context("result history absent")?;
                ensure!(h.claim.is_none(), "result claim raced the unclaimed stop");
                if stopped_submission(h)?.is_some() {
                    return Err(StoppedSubmissionPending(id).into());
                }
                let native = a
                    .native_host
                    .as_ref()
                    .and_then(|n| n.stopped.as_ref())
                    .context("result physical stop not durable")?;
                ensure!(
                    native.proof_digest == digest,
                    "result actual stopped proof differs"
                );
                crate::native::journal::result_terminal_stop(a)?;
                Ok(())
            })
            .await;
        stopped?;
        let unclaimed = UnclaimedStop {
            custody,
            proof,
            outcome: cause.unclaimed_outcome(),
        };
        unclaimed.verify(self)?;
        Ok(StoppedCustody::Unclaimed(unclaimed))
    }
    pub async fn retain_stopped_result(
        &self,
        id: Uuid,
        cause: ResultStopCause,
    ) -> Result<Option<DurableStoppedResult>> {
        let Some(custody) = self.results.custody(id)? else {
            return Ok(None);
        };
        self.close_result_intake(id).await?;
        custody.roots.verify()?;
        let proof = self.launch.result_stopped(&custody.scope)?;
        let proof_digest = crate::native::journal::canonical_digest(&proof)?;
        let stopped = DurableStoppedResult { custody, proof };
        let (stopped, h) = self
            .storage(move |owner| {
                let h = stopped.record(&mut owner.journal, proof_digest, cause)?;
                Ok((stopped, h))
            })
            .await?;
        let Some(h) = h else { return Ok(None) };
        if let Some(ack) = h.acknowledgment()?
            && stopped.custody.storage.write_ack(&ack).is_err()
        {
            tracing::warn!(attempt_id=%id,"stopped result retained; local acknowledgement projection unavailable");
        }
        Ok(Some(stopped))
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::ResultStopCause;
    use aq_admission::transport::ProcessOutcome;
    #[test]
    fn only_a_proven_harness_success_reports_success_and_failure_reports_failed() {
        assert!(matches!(
            ResultStopCause::HarnessSucceeded.process_outcome(),
            ProcessOutcome::Success
        ));
        assert!(matches!(
            ResultStopCause::Failure.process_outcome(),
            ProcessOutcome::Failed
        ));
        for unproven in [ResultStopCause::Natural, ResultStopCause::ResultRecorded] {
            assert!(matches!(
                unproven.process_outcome(),
                ProcessOutcome::Unknown
            ));
        }
    }
    /// A stop without a result claim never reports Success, whatever the cause.
    #[test]
    fn an_unclaimed_stop_never_reports_success() {
        use ResultStopCause::*;
        for cause in [
            Natural,
            Cancelled,
            Expired,
            Failure,
            ResultRecorded,
            HarnessSucceeded,
        ] {
            assert!(
                !matches!(cause.unclaimed_outcome(), ProcessOutcome::Success),
                "{cause:?}"
            );
        }
        assert!(matches!(
            Failure.unclaimed_outcome(),
            ProcessOutcome::Failed
        ));
        assert!(matches!(
            HarnessSucceeded.unclaimed_outcome(),
            ProcessOutcome::Unknown
        ));
    }
}
