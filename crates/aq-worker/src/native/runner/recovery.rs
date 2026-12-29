//! Replays stopped lifecycle and results, including source retention from the original workspace.
use super::codex::ExecutorConfig;
use super::*;
use crate::backend::{
    SandboxIdentity, SandboxState,
    docker_local::{DockerLocalBackend, tar::TreeEntry},
};
use crate::native::journal::{Attempt, RecoveryHold};
use crate::native::result::{SalvageRoots, finish_salvage, salvage_roots};
use crate::sandbox_driver as driver;
use SalvageDisposition::Unsalvageable;
use aq_admission::{
    control::{CurrentPhase, FailureCode, ReconcileEntry},
    result_record,
    transport::{JournalEvidence, Reconcile, ReconcileAttempt},
};
use aq_agent_result_local as local;
use aq_handoff_note::{preserved_claim_bytes as preserved, salvage_note};
use aq_sandbox_archive::{dependency_links::salvage_tree, workspace::Hold};
use profile::TerminalProfile;

#[derive(Debug, PartialEq, Eq)]
pub enum ReconcileDisposition {
    /// A granted launch that never reached Started is durably closed and the
    /// server acknowledged `LaunchClosedAwaitingSettlement` (B5b/AQ-08).
    LaunchClosed,
    /// The stopped lifecycle is acknowledged; no frozen result report exists.
    StopReported,
    /// The exact frozen result report is retained by the server.
    ResultRecorded,
    /// R1: it failed in preparation before its Prepare was journaled. Nothing ran and nothing
    /// is owed: the server closes its pre-grant claim itself.
    NeverExecuted,
    /// The stop is acknowledged and the attempt had no result claim: its worktree source is
    /// pushed to its task branch with a durable terminal-retention receipt. No report is owed.
    UnclaimedSourceRetained,
}

mod closure;
use closure::closure_request;
mod lost;
pub use lost::{LostWork, push_lost_work};
mod replay;
#[cfg(test)]
use replay::Receipt;
#[cfg(test)]
use replay::replay;

/// A stopped result owed its original report after source retention failed.
pub fn source_retention_unknown(a: &Attempt) -> bool {
    a.result.as_ref().is_some_and(|h| {
        h.failure == Some(local::RecoveryCode::SourceRetentionUnknown)
            && h.report.is_none()
            && h.stop.is_some()
            && h.claim.as_ref().is_some_and(|c| !preserved(&c.bytes))
    })
}

/// A stopped worktree attempt whose source was pushed to `aq-git` but whose durable
/// terminal-retention receipt or result report did not finish before a crash or stop.
pub fn needs_pushed_retention_or_report(a: &Attempt) -> bool {
    a.source.as_ref().is_some_and(|s| s.worktree.is_some())
        && a.result.as_ref().is_some_and(|h| {
            h.report.is_none()
                && h.receipt.is_none()
                && h.stop.is_some()
                && h.claim.as_ref().is_some_and(|c| !preserved(&c.bytes))
                && h.source.pushed.is_some()
        })
}

fn worktree_claim(a: &Attempt) -> bool {
    a.source.as_ref().is_some_and(|s| s.worktree.is_some())
        && a.result
            .as_ref()
            .is_some_and(|h| h.claim.as_ref().is_some_and(|c| !preserved(&c.bytes)))
}

/// A claim protects its source before a stop proof is journaled and after a result is recorded.
pub fn claimed_worktree_needs_retention(a: &Attempt) -> bool {
    worktree_claim(a)
        && a.result
            .as_ref()
            .is_some_and(|h| !h.source.has_confirmed_retention())
}

/// A claimed linked checkout cannot be archived on a release or lost-attempt
/// disposition while its source receipt is still missing.
pub fn unconfirmed_worktree_claim(config: &NativeConfig, node: Uuid) -> Result<Option<Uuid>> {
    Ok(
        attempts_where(config, node, claimed_worktree_needs_retention)?
            .into_iter()
            .next(),
    )
}

/// A physically stopped worktree attempt without a result claim (and without a pending
/// submission or salvage) whose source is not yet centrally retained.
pub fn unclaimed_source_unretained(a: &Attempt) -> bool {
    a.source.as_ref().is_some_and(|s| s.worktree.is_some())
        && a.native_host.as_ref().is_some_and(|h| h.stopped.is_some())
        && a.result.as_ref().is_some_and(|h| {
            h.claim.is_none()
                && h.salvaged.is_none()
                && h.report.is_none()
                && !h.source.has_confirmed_retention()
                && matches!(
                    crate::native::result::retained_submission(&h.scope),
                    Ok(None)
                )
        })
}

/// The state-dir lock, so a running node never shares the scope with recovery.
pub fn lock_recovery_scope(config: &NativeConfig) -> Result<std::fs::File> {
    aq_node_service::session::lock_state_root(&config.state_dir)
}
/// Attempt ids in an existing state dir's journal (empty when no journal exists). Takes the
/// state-dir lock, so it fails while a running node owns the scope.
pub fn retained_attempts(config: &NativeConfig, node: Uuid) -> Result<Vec<Uuid>> {
    attempts_where(config, node, |_| true)
}
/// The retained attempts whose result claim is recorded: their work is in the worktree.
pub fn claimed_attempts(config: &NativeConfig, node: Uuid) -> Result<Vec<Uuid>> {
    // A preserved sandbox's claim says so, durably (its driver-dir marker is runtime): kept.
    attempts_where(config, node, |a| {
        (a.result.as_ref().and_then(|h| h.claim.as_ref())).is_some_and(|c| !preserved(&c.bytes))
    })
}
/// Like [`claimed_attempts`], but only includes attempts whose source retention is
/// durably confirmed and whose result receipt is recorded so `release_claimed` after a
/// failed live capture/push/receipt/report keeps the sandbox intact for recovery rather
/// than turning a failed attempt into `sandbox_absent`.
pub fn settled_claimed_attempts(config: &NativeConfig, node: Uuid) -> Result<Vec<Uuid>> {
    attempts_where(config, node, |a| {
        a.result.as_ref().is_some_and(|h| {
            h.claim.as_ref().is_some_and(|c| !preserved(&c.bytes))
                && h.source.has_confirmed_retention()
                && h.receipt.is_some()
        })
    })
}
/// Find a stopped attempt still awaiting terminal result settlement or retained parking.
pub fn unconfirmed_retention_attempt(config: &NativeConfig, node: Uuid) -> Result<Option<Uuid>> {
    let Some((_held, journal)) =
        open_recovery_journal(&config.state_dir, node, config.capacity.clone())?
    else {
        return Ok(None);
    };
    for (id, attempt) in &journal.state().attempts {
        if attempt
            .native_host
            .as_ref()
            .is_some_and(|h| h.stopped.is_some())
            && attempt.result.as_ref().is_some_and(|h| {
                !h.source.has_confirmed_retention() || (h.receipt.is_none() && h.claim.is_some())
            })
            && parked(&config.state_dir, *id, attempt)?.is_none()
        {
            return Ok(Some(*id));
        }
    }
    Ok(None)
}

fn parked(
    state_dir: &std::path::Path,
    id: Uuid,
    attempt: &Attempt,
) -> Result<Option<crate::hibernation::Suspended>> {
    super::parking::retained_parking(&super::parking::directory(state_dir, id), attempt)
        .with_context(|| format!("verify owner-wait parking receipt for attempt {id}"))
}
/// A retained attempt's node-git worktree whose work may still owe its task ref a push
/// (aq-server dd06277d): its result neither pushed it nor durably retained it.
#[derive(Debug, Clone)]
pub struct OwedSource {
    pub attempt: Uuid,
    pub worktree: std::path::PathBuf,
    /// Its result claim is recorded (not a preserved sandbox's): the copy-back is in the
    /// worktree, so an uncommitted tree is owed too.
    pub claimed: bool,
    pub author: Option<aq_worker_protocol::git_author::GitAuthor>,
}
/// Whether `a`'s agent may have run: its host's start was journaled, or it left a result claim.
/// Without either nothing but AQ itself wrote its worktree, so there is no work to push.
fn agent_launched(a: &Attempt) -> bool {
    a.native_host.as_ref().is_some_and(|h| h.start_intended)
        || a.result.as_ref().is_some_and(|h| h.claim.is_some())
}
/// The candidates for an owed source push in `config.state_dir`'s journal (none without a
/// journal, none for an attempt that never launched an agent). Whether one is owed is the worktree's to say (`aq_node_git::Node::owes_push`).
pub fn owed_source_candidates(config: &NativeConfig, node: Uuid) -> Result<Vec<OwedSource>> {
    let Some((_held, journal)) =
        open_recovery_journal(&config.state_dir, node, config.capacity.clone())?
    else {
        return Ok(vec![]);
    };
    let mut owed = Vec::new();
    for (id, a) in &journal.state().attempts {
        let Some(worktree) = a.source.as_ref().and_then(|s| s.worktree.as_ref()) else {
            continue;
        };
        let retained = a.result.as_ref().is_some_and(|h| {
            h.source.receipt.is_some()
                || matches!(h.source.pushed, Some(aq_node_git::Pushed::Pushed { .. }))
        });
        let claimed = (a.result.as_ref().and_then(|h| h.claim.as_ref()))
            .is_some_and(|c| !preserved(&c.bytes));
        if !retained && agent_launched(a) && parked(&config.state_dir, *id, a)?.is_none() {
            owed.push(OwedSource {
                attempt: *id,
                worktree: worktree.clone(),
                claimed,
                author: a.reservation.git_author.clone(),
            });
        }
    }
    Ok(owed)
}
/// Produce archive reclamation evidence from the validated journal while holding its owner lock.
pub fn reclamation_receipts(
    config: &NativeConfig,
    node: Uuid,
) -> Result<Option<Vec<aq_node_service::disk::RetainedSource>>> {
    reclamation_receipts_at(&config.state_dir, node, config.capacity.clone())
}

/// Validate legacy archived journals too; an unreadable journal never authorizes deletion.
pub fn reclamation_receipts_at(
    state_dir: &std::path::Path,
    node: Uuid,
    limits: Limits,
) -> Result<Option<Vec<aq_node_service::disk::RetainedSource>>> {
    let Some((_held, journal)) = open_recovery_journal(state_dir, node, limits)? else {
        return Ok(None);
    };
    let mut receipts = Vec::new();
    for (attempt, a) in &journal.state().attempts {
        let Some(h) = &a.result else {
            return Ok(None);
        };
        if a.native_host.as_ref().is_none_or(|h| h.stopped.is_none()) {
            return Ok(None);
        }
        let receipt =
            if h.source.has_confirmed_retention() && (h.claim.is_none() || h.receipt.is_some()) {
                if let Some(receipt) = &h.source.terminal_retention_receipt {
                    serde_json::to_value(receipt)?
                } else {
                    serde_json::to_value(&h.source.receipt)?
                }
            } else if let Some(parking) = parked(state_dir, *attempt, a)? {
                serde_json::json!({ "report": parking.report, "receipt": parking.receipt })
            } else {
                return Ok(None);
            };
        receipts.push(aq_node_service::disk::RetainedSource {
            attempt: *attempt,
            receipt,
        });
    }
    Ok((!receipts.is_empty()).then_some(receipts))
}

fn attempts_where(
    config: &NativeConfig,
    node: Uuid,
    keep: fn(&Attempt) -> bool,
) -> Result<Vec<Uuid>> {
    let Some((_held, journal)) =
        open_recovery_journal(&config.state_dir, node, config.capacity.clone())?
    else {
        return Ok(vec![]);
    };
    let attempts = &journal.state().attempts;
    Ok(attempts
        .iter()
        .filter(|(_, a)| keep(a))
        .map(|(id, _)| *id)
        .collect())
}

fn open_recovery_journal(
    state_dir: &std::path::Path,
    node: Uuid,
    limits: Limits,
) -> Result<Option<(aq_node_service::owner_lock::OwnerLock, Journal)>> {
    let root = state_dir.join("journal");
    if std::fs::symlink_metadata(&root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let held = aq_node_service::session::own_state_root(state_dir)?;
    Ok(Some((held, Journal::open(&root, node, limits)?)))
}

/// Reconcile one preserved, physically stopped attempt using its original IDs
/// and outboxes. Repeated calls are safe after partial delivery/response loss.
/// A successful call does not authorize new execution or release local holds.
pub async fn reconcile_native(
    worker: &WorkerConfig,
    config: &NativeConfig,
    attempt: Uuid,
) -> Result<ReconcileDisposition> {
    let directory = completion_directory(worker, config, attempt);
    let (worker, config) = (worker.clone(), config.clone());
    crate::sandbox_driver::completion::bounded_owned(
        directory,
        attempt,
        crate::sandbox_driver::completion::Wait::ReconcileNative,
        async move { Box::pin(reconcile_inner(&worker, &config, attempt)).await },
    )
    .await
}

fn completion_directory(
    worker: &WorkerConfig,
    config: &NativeConfig,
    attempt: Uuid,
) -> Option<std::path::PathBuf> {
    let state = Journal::inspect(
        &config.state_dir.join("journal"),
        worker.node_id,
        config.capacity.clone(),
    )
    .ok()?;
    let host = state.attempts.get(&attempt)?.native_host.as_ref()?;
    Some(crate::native::launch::claude_driver_dir(
        &host.intent.host_root,
        host.intent.launch_id,
    ))
}

async fn reconcile_inner(
    worker: &WorkerConfig,
    config: &NativeConfig,
    attempt_id: Uuid,
) -> Result<ReconcileDisposition> {
    config.validate()?;
    ensure!(
        !super::resume_owner_wait(worker, config, attempt_id).await?,
        "attempt has a retained owner-wait parking receipt; AQ owns its continuation"
    );
    let held = aq_node_service::session::own_state_root(&config.state_dir)?;
    // Unlike run_once, never create a journal or a new boot/attempt identity.
    let mut journal = Journal::open(
        &config.state_dir.join("journal"),
        worker.node_id,
        config.capacity.clone(),
    )?;
    // R4: boxed, as are the inner futures below: an Attempt is about 35 KiB.
    let mut attempt = attempt_of(&journal, attempt_id)?;
    match pre_launch(&attempt) {
        Some(PreLaunch::NeverExecuted) => return Ok(ReconcileDisposition::NeverExecuted),
        Some(PreLaunch::PrepareUnconfirmed) => {
            let client = NativeClient::from_config(worker)?;
            return Box::pin(reconcile_prepared(&client, journal.state(), &attempt)).await;
        }
        Some(PreLaunch::Granted) => {
            return Err(RecoveryHold(
                "launch_closure_pending",
                anyhow::anyhow!("execution granted, no launch recorded"),
            )
            .into());
        }
        None => {}
    }
    // B5b/AQ-08: a granted Frozen-phase launch with no Running history never
    // started. Stop any host it configured, durably close it, and report the
    // closure; never relaunch it.
    if unstarted(&attempt) {
        return Box::pin(close_unstarted(
            worker,
            config,
            (&held, &mut journal),
            attempt_id,
        ))
        .await;
    }
    // MS1 restart drill: a node that died while its host ran left no stop in
    // the journal. Recover the host owner from its sealed intent, request a
    // stop, and retain the actual kernel stopped proof. Never relaunch.
    if let Some(h) = attempt.native_host.as_ref().filter(|h| h.stopped.is_none())
        && let Some(intent) = &h.host_intent
    {
        let last = h.running.as_ref().map(|r| &r.observation);
        let proof = aq_session_host::recover_stopped(&h.intent.host_root, intent, last)?;
        journal.native_stopped(attempt_id, &proof)?;
        let how = proof.observation().stop_reason.clone();
        tracing::warn!(%attempt_id, ?how, "recovered physical host stop after node restart");

        attempt = attempt_of(&journal, attempt_id)?;
    }
    // MS1 review: a host stop kills the node-side driver, not its docker-local
    // sandbox, where Claude would keep running with the attempt's token. Stop
    // (never destroy) any still-running sandbox of this attempt.
    if let Some(h) = attempt.native_host.as_ref() {
        stop_claude_sandbox(config, worker.node_id, attempt_id).await?;
        crate::play::revoke(&crate::native::launch::claude_driver_dir(
            &h.intent.host_root,
            h.intent.launch_id,
        ))
        .await?;
        crate::native::launch::wipe_claude_driver_secrets(
            &crate::native::launch::claude_driver_dir(&h.intent.host_root, h.intent.launch_id),
        );
    }
    let client = NativeClient::from_config(worker)?;
    replay::replay_stop(&client, &attempt, &mut |receipt| {
        check_root(config, &held)?;
        receipt.retain(&mut journal, attempt_id)
    })
    .await?;
    // A stop without a result claim: retain its worktree (checkpoint, push, receipt) before
    // the slot may be released. A docker-local attempt's work may still be in its stopped
    // sandbox: unless the live owner already pushed it, salvage copies it back first.
    if unclaimed_source_unretained(&attempt) {
        // Route the stopped sandbox through the existing no-claim retention
        // path too: falling through to salvage would synthesize a handoff claim
        // and skip the final-message evidence of this unclaimed stop.
        if let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) =
            &config.executor
            && attempt
                .result
                .as_ref()
                .is_some_and(|h| h.source.pushed.is_none())
        {
            let workspace = &attempt
                .result
                .as_ref()
                .context("result history absent")?
                .scope
                .workspace
                .path;
            copy_back_stopped_sandbox(
                settings.host.docker_local.clone(),
                worker.node_id,
                attempt_id,
                workspace,
                config.node_git.as_ref(),
            )
            .await?;
        }
        let roots = salvage_roots(journal.state().result_history(attempt_id)?)?;
        check_root(config, &held)?;
        let git = config.git_client(worker)?;
        let retained = Box::pin(crate::native::result::retain_unclaimed_after_restart(
            journal, attempt_id, roots, git, &client,
        ))
        .await
        .map_err(|e| {
            if e.is::<aq_node_git::client::WorkspaceChanged>() {
                RecoveryHold("result_source_workspace_changed", e).into()
            } else {
                e
            }
        })?;
        if let Some(retained) = retained {
            tracing::warn!(%attempt_id, head = %retained.head.hex,
                "attempt without a result claim: worktree source pushed and retained after restart");
            let final_message = super::final_message::after_restart(worker, config, &attempt).await;
            tracing::warn!(%attempt_id, head = %retained.head.hex, outcome = ?aq_admission::transport::ProcessOutcome::Unknown,
                ?final_message, "stopped without a result claim; retained head reported after restart");
            return Ok(ReconcileDisposition::UnclaimedSourceRetained);
        }
        return Ok(ReconcileDisposition::StopReported);
    }
    if attempt.result.as_ref().is_some_and(|h| {
        h.claim.is_none() && h.report.is_none() && h.source.has_confirmed_retention()
    }) {
        let final_message = super::final_message::after_restart(worker, config, &attempt).await;
        tracing::warn!(%attempt_id, ?final_message, "unclaimed retained stop final message replay");
    }
    // An acknowledged historical report can still owe source. Repair custody
    // before replaying a report that still needs an ACK.
    let resume_worktree = needs_pushed_retention_or_report(&attempt)
        || (worktree_claim(&attempt)
            && attempt.result.as_ref().is_some_and(|h| {
                (!needs_staging_evidence(h) || h.source.head.is_some() || h.report.is_some())
                    && (!h.source.has_confirmed_retention() || h.report.is_none())
            }));
    if !(resume_worktree || source_retention_unknown(&attempt)) {
        return replay::replay_result(&client, &attempt, |receipt| {
            check_root(config, &held)?;
            receipt.retain(&mut journal, attempt_id)
        })
        .await;
    }
    let history = journal.state().result_history(attempt_id)?;
    let roots = match salvage_roots(history) {
        Err(_)
            if resume_worktree
                && history.report.is_some()
                && matches!(history.source.pushed, Some(aq_node_git::Pushed::Conflict)) =>
        {
            return Box::pin(recover_retained_conflict(
                (worker, config),
                (&held, &mut journal),
                attempt_id,
                &client,
            ))
            .await;
        }
        other => other?,
    };
    let outcome = stopped_claim_outcome(&attempt, true);
    check_root(config, &held)?;
    Box::pin(finish_stopped(
        (worker, config),
        (journal, attempt_id),
        None,
        (roots, outcome),
    ))
    .await
    .map_err(|e| {
        if e.is::<aq_node_git::client::WorkspaceChanged>() {
            RecoveryHold("result_source_workspace_changed", e).into()
        } else {
            e
        }
    })?;
    Ok(ReconcileDisposition::ResultRecorded)
}

/// Older workers could acknowledge a result and remove its checkout after a
/// push conflict. The persisted stopped journal and exact local ref suffice
/// to retry that push even when the journal now lives in an archive.
async fn recover_retained_conflict(
    (worker, config): (&WorkerConfig, &NativeConfig),
    (held, journal): (&std::fs::File, &mut Journal),
    id: Uuid,
    client: &NativeClient,
) -> Result<ReconcileDisposition> {
    journal.salvage_result(id, None, aq_admission::transport::ProcessOutcome::Failed)?;
    let mut attempt = attempt_of(journal, id)?;
    let h = attempt.result.as_mut().context("retained result absent")?;
    let grant = attempt
        .source
        .as_ref()
        .and_then(|source| source.git_grant.clone())
        .context("retained result has no original Git grant")?;
    ensure!(
        grant.base == h.scope.source.base.hex
            && grant.repository_id == h.scope.source.repository_id,
        "retained result differs from its original Git grant"
    );
    let head = h
        .source
        .head
        .as_ref()
        .context("retained result has no frozen head")?
        .hex
        .clone();
    let expected = h.digest()?;
    let node = config
        .git_node(worker)
        .context("node Git required for retained result")?;
    check_root(config, held)?;
    let (pushed, tree_changed) = node.push_retained_result(id, grant, head.clone()).await?;
    h.source.pushed = Some(pushed.clone());
    check_root(config, held)?;
    let retention = crate::native::result::terminal_retention::confirm_pushed_attempt(
        client,
        &config.state_dir,
        &attempt,
        worker.node_id,
    )
    .await?;
    check_root(config, held)?;
    // Salvage changes only the local recovery anchor. Keep the old report
    // bytes, and persist publication and its receipt together.
    journal.update_result(id, &expected, |h, _| {
        h.source.pushed = Some(pushed);
        h.source.terminal_retention_receipt = Some(retention);
        Ok(())
    })?;
    tracing::info!(attempt_id = %id, %head, tree_changed, "recovered source for a historical result");
    let attempt = attempt_of(journal, id)?;
    replay::replay_result(client, &attempt, |receipt| {
        check_root(config, held)?;
        receipt.retain(journal, id)
    })
    .await
}

#[derive(Debug, PartialEq, Eq)]
pub enum SalvageDisposition {
    AlreadyReported,
    /// No result claim: the worktree source is retained centrally, no report is owed.
    SourceRetained,
    NotStarted,
    Salvaged,
    Unsalvageable(&'static str, Option<String>),
}
/// W4: after a crash or reboot, reports an interrupted docker-local attempt as a
/// Failed handoff result carrying the workspace its stopped sandbox saved, so its
/// successor starts from that work. Never invents a success; repeated calls are
/// safe (a recorded report gives AlreadyReported and posts nothing). The sandbox
/// is left stopped: releasing it stays an operator action.
pub async fn salvage_interrupted(
    worker: &WorkerConfig,
    config: &NativeConfig,
    attempt: Uuid,
) -> Result<SalvageDisposition> {
    let directory = completion_directory(worker, config, attempt);
    let (worker, config) = (worker.clone(), config.clone());
    crate::sandbox_driver::completion::bounded_owned(
        directory,
        attempt,
        crate::sandbox_driver::completion::Wait::ReconcileNative,
        async move { Box::pin(salvage_inner(&worker, &config, attempt)).await },
    )
    .await
}

async fn salvage_inner(
    worker: &WorkerConfig,
    config: &NativeConfig,
    attempt: Uuid,
) -> Result<SalvageDisposition> {
    if let Some(done) = settled(Box::pin(reconcile_inner(worker, config, attempt)).await?) {
        return Ok(done);
    }
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &config.executor
    else {
        return Ok(Unsalvageable("no_sandbox_executor", None));
    };
    let held = aq_node_service::session::own_state_root(&config.state_dir)?;
    let root = config.state_dir.join("journal");
    let journal = Journal::open(&root, worker.node_id, config.capacity.clone())?;
    let a = journal
        .state()
        .attempts
        .get(&attempt)
        .context("native recovery attempt absent")?;
    let (Some(h), Some(host)) = (a.result.clone().map(Box::new), a.native_host.as_ref()) else {
        return Ok(Unsalvageable("result_scope_absent", None));
    };
    let roots = salvage_roots(&h)?;
    // A handoff the service requested before the cut keeps its reason.
    let dir =
        crate::native::launch::claude_driver_dir(&host.intent.host_root, host.intent.launch_id);
    crate::play::revoke(&dir).await?;
    let reason = driver::read_handoff_marker(&dir.join(driver::HANDOFF_MARKER));
    let reason = reason.unwrap_or(aq_protocol::HandoffReason::Restart);
    // P18: an agent that ended by itself after re-adoption handed back its own result: it
    // keeps the driver's verdict. Every other interrupted attempt is a failed handoff.
    let own_claim = h.claim.as_ref().is_some_and(|c| !preserved(&c.bytes))
        || matches!(
            crate::native::result::retained_submission(&h.scope),
            Ok(Some(_))
        );
    let outcome = stopped_claim_outcome(a, own_claim);
    let needs_staging_evidence = needs_staging_evidence(&h);
    let claim = if h.claim.is_some() && !needs_staging_evidence {
        None
    } else {
        let mut backend =
            DockerLocalBackend::connect_unix(settings.host.docker_local.clone()).await?;
        let sandboxes = stopped_sandboxes(&mut backend, worker.node_id, attempt).await?;
        let container_id = match sandboxes.as_slice() {
            [sandbox] => backend.container_id(sandbox).await?,
            _ => None,
        };
        if h.claim.is_some()
            && let Err(reason) = driver::staging::recoverable(
                &h.scope.workspace.path,
                &sandboxes,
                container_id.as_deref(),
            )
        {
            return Ok(Unsalvageable(reason, None));
        }
        let max = u64::MAX;
        let backend = &backend;
        let archive = async |s: &SandboxIdentity| {
            let entries = backend.stopped_work_tree(s, max).await?;
            let entries =
                driver::projects::without_children(&h.scope.workspace.path, None, entries)?;
            let siblings = driver::projects::returned_trees(
                &h.scope.workspace.path,
                driver::projects::after_tree(max, &entries)?,
                |project, limit| async move {
                    Ok(backend.stopped_project_tree(s, project, limit).await?)
                },
            )
            .await?;
            driver::projects::refuse_credentials(&entries, &siblings)?;
            ensure!(
                container_id.is_some() && backend.container_id(s).await? == container_id,
                "sandbox container changed during salvage"
            );
            // Every tree passes its path checks before any checkout is written (`apply`
            // checks every sibling before its first write); disposable install links are dropped.
            let entries = salvage_tree(&h.scope.workspace.path, entries, config.node_git.as_ref())?;
            driver::projects::apply(&siblings)?;
            Ok(entries)
        };
        let stop = (host.stopped.as_ref()).map(|s| {
            crate::native::launch::host_stop_text(&dir, s.observation.stop_reason.as_deref())
        });
        let proof = stop.as_ref();
        if h.claim.is_some() {
            None
        } else {
            match Box::pin(salvage_claim(
                &h,
                (reason, proof),
                (&sandboxes, container_id.as_deref()),
                archive,
            ))
            .await?
            {
                Ok(claim) => Some(claim),
                Err((why, path)) => return Ok(Unsalvageable(why, path)),
            }
        }
    };
    check_root(config, &held)?;
    Box::pin(finish_stopped(
        (worker, config),
        (journal, attempt),
        claim,
        (roots, outcome),
    ))
    .await?;
    tracing::warn!(%attempt, ?reason, ?outcome, "interrupted attempt salvaged and reported");
    Ok(SalvageDisposition::Salvaged)
}
fn stopped_claim_outcome(a: &Attempt, own_claim: bool) -> aq_admission::transport::ProcessOutcome {
    if own_claim && let Some(host) = &a.native_host {
        let dir =
            crate::native::launch::claude_driver_dir(&host.intent.host_root, host.intent.launch_id);
        if crate::native::launch::driver_exit_success(&dir.join("exit.json")) == Some(true) {
            return aq_admission::transport::ProcessOutcome::Success;
        }
    }
    aq_admission::transport::ProcessOutcome::Failed
}
async fn finish_stopped(
    (worker, config): (&WorkerConfig, &NativeConfig),
    (journal, id): (Journal, Uuid),
    claim: Option<local::Submission>,
    (roots, outcome): (SalvageRoots, aq_admission::transport::ProcessOutcome),
) -> Result<()> {
    let git = config.git_client(worker)?;
    let recorded = &journal.state().attempts[&id];
    if source_retention_unknown(recorded)
        && recorded
            .source
            .as_ref()
            .is_none_or(|s| s.worktree.is_none())
    {
        let h = journal.state().result_history(id)?;
        git.register_result(h.scope.source.clone(), h.source.checkpoint.clone())
            .await?;
    }
    let transfer = crate::transfer_client::TransferClient::from_config(worker, 1)?;
    let client = NativeClient::from_config(worker)?;
    Box::pin(finish_salvage(
        journal,
        id,
        (claim, outcome),
        roots,
        git,
        &transfer,
        &client,
    ))
    .await
    .map(drop)
}
/// A stop without a result claim on a docker-local executor: before the worktree is
/// retained, copy the attempt's single stopped sandbox `/aq/work` (and returned sibling
/// projects) back into the attempt workspace, with the same checks as restart salvage
/// (one recorded sandbox, the same container, no credentials, no followed install links).
/// A sandbox that failed in preparation copies nothing. Any refusal is an error, so the
/// worktree is not retained without the sandbox's work and the slot stays held for salvage.
pub(crate) async fn copy_back_stopped_sandbox(
    docker: crate::backend::docker_local::DockerLocalConfig,
    node: Uuid,
    attempt: Uuid,
    workspace: &std::path::Path,
    node_git: Option<&aq_node_git::Config>,
) -> Result<Vec<String>> {
    let mut backend = DockerLocalBackend::connect_unix(docker).await?;
    let sandboxes = stopped_sandboxes(&mut backend, node, attempt).await?;
    let container_id = match sandboxes.as_slice() {
        [sandbox] => backend.container_id(sandbox).await?,
        _ => None,
    };
    let (sandbox, phase) =
        driver::staging::recoverable(workspace, &sandboxes, container_id.as_deref())
            .map_err(|why| anyhow::anyhow!("stopped sandbox not recoverable: {why}"))?;
    if matches!(phase, driver::staging::Phase::PrepareFailed) {
        return Ok(Vec::new());
    }
    let max = u64::MAX;
    let entries = backend.stopped_work_tree(sandbox, max).await?;
    let entries = driver::projects::without_children(workspace, None, entries)?;
    let backend = &backend;
    let siblings = driver::projects::returned_trees(
        workspace,
        driver::projects::after_tree(max, &entries)?,
        |project, limit| async move {
            Ok(backend
                .stopped_project_tree(sandbox, project, limit)
                .await?)
        },
    )
    .await?;
    driver::projects::refuse_credentials(&entries, &siblings)?;
    ensure!(
        container_id.is_some() && backend.container_id(sandbox).await? == container_id,
        "sandbox container changed during copy-back"
    );
    let entries = salvage_tree(workspace, entries, node_git)?;
    driver::projects::apply(&siblings)?;
    driver::sync_tree(workspace, &entries)
}
/// A reconciled attempt that needs no salvage: its report is recorded, or it never started.
fn settled(reconciled: ReconcileDisposition) -> Option<SalvageDisposition> {
    match reconciled {
        ReconcileDisposition::ResultRecorded => Some(SalvageDisposition::AlreadyReported),
        ReconcileDisposition::UnclaimedSourceRetained => Some(SalvageDisposition::SourceRetained),
        ReconcileDisposition::LaunchClosed | ReconcileDisposition::NeverExecuted => {
            Some(SalvageDisposition::NotStarted)
        }
        ReconcileDisposition::StopReported => None,
    }
}
/// The attempt's stopped sandboxes (reconcile_native stopped any still running).
/// A normal driver claim already follows copy-back. A preserved claim, or one a salvage
/// imported from the sandbox (recorded at the salvage revision), may have been journaled
/// after an unverified import. A driver claim recorded before the salvage marker was not:
/// re-running recovery after a failed report must not need the removed sandbox.
fn needs_staging_evidence(h: &crate::native::result::history::ResultHistory) -> bool {
    h.claim.as_ref().is_some_and(|claim| {
        preserved(&claim.bytes) || h.salvaged.is_some_and(|s| claim.recorded_revision >= s)
    })
}
async fn stopped_sandboxes(
    backend: &mut impl crate::backend::PlacementBackend,
    node: Uuid,
    attempt: Uuid,
) -> Result<Vec<SandboxIdentity>> {
    let owned = backend.list_owned(node).await?.into_iter();
    let mine =
        owned.filter(|e| e.sandbox.owner.attempt_id == attempt && e.state == SandboxState::Stopped);
    Ok(mine.map(|e| e.sandbox).collect())
}
/// Copies the stopped sandbox's `/aq/work` into the attempt's workspace and returns the
/// handoff claim, or why the work cannot be salvaged.
async fn salvage_claim(
    h: &crate::native::result::history::ResultHistory,
    (reason, proof): (aq_protocol::HandoffReason, Option<&Option<String>>),
    (sandboxes, container_id): (&[SandboxIdentity], Option<&str>),
    archive: impl AsyncFnOnce(&SandboxIdentity) -> Result<Vec<TreeEntry>>,
) -> Result<Result<local::Submission, Hold>> {
    use aq_agent_client::completion::storage::RetainedSubmissionError::{CustodyChanged, Invalid};

    let (sandbox, phase) =
        match driver::staging::recoverable(&h.scope.workspace.path, sandboxes, container_id) {
            Ok(proven) => proven,
            Err(reason) => return Ok(Err((reason, None))),
        };
    let original = match crate::native::result::retained_submission(&h.scope) {
        Ok(original) => original,
        Err(CustodyChanged) => return Ok(Err(("result_outbox_custody_unverified", None))),
        Err(Invalid) => return Ok(Err(("result_outbox_invalid", None))),
        Err(error) => return Err(error.into()),
    };
    let changed = match phase {
        driver::staging::Phase::PrepareFailed => Vec::new(),
        driver::staging::Phase::Started => {
            let copied = async {
                let entries = archive(sandbox).await?;
                driver::projects::refuse_credentials(&entries, &[])?;
                let entries = salvage_tree(&h.scope.workspace.path, entries, None)?;
                driver::sync_tree(&h.scope.workspace.path, &entries)
            };
            match copied.await {
                Ok(changed) => changed,
                Err(e) => return refusal(sandbox, e),
            }
        }
    };
    if let Some(original) = original {
        return Ok(Ok(original));
    }
    let conclusion = local::Conclusion::new(salvage_note(reason, &changed, proof))?;
    let input = local::SubmissionInput {
        schema_version: 1,
        conclusion,
    };
    Ok(Ok(local::Submission::new(h.scope.binding.clone(), input)?))
}

/// Holds a salvage the stopped sandbox's own content refuses (`workspace::salvage_hold`).
fn refusal<T>(sandbox: &SandboxIdentity, e: anyhow::Error) -> Result<Result<T, Hold>> {
    let Some(held) = aq_sandbox_archive::workspace::salvage_hold(&e) else {
        return Err(e);
    };
    tracing::error!(attempt_id = %sandbox.owner.attempt_id, backend_id = %sandbox.backend_id, "salvage refused, the sandbox stays stopped: {}: {e:#}", held.0);
    Ok(Err(held))
}

/// Stops any still-running docker-local sandbox while preserving its disk.
async fn stop_claude_sandbox(config: &NativeConfig, node: Uuid, attempt: Uuid) -> Result<()> {
    if let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &config.executor {
        super::claude_docker::stop_attempt_sandbox(&settings.host.docker_local, node, attempt)
            .await?;
    }
    Ok(())
}

/// A boxed copy of the attempt's history, made off the async frames (about 35 KiB).
fn attempt_of(journal: &Journal, id: Uuid) -> Result<Box<Attempt>> {
    Ok(Box::new(journal.state().result_attempt(id)?.clone()))
}
#[derive(Debug, PartialEq, Eq)]
enum PreLaunch {
    NeverExecuted,
    PrepareUnconfirmed,
    Granted,
}

/// Disposition of an attempt with no host or result history.
fn pre_launch(a: &Attempt) -> Option<PreLaunch> {
    if a.native_host.is_some() || a.result.is_some() {
        return None;
    }
    let granted = a.initial_grant.is_some() || a.phase_execution.is_some();
    let prepared = a.prepared.is_some() || a.phase_prepared.is_some();
    Some(
        match (
            granted || a.refresh_execution.is_some(),
            prepared || a.refresh_prepared.is_some(),
        ) {
            (false, false) => PreLaunch::NeverExecuted,
            (false, true) => PreLaunch::PrepareUnconfirmed,
            (true, _) => PreLaunch::Granted,
        },
    )
}

async fn reconcile_prepared(
    client: &NativeClient,
    state: &crate::native::journal::State,
    attempt: &Attempt,
) -> Result<ReconcileDisposition> {
    let reservation = &attempt.reservation;
    let request = Reconcile {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: state.identity.clone(),
        after_attempt: None,
        limit: 1,
        attempts: vec![ReconcileAttempt {
            binding: reservation.offer.offered.offer.binding.clone(),
            guardian_id: reservation.guardian_id,
            launch_id: reservation.launch_id,
            last_grant_id: None,
            journal: JournalEvidence::Recorded {
                revision: state.revision,
                digest: crate::native::journal::canonical_digest(state)?,
            },
        }],
    };
    let page = client.reconcile(&request).await?;
    match page.attempts.as_slice() {
        [ReconcileEntry::Current { authority }] => match &authority.phase {
            CurrentPhase::NeverGranted { closure } => {
                ensure!(closure.version.as_str() == "1"
                    && closure.id.as_str().strip_prefix("aq.never-granted/")
                        .is_some_and(|id| Uuid::parse_str(id).is_ok()),
                    "invalid never-granted closure identity");
                tracing::info!(attempt = %authority.binding.attempt_id, closure = %closure.id.as_str(),
                    "closed preparation confirmed by server; ready to archive the slot");
                Ok(ReconcileDisposition::NeverExecuted)
            }
            CurrentPhase::Released { release }
                if authority.versions.grant_revision > 0
                    && release.version.as_str() == "1"
                    && release.id.as_str() == format!("aq.granted-never-started/{}", reservation.offer.offered.offer.binding.attempt_id) =>
            {
                tracing::info!(attempt = %authority.binding.attempt_id, receipt = %release.id.as_str(),
                    "server settled the undelivered launch grant; ready to archive the slot");
                Ok(ReconcileDisposition::NeverExecuted)
            }
            CurrentPhase::Released { .. } | CurrentPhase::Stopped { .. }
            | CurrentPhase::Granted { started_operation_id: Some(_), .. } => Err(RecoveryHold(
                "prepare_history_conflict",
                anyhow::anyhow!("server history cannot establish that the launch missing from this journal never started"),
            ).into()),
            _ => anyhow::bail!("waiting for AQ to settle this preparation or its undelivered grant"),
        },
        [ReconcileEntry::Refused { code: FailureCode::UnknownOrNotOwned, .. }] => Err(RecoveryHold(
            "prepare_reconciliation_scope_refused",
            anyhow::anyhow!("the server could not identify this preparation in the worker's scope"),
        ).into()),
        _ => anyhow::bail!("waiting for AQ to settle this preparation or its undelivered grant"),
    }
}
/// A Frozen-phase launch whose host never recorded Running or a terminal.
fn unstarted(a: &Attempt) -> bool {
    (a.phase_acceptance.is_some() != a.refresh_acceptance.is_some())
        && a.native_host.as_ref().is_some_and(|h| {
            h.running.is_none()
                && h.started_receipt.is_none()
                && h.terminal.is_none()
                && h.refresh_terminal.is_none()
        })
}

async fn close_unstarted(
    worker: &WorkerConfig,
    config: &NativeConfig,
    (held, journal): (&std::fs::File, &mut Journal),
    attempt_id: Uuid,
) -> Result<ReconcileDisposition> {
    let attempt = attempt_of(journal, attempt_id)?;
    let h = attempt.native_host.as_ref().unwrap();
    if let (None, None, Some(_), Some(intent)) =
        (&h.closure, &h.stopped, &h.guardian, &h.host_intent)
    {
        // A guardian was started: stop it and retain its actual kernel proof.
        let proof = aq_session_host::recover_stopped(&h.intent.host_root, intent, None)?;
        check_root(config, held)?;
        journal.native_stopped(attempt_id, &proof)?;
        tracing::warn!(%attempt_id, "stopped the unstarted launch's host before closure");
    }
    stop_claude_sandbox(config, worker.node_id, attempt_id).await?;
    crate::play::revoke(&crate::native::launch::claude_driver_dir(
        &h.intent.host_root,
        h.intent.launch_id,
    ))
    .await?;
    crate::native::launch::wipe_claude_driver_secrets(&crate::native::launch::claude_driver_dir(
        &h.intent.host_root,
        h.intent.launch_id,
    ));
    let operation = Uuid::new_v4();
    check_root(config, held)?;
    let request = journal.native_closure(attempt_id, |a, revision, state| {
        closure_request(a, revision, state, operation)
    })?;
    let recorded = journal
        .state()
        .attempts
        .get(&attempt_id)
        .and_then(|a| a.native_host.as_ref())
        .and_then(|h| h.closure.as_ref())
        .is_some_and(|c| c.receipt.is_some());
    if recorded {
        return Ok(ReconcileDisposition::LaunchClosed);
    }
    let client = NativeClient::from_config(worker)?;
    let evidence = crate::native::launch::services::evidence(h, false).await?;
    let receipt = client
        .with_service_provisioning(evidence)
        .launch_closure(&request)
        .await?;
    check_root(config, held)?;
    journal.native_closure_receipt(attempt_id, receipt)?;
    tracing::warn!(%attempt_id, "granted launch closed before Started; awaiting server settlement");
    Ok(ReconcileDisposition::LaunchClosed)
}

#[cfg(test)]
#[path = "../../../tests/support/recovery_archive.rs"]
mod test_archive;
#[cfg(test)]
pub(crate) use test_archive::{StoppedArchive, claim_archive};
#[cfg(test)]
mod tests;
