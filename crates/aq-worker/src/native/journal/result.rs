//! Result history joins. None of these serialized facts reconstruct live custody.
use super::*;
use crate::native::result::history::{MAX_HISTORY_BYTES, ResultHistory, ScopeRecord, StorageStage};
pub(super) fn remaining_reserve(state: &State) -> Result<usize> {
    state
        .attempts
        .values()
        .filter_map(|a| a.result.as_ref())
        .try_fold(0usize, |n, h| {
            let used = canonical_bytes(h)?.len();
            ensure!(used <= MAX_HISTORY_BYTES, "result history bound");
            n.checked_add(MAX_HISTORY_BYTES - used)
                .context("result reserve overflow")
        })
}
pub(super) fn validate(a: &Attempt, state: &State, ids: &mut BTreeSet<Uuid>) -> Result<()> {
    let Some(h) = &a.result else { return Ok(()) };
    h.validate()?;
    validate_original_scope(&h.scope, a, state.revision)?;
    validate_installation(&h.scope, a)?;
    record_scope_ids(&h.scope, ids)?;
    validate_recorded_revisions(h, state.revision)?;
    validate_terminal_records(h, a, state.revision)?;
    if let Some(upload) = &h.source.upload
        && let Some(pending) = &upload.pending
    {
        ensure!(
            ids.insert(pending.operation_id),
            "result upload operation reused"
        );
    }
    Ok(())
}
fn validate_original_scope(s: &ScopeRecord, a: &Attempt, revision: u64) -> Result<()> {
    let execution = a.phase_scope()?;
    let offer = &a.reservation.offer.offered;
    let source = a.source.as_ref().context("result source owner absent")?;
    let launch_matches = s.binding.launch == offer.offer.binding
        && s.binding.execution_record_digest == execution.digest
        && s.binding.expected_outcome == source.spec.outcome_artifact
        && same(&s.runtime, &a.reservation.runtime)?;
    ensure!(
        launch_matches
            && matches_execution_history(s, &execution, revision)
            && matches_source_reservation(s, source, a)?,
        "result original execution/source association"
    );
    Ok(())
}
fn matches_source_reservation(
    s: &ScopeRecord,
    source: &SourceDownload,
    a: &Attempt,
) -> Result<bool> {
    Ok(s.source == *source.binding()?
        && s.git_author == a.reservation.git_author
        && s.managed_root == source.root
        && reservation_matches(s.reserved_disk_bytes, a)?)
}
/// Result creation records the accepted reservation plus the attempt's LFS
/// charge (`Attempt::reserved_disk_bytes`), so compare against the same sum.
pub(super) fn reservation_matches(recorded: u64, a: &Attempt) -> Result<bool> {
    Ok(recorded == a.reserved_disk_bytes()?)
}
fn matches_execution_history(
    s: &ScopeRecord,
    e: &phase_view::PhaseScope<'_>,
    revision: u64,
) -> bool {
    s.kernel_boot_id == e.kernel_boot_id
        && s.original_deadline_ns <= e.deadline_ns
        && s.original_hard_deadline_ns <= e.hard_deadline_ns
        && s.created_ns >= e.observed_before_write_ns
        && s.recorded_revision >= e.record_revision
        && s.recorded_revision < revision
}
fn validate_installation(s: &ScopeRecord, a: &Attempt) -> Result<()> {
    let manifest = &a.reservation.offer.offered.offer.manifest;
    ensure!(
        s.installation.adapter == manifest.harness.adapter
            && s.installation.environment == manifest.harness.environment
            && s.installation.permission_digest == canonical_digest(&manifest.permissions)?,
        "result selected installation differs"
    );
    Ok(())
}
fn record_scope_ids(s: &ScopeRecord, ids: &mut BTreeSet<Uuid>) -> Result<()> {
    for id in [s.binding.operation_id, s.binding.report_id, s.binding.nonce]
        .into_iter()
        .chain(s.operations.all())
    {
        ensure!(ids.insert(id), "result global operation identity reused");
    }
    Ok(())
}
fn validate_recorded_revisions(h: &ResultHistory, revision: u64) -> Result<()> {
    if let StorageStage::Ready {
        recorded_revision, ..
    } = &h.scope.storage
    {
        ensure!(*recorded_revision < revision, "result storage revision");
    }
    if let Some(c) = &h.claim {
        ensure!(c.recorded_revision < revision, "result claim revision");
    }
    Ok(())
}
pub(crate) fn validate_terminal_records(
    h: &ResultHistory,
    a: &Attempt,
    revision: u64,
) -> Result<()> {
    if let Some(stop) = &h.stop {
        let host = a
            .native_host
            .as_ref()
            .context("result stop without actual host")?;
        let stopped = host
            .stopped
            .as_ref()
            .context("result stop without physical proof")?;
        let (_, receipt) = terminal_stop(a)?;
        ensure!(
            stop.proof_digest == stopped.proof_digest
                && stop.native_stopped_revision == stopped.recorded_revision
                && stop.stopped_receipt == receipt
                && stop.recorded_revision < revision,
            "result actual stop anchor differs"
        );
    }
    if let Some(report) = &h.report {
        let (stop, _) = terminal_stop(a)?;
        ensure!(
            same(&report.request.stop, &stop.evidence)? && report.recorded_revision < revision,
            "result report original typed stop differs"
        );
    }
    Ok(())
}
/// Restart salvage (W4): records the claim (unless one is retained), the actual stop anchor
/// as Failed (unless the live owner recorded one) and the marker that lets the source and
/// report steps continue. Needs the retained stop proof and an acknowledged Stopped;
/// An existing worktree report is preserved while its source custody is repaired.
/// A salvaged history is returned unchanged.
pub(crate) fn salvage_history(
    a: &Attempt,
    h: &mut ResultHistory,
    claim: Option<aq_agent_result_local::Submission>,
    revision: u64,
) -> Result<()> {
    use crate::native::result::history::{ClaimRecord, StopAnchor};
    if h.salvaged.is_some() {
        return Ok(());
    }
    ensure!(
        h.report.is_none()
            || (a.source.as_ref().is_some_and(|s| s.worktree.is_some())
                && !h.source.has_confirmed_retention()
                && h.claim.is_some()
                && claim.is_none()
                && h.stop.is_some()),
        "salvage after a result report intent"
    );
    let stopped = a.native_host.as_ref().and_then(|h| h.stopped.clone());
    let stopped = stopped.context("salvage requires a retained stop proof")?;
    let (_, receipt) = terminal_stop(a)?;
    match (&h.claim, claim) {
        (None, Some(s)) if s.binding == h.scope.binding => {
            let bytes = aq_agent_result_local::encode(&s)?;
            let (bytes_digest, submission_digest) = (Digest::of(&bytes), s.digest()?);
            h.claim = Some(ClaimRecord {
                bytes,
                bytes_digest,
                submission_digest,
                recorded_revision: revision,
            });
        }
        (Some(_), None) => {}
        _ => anyhow::bail!("salvage needs exactly one claim of this scope"),
    }
    h.intake_closed = true;
    h.stop.get_or_insert(StopAnchor {
        proof_digest: stopped.proof_digest,
        native_stopped_revision: stopped.recorded_revision,
        recorded_revision: revision,
        stopped_receipt: receipt,
        outcome: aq_admission::transport::ProcessOutcome::Failed,
    });
    h.salvaged = Some(revision);
    h.validate()
}
pub(crate) fn terminal_stop(a: &Attempt) -> Result<(&aq_admission::stopped::Request, ArtifactRef)> {
    let h = a.native_host.as_ref().context("result host absent")?;
    match (
        &a.phase_execution,
        &a.refresh_execution,
        &h.terminal,
        &h.refresh_terminal,
    ) {
        (Some(_), None, Some(t), None) => {
            let s = t
                .stopped
                .as_ref()
                .context("result stopped request absent")?;
            let r = s.receipt.as_ref().context("result stopped ACK absent")?;
            r.validate_for(&s.request)?;
            Ok((&s.request.original, r.original.artifact()?))
        }
        (None, Some(_), None, Some(t)) => {
            let s = t
                .stopped
                .as_ref()
                .context("result refresh stopped request absent")?;
            let r = s
                .receipt
                .as_ref()
                .context("result refresh stopped ACK absent")?;
            r.validate_for(&s.request)?;
            Ok((&s.request.original, r.original.artifact()?))
        }
        _ => anyhow::bail!("missing or mixed result terminal profile"),
    }
}
impl State {
    pub(crate) fn result_attempt(&self, id: Uuid) -> Result<&Attempt> {
        self.attempts.get(&id).context("result attempt absent")
    }
    pub(crate) fn result_history(&self, id: Uuid) -> Result<&ResultHistory> {
        self.attempts
            .get(&id)
            .and_then(|a| a.result.as_ref())
            .context("result history absent")
    }
}
impl Journal {
    pub(crate) fn begin_result(&mut self, id: Uuid, mut history: ResultHistory) -> Result<()> {
        self.live()?;
        let a = self.state.result_attempt(id)?;
        ensure!(
            a.result.is_none() && a.native_host.is_none(),
            "result channel must precede physical launch"
        );
        let execution = a.phase_scope()?;
        self.check_native_execution(
            id,
            &history.scope.binding.execution_record_digest,
            (execution.deadline_ns, execution.hard_deadline_ns),
        )?;
        let mut next = self.next()?;
        history.scope.recorded_revision = self.state.revision;
        next.attempts.get_mut(&id).unwrap().result = Some(history);
        self.persist(next)
    }
    pub(crate) fn update_result(
        &mut self,
        id: Uuid,
        expected: &Digest,
        update: impl FnOnce(&mut ResultHistory, u64) -> Result<()>,
    ) -> Result<ResultHistory> {
        // After a restart only a salvaged history (salvage_result) may continue, a physically
        // stopped history without a claim may retain its worktree push and terminal-retention
        // receipt (nothing else), and a re-adopted running host may hand in its claim.
        let recorded = self.state.attempts.get(&id);
        let salvaged = recorded.and_then(|a| a.result.as_ref());
        let unclaimed = recorded.is_some_and(|a| {
            a.native_host.as_ref().is_some_and(|n| n.stopped.is_some())
                && a.result
                    .as_ref()
                    .is_some_and(|h| h.claim.is_none() && h.salvaged.is_none())
        });
        let restarted = self.recovery_required();
        let readopted = recorded.is_some_and(|a| {
            a.native_host
                .as_ref()
                .is_some_and(launch::NativeHostHistory::may_run)
                && a.result
                    .as_ref()
                    .is_some_and(|h| h.claim.is_none() && !h.intake_closed)
        });
        if (salvaged.is_some_and(|h| h.salvaged.is_some()) || unclaimed || readopted) && restarted {
            self.storage.check_owner()?;
        } else {
            self.live()?;
        }
        let old = self.state.result_history(id)?;
        ensure!(&old.digest()? == expected, "result CAS changed");
        let mut next = self.next()?;
        let h = next.attempts.get_mut(&id).unwrap().result.as_mut().unwrap();
        update(h, self.state.revision)?;
        let result = h.clone();
        if unclaimed && restarted {
            let mut only_retention = old.clone();
            only_retention.source.head = result.source.head.clone();
            only_retention.source.pushed = result.source.pushed.clone();
            only_retention.source.terminal_retention_receipt =
                result.source.terminal_retention_receipt.clone();
            ensure!(
                only_retention.digest()? == result.digest()?,
                "an unclaimed stopped result may only retain its worktree push after a restart"
            );
        }
        if readopted && restarted {
            let mut only_claim = old.clone();
            only_claim.claim = result.claim.clone();
            only_claim.intake_closed = true;
            ensure!(
                result.claim.is_some() && only_claim.digest()? == result.digest()?,
                "a re-adopted running result may only record its claim after a restart"
            );
        }
        self.persist(next)?;
        ensure!(
            self.state.attempts[&id].result.as_ref().unwrap().digest()? == result.digest()?,
            "result durable readback differs"
        );
        Ok(result)
    }
}
impl Journal {
    /// Restart salvage (W4) for a restarted owner only; see `salvage_history`.
    /// `outcome` is the stop's when salvage records it (a stop recorded live keeps its own).
    pub(crate) fn salvage_result(
        &mut self,
        id: Uuid,
        claim: Option<aq_agent_result_local::Submission>,
        outcome: aq_admission::transport::ProcessOutcome,
    ) -> Result<ResultHistory> {
        self.storage.check_owner()?;
        ensure!(
            !self.poisoned && self.recovery_required(),
            "salvage is for a restarted owner only"
        );
        let mut next = self.next()?;
        let a = next
            .attempts
            .get_mut(&id)
            .context("salvage attempt absent")?;
        let mut h = a.result.take().context("salvage result scope absent")?;
        let anchored_here = h.stop.is_none() && h.salvaged.is_none();
        salvage_history(a, &mut h, claim, self.state.revision)?;
        if anchored_here && let Some(stop) = &mut h.stop {
            stop.outcome = outcome;
        }
        a.result = Some(h.clone());
        self.persist(next)?;
        Ok(h)
    }
    /// History-only upload failure for the exact saved report; no live or salvage custody.
    pub(crate) fn result_report_upload_pending(
        &mut self,
        id: Uuid,
        expected: &Digest,
    ) -> Result<()> {
        self.storage.check_owner()?;
        ensure!(!self.poisoned, "native result writer poisoned");
        let h = self.state.result_history(id)?;
        let report = h.report.as_ref().context("result report intent absent")?;
        ensure!(
            &report.digest == expected,
            "changed result report reconciliation"
        );
        let code = aq_agent_result_local::RecoveryCode::ReportUploadPending;
        if h.receipt.is_some() || h.failure.as_ref() == Some(&code) {
            return Ok(());
        }
        let mut state = self.next()?;
        state
            .attempts
            .get_mut(&id)
            .unwrap()
            .result
            .as_mut()
            .unwrap()
            .failure = Some(code);
        self.persist(state)
    }
    /// Safety/history-only reconciliation: does not refresh clocks, inputs,
    /// intake, execution or source custody after this invocation is gone.
    pub(crate) fn retain_result_receipt(
        &mut self,
        id: Uuid,
        expected: &Digest,
        receipt: aq_admission::result_record::Receipt,
    ) -> Result<()> {
        self.storage.check_owner()?;
        ensure!(!self.poisoned, "native result writer poisoned");
        let h = self
            .state
            .result_history(id)
            .context("result intent absent")?;
        let report = h.report.as_ref().context("result report intent absent")?;
        ensure!(
            &report.digest == expected,
            "changed result report reconciliation"
        );
        receipt.validate_for(&report.request)?;
        ensure!(
            receipt.expected_outcome == h.scope.binding.expected_outcome
                && receipt.stopped_receipt == h.stop.as_ref().unwrap().stopped_receipt,
            "result receipt owner differs"
        );
        if let Some(old) = &h.receipt {
            ensure!(same(old, &receipt)?, "changed result receipt replay");
            return Ok(());
        }
        let mut state = self.next()?;
        state
            .attempts
            .get_mut(&id)
            .unwrap()
            .result
            .as_mut()
            .unwrap()
            .receipt = Some(receipt);
        self.persist(state)
    }
}
