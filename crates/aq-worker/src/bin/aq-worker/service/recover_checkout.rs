//! Owner recovery of a stopped attempt from its pinned, clean checkout.
pub(super) mod detach;
pub(super) mod diagnose;
mod source;
pub(super) mod terminal_retention;

use super::*;
use aq_admission::transport::ProcessOutcome;
use aq_agent_result_local::{Conclusion, Submission, SubmissionInput};
use aq_worker::{
    backend::{PlacementBackend, SandboxState, docker_local::DockerLocalBackend},
    native::{http::NativeClient, journal::Journal, result, runner::lock_recovery_scope},
    transfer_client::TransferClient,
};

#[derive(Args)]
pub struct Checkout {
    #[arg(long)]
    profile: String,
    #[arg(long)]
    node: u32,
    #[arg(long)]
    slot: u32,
    #[arg(long)]
    attempt_id: Uuid,
    #[arg(long)]
    expected_head: String,
    /// Use the original clean checkout and keep the credential-quarantined sandbox stopped.
    #[arg(long)]
    original_checkpoint: bool,
    /// Reconcile stopped source custody with the enrolled node credential.
    #[arg(long)]
    terminal_retention: bool,
    /// Let the service detach a confirmed generation after verifying its sandbox is absent.
    #[arg(
        long,
        requires = "terminal_retention",
        conflicts_with = "original_checkpoint"
    )]
    detach: bool,
}
impl Checkout {
    pub(super) async fn run(&self) -> Result<()> {
        run(self).await
    }
}

async fn run(args: &Checkout) -> Result<()> {
    let (node, slot, attempt) = (args.node, args.slot, args.attempt_id);
    let head = args.expected_head.as_str();
    let (original_checkpoint, terminal_retention) =
        (args.original_checkpoint, args.terminal_retention);
    ensure!(
        !args.detach || (terminal_retention && !original_checkpoint),
        "detachment requires terminal retention and an absent sandbox"
    );
    ensure!(
        terminal_retention::valid_checkpoint(head),
        "expected a full lowercase Git commit"
    );
    let (machine, service) = loaded(&args.profile)?;
    ensure!(
        machine.enrolled_nodes().contains(&node)
            && (1..=aq_protocol::MAX_NODE_SLOTS).contains(&slot),
        "unknown node or slot"
    );
    let layout = machine.for_node(node);
    let enrollment = layout.slot_enrollment(slot);
    let worker = WorkerConfig::load(&enrollment)?;
    let ctx = SlotContext {
        slot,
        node_id: worker.node_id,
        enrollment,
        state_dir: std::fs::canonicalize(layout.current(slot))?,
        git_socket: layout.git_socket(slot),
        host_root: layout.host_root(slot),
        hold: std::time::Duration::ZERO,
    };
    let cfg = slot_native_config(&service.native_template, &ctx)?;
    let held = lock_recovery_scope(&cfg)?;
    ensure!(
        detach::pending(&cfg.state_dir)?.is_none(),
        "terminal detachment is pending for this slot; see service status"
    );
    let journal = Journal::open(
        &cfg.state_dir.join("journal"),
        worker.node_id,
        cfg.capacity.clone(),
    )?;
    let a = journal
        .state()
        .attempts
        .get(&attempt)
        .context("attempt absent from this slot")?;
    ensure!(
        terminal_retention || !terminal_retention::started(&cfg.state_dir, attempt)?,
        "terminal retention is already journaled for this attempt; retry with --terminal-retention"
    );
    let history = a.result.as_ref().context("result scope absent")?;
    let frozen_output = history.source.export.is_some();
    if frozen_output {
        ensure!(
            args.detach,
            "recover a frozen output with --terminal-retention --detach"
        );
        ensure!(
            !terminal_retention::started(&cfg.state_dir, attempt)?,
            "terminal input custody was already journaled; reconcile the original operation with the AQ owner"
        );
        detach::verify_no_quarantine(&cfg.state_dir, attempt, history.claim.as_ref())?;
        ensure!(
            history
                .source
                .checkpoint
                .as_ref()
                .is_some_and(|c| c.source.hex == head),
            "expected head differs from the original frozen output checkpoint"
        );
    }
    ensure!(
        !args.detach || journal.state().attempts.len() == 1,
        "slot journal contains other attempts"
    );
    let hold = layout.held_reason(slot);
    let reason = hold.as_deref().map(hold_code);
    // A hold that names its attempt is recovered only for that attempt.
    ensure!(
        hold.as_deref()
            .and_then(hold_attempt)
            .is_none_or(|named| named == attempt),
        "the slot is held for another attempt"
    );
    let claim = if terminal_retention {
        ensure!(
            history.receipt.is_none(),
            "attempt already has a recorded result"
        );
        None
    } else {
        let claim = handoff_claim(history, head, original_checkpoint, reason)?;
        if let Some(receipt) = &history.receipt {
            write_private(&layout.recovery_recorded(slot), attempt.as_bytes())?;
            println!(
                "Failed handoff already recorded for attempt {attempt}, report {}",
                receipt.report_id
            );
            return Ok(());
        }
        history.claim.is_none().then_some(claim)
    };
    ensure!(
        a.native_host
            .as_ref()
            .and_then(|h| h.stopped.as_ref())
            .is_some(),
        "physical stop proof missing"
    );
    let roots = result::salvage_roots(history)?;
    let checkout = source::Source::recorded(&cfg.git_root, a, &history.scope)?;
    ensure!(
        terminal_retention || matches!(checkout, source::Source::Linked),
        "bundle-backed checkout recovery requires --terminal-retention"
    );
    let offer = &a.reservation.offer.offered.offer;
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &cfg.executor else {
        bail!("docker-local executor required")
    };
    let mut backend = DockerLocalBackend::connect_unix(settings.host.docker_local.clone()).await?;
    let sandboxes = backend
        .list_owned(worker.node_id)
        .await?
        .into_iter()
        .filter(|entry| entry.sandbox.owner.attempt_id == attempt);
    let sandbox_states = sandboxes
        .map(|entry| {
            ensure!(
                !terminal_retention
                    || matches!(offer.binding.session, aq_admission::SessionIdentity::Remote { boot_id, .. }
                        if entry.sandbox.owner.boot_id == boot_id),
                "sandbox boot differs from the original launch; keep the hold and escalate to the AQ owner"
            );
            Ok(entry.state)
        })
        .collect::<Result<Vec<_>>>()?;
    if frozen_output {
        ensure!(
            sandbox_states.is_empty(),
            "attempt sandbox still exists; keep the hold"
        );
    } else {
        validate_recovery_source(
            original_checkpoint,
            reason,
            a.source
                .as_ref()
                .and_then(|s| s.manifest.as_ref())
                .map(|m| m.checkpoint.hex.as_str()),
            head,
            &sandbox_states,
        )?;
    }
    let identity = (terminal_retention && !frozen_output)
        .then(|| terminal_retention::Identity::from_attempt(a, worker.node_id, head))
        .transpose()?;
    layout.slot_runtime_for_recovery(slot)?;
    let helper =
        aq_node_service::AqGit::start(&service.aq_git, &cfg.state_dir, &cfg.git_socket).await?;
    let verified = async {
        let git = cfg.git_client(&worker)?;
        checkout
            .verify(&git, history, offer.manifest.bindings.task_id, head)
            .await?;
        aq_node_service::session::check_state_root(&cfg.state_dir, &held)?;
        Ok::<_, anyhow::Error>(git)
    }
    .await;
    if frozen_output {
        let binding = offer.binding.clone();
        let stopped = helper.stop().await;
        let git = verified?;
        stopped?;
        let transfer = TransferClient::from_config(&worker, 1)?;
        let receipt = result::resume_frozen_output(journal, attempt, roots, git, &transfer)
            .await
            .context("reconcile original output custody with the AQ server")?;
        detach::request_owner(&cfg.state_dir, &held, &binding)?;
        println!(
            "Confirmed output custody for attempt {attempt}, checkpoint {head}, receipt {}. The slot service will verify and detach the stopped generation.",
            receipt.receipt_id
        );
        return Ok(());
    }
    if let Some(identity) = identity {
        let prepared = (|| {
            verified?;
            let enrollment = EnrollmentFile::load(&ctx.enrollment)?;
            ensure!(
                enrollment.node_id == worker.node_id && enrollment.server_url == worker.server_url,
                "enrollment scope changed during terminal retention recovery"
            );
            let link = ServerLink::from_enrollment(&enrollment)?;
            let operation = terminal_retention::Operation::open(&cfg.state_dir, &held, identity)?;
            Ok::<_, anyhow::Error>((operation, link))
        })();
        // Keep the recovery lock and the durable fence. Stop the helper before
        // any network I/O so a crash during confirmation cannot strand its socket.
        let stopped = helper.stop().await;
        let (operation, link) = prepared?;
        stopped?;
        let receipt_id = operation
            .acknowledge(&link)
            .await
            .context("terminal retention recovery held")?;
        if args.detach {
            detach::request_owner(&cfg.state_dir, &held, &offer.binding)?;
            println!(
                "Confirmed terminal retention for attempt {attempt}, operation {receipt_id}. The slot service will verify and detach the stopped generation."
            );
            return Ok(());
        }
        println!(
            "Confirmed terminal retention for attempt {attempt}, operation {receipt_id}. The checkout, sandbox custody and slot hold remain in place."
        );
        return Ok(());
    }
    let outcome = async {
        let git = verified?;
        if original_checkpoint {
            let marker = preserved_sandbox_record(&cfg.state_dir, attempt);
            let proof = serde_json::json!({"attempt_id":attempt,"checkpoint":head,"reason":reason});
            aq_node_service::write_private(&marker, &serde_json::to_vec(&proof)?)?;
        }
        let transfer = TransferClient::from_config(&worker, 1)?;
        let client = NativeClient::from_config(&worker)?;
        result::finish_salvage(
            journal,
            attempt,
            (claim, aq_admission::transport::ProcessOutcome::Failed),
            roots,
            git,
            &transfer,
            &client,
        )
        .await
        .map(|receipt| receipt.report_id)
    }
    .await;
    let stopped = helper.stop().await;
    let report_id = outcome?;
    stopped?;
    write_private(&layout.recovery_recorded(slot), attempt.as_bytes())?;
    println!(
        "Recorded failed handoff from retained commit {head} for attempt {attempt}, report {report_id}"
    );
    Ok(())
}

fn handoff_claim(
    history: &result::history::ResultHistory,
    head: &str,
    original_checkpoint: bool,
    reason: Option<&str>,
) -> Result<Submission> {
    let quarantine = match reason {
        Some("copy_back_refused") => "after its copy-back paths were refused",
        _ => "after a credential check",
    };
    let note = if original_checkpoint {
        Conclusion::new(format!(
            "Outcome: failed. The owner verified the retained checkout at the original input checkpoint {head}. The stopped sandbox remains quarantined {quarantine}. Its contents were excluded from the recovered source. Continue from the original checkout and perform the required checks."
        ))?
    } else {
        Conclusion::new(format!(
            "Outcome: failed. Owner recovered the retained Git checkout at {head}. The attempt stopped without a result and its sandbox is absent. Sandbox-only edits are unknown. Verify the checkout and required checks in the replacement attempt."
        ))?
    };
    let claim = Submission::new(
        history.scope.binding.clone(),
        SubmissionInput {
            schema_version: 1,
            conclusion: note,
        },
    )?;
    if let Some(existing) = &history.claim {
        ensure!(
            history.salvaged.is_some()
                && existing.submission()? == claim
                && history
                    .stop
                    .as_ref()
                    .is_some_and(|s| matches!(s.outcome, ProcessOutcome::Failed)),
            "attempt already has a different result"
        );
    } else {
        ensure!(
            history.stop.is_none()
                && history.report.is_none()
                && history.source.checkpoint.is_none(),
            "attempt already has a result in progress"
        );
    }
    Ok(claim)
}

fn validate_recovery_source(
    original_checkpoint: bool,
    held_reason: Option<&str>,
    admitted_head: Option<&str>,
    expected_head: &str,
    sandboxes: &[SandboxState],
) -> Result<()> {
    if original_checkpoint {
        // The sandbox's content cannot be taken (a credential, or paths the copy-back
        // refuses): the original checkout is recovered and the sandbox stays quarantined.
        ensure!(
            matches!(
                held_reason,
                Some("credential_in_workspace" | "copy_back_refused")
            ),
            "slot is not held for credential or copy-back inspection"
        );
        ensure!(
            admitted_head == Some(expected_head),
            "requested checkout is not the original input checkpoint"
        );
        ensure!(
            matches!(sandboxes, [SandboxState::Stopped]),
            "expected one stopped sandbox for that attempt"
        );
    } else {
        ensure!(
            held_reason == Some("sandbox_absent"),
            "slot is not held for an absent sandbox"
        );
        ensure!(sandboxes.is_empty(), "attempt sandbox still exists");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_output_quarantine_keeps_the_historical_hold() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("current");
        std::fs::create_dir(&current).unwrap();
        let attempt = Uuid::new_v4();
        for code in ["credential_in_workspace", "copy_back_refused"] {
            let marker = current.with_file_name("held");
            let why = held_attempt(code, attempt);
            write_private(&marker, why.as_bytes()).unwrap();
            for _ in 0..2 {
                let error = detach::verify_no_quarantine(&current, attempt, None).unwrap_err();
                assert_eq!(error.downcast_ref::<RecoveryHold>().unwrap().0, code);
                assert_eq!(std::fs::read_to_string(&marker).unwrap(), why);
                assert!(detach::pending(&current).unwrap().is_none());
            }
        }
    }

    #[test]
    fn quarantined_recovery_requires_original_source_and_a_single_stopped_sandbox() {
        let reason = Some("credential_in_workspace");
        let original = Some("original-head");
        let stopped = [SandboxState::Stopped];
        assert!(
            validate_recovery_source(true, reason, original, "original-head", &stopped).is_ok()
        );
        assert!(
            validate_recovery_source(true, reason, original, "different-head", &stopped).is_err()
        );
        assert!(
            validate_recovery_source(
                true,
                Some("sandbox_absent"),
                original,
                "original-head",
                &stopped
            )
            .is_err()
        );
        assert!(validate_recovery_source(true, reason, original, "original-head", &[]).is_err());
        assert!(
            validate_recovery_source(
                true,
                reason,
                original,
                "original-head",
                &[SandboxState::Running]
            )
            .is_err()
        );
        assert!(
            validate_recovery_source(
                true,
                reason,
                original,
                "original-head",
                &[SandboxState::Stopped, SandboxState::Stopped]
            )
            .is_err()
        );
        assert!(
            validate_recovery_source(false, Some("sandbox_absent"), None, "another-head", &[])
                .is_ok()
        );
    }

    /// MS1 2026-12-05: a slot held because the copy-back refused the stopped sandbox's paths
    /// is recovered like a credential quarantine (the original input checkpoint, the one
    /// stopped sandbox kept), and only like that.
    #[test]
    fn a_refused_copy_back_recovers_only_the_original_checkpoint() {
        let held = held_attempt("copy_back_refused", Uuid::from_u128(7));
        let reason = Some(hold_code(&held));
        let original = Some("original-head");
        let stopped = [SandboxState::Stopped];
        assert!(
            validate_recovery_source(true, reason, original, "original-head", &stopped).is_ok()
        );
        assert!(validate_recovery_source(true, reason, original, "agent-head", &stopped).is_err());
        assert!(validate_recovery_source(false, reason, original, "original-head", &[]).is_err());
        assert!(validate_recovery_source(true, reason, original, "original-head", &[]).is_err());
        // A hold written before reasons named their attempt still reads as its code.
        let legacy = Some(hold_code("sandbox_absent\n"));
        assert!(validate_recovery_source(false, legacy, None, "head", &[]).is_ok());
    }
}
