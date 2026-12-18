//! Custody of stopped generations after terminal retention.
use super::*;
use aq_admission::{LaunchBinding, SessionIdentity};
use aq_node_service::ManagedCheckout;
use aq_worker::native::result::history::{ClaimRecord, StorageStage};
use serde::{Deserialize, Serialize};
use source::Source;
use terminal_retention::{Identity, Operation, read, started};

const INTENT: &str = "terminal-detach.json";

pub(in crate::service) fn pending(root: &Path) -> Result<Option<LaunchBinding>> {
    Ok(intent(root)?.map(|intent| match intent {
        Intent::Automatic(binding)
        | Intent::Owner {
            owner_confirmed: binding,
        } => binding,
    }))
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Intent {
    Owner { owner_confirmed: LaunchBinding },
    Automatic(LaunchBinding),
}

fn intent(root: &Path) -> Result<Option<Intent>> {
    read(&root.join(INTENT))?
        .map(|bytes| serde_json::from_slice(&bytes).context("invalid terminal detach intent"))
        .transpose()
}

pub(super) fn request_owner(
    root: &Path,
    held: &std::fs::File,
    binding: &LaunchBinding,
) -> Result<()> {
    aq_node_service::session::check_state_root(root, held)?;
    ensure!(
        pending(root)?.is_none(),
        "a terminal detach is already pending"
    );
    let intent = Intent::Owner {
        owner_confirmed: binding.clone(),
    };
    write_private(&root.join(INTENT), &serde_json::to_vec(&intent)?)?;
    held.sync_all().context("sync owner detach intent")
}

pub(super) fn fence(root: &Path, held: &std::fs::File, binding: &LaunchBinding) -> Result<()> {
    aq_node_service::session::check_state_root(root, held)?;
    match pending(root)? {
        Some(recorded) => ensure!(
            recorded == *binding,
            "automatic detach binding or generation changed"
        ),
        None => {
            ensure!(
                !started(root, binding.attempt_id)?,
                "terminal retention was journaled by the operator"
            );
            write_private(&root.join(INTENT), &serde_json::to_vec(binding)?)?;
        }
    }
    held.sync_all().context("sync automatic detach intent")
}

pub(in crate::service) async fn confirm(
    cfg: &NativeConfig,
    worker: &WorkerConfig,
    link: &ServerLink,
    attempt: Uuid,
) -> RecoverOutcome {
    match Box::pin(prepare(cfg, worker, link, attempt)).await {
        Ok((generation, managed)) => RecoverOutcome::TerminalRetained {
            attempt,
            generation,
            managed,
        },
        Err(error) => RecoverOutcome::Held(format!(
            "{}: {error:#}",
            held_attempt(
                error
                    .downcast_ref::<RecoveryHold>()
                    .map_or("terminal_retention_pending", |hold| hold.0),
                attempt
            )
        )),
    }
}

async fn prepare(
    cfg: &NativeConfig,
    worker: &WorkerConfig,
    link: &ServerLink,
    attempt: Uuid,
) -> Result<(u64, Option<ManagedCheckout>)> {
    let held = lock_recovery_scope(cfg)?;
    let journal = Journal::open(
        &cfg.state_dir.join("journal"),
        worker.node_id,
        cfg.capacity.clone(),
    )?;
    let a = journal
        .state()
        .attempts
        .get(&attempt)
        .context("detach attempt absent")?;
    ensure!(
        journal.state().attempts.len() == 1,
        "slot journal contains other attempts"
    );
    let offered = &a.reservation.offer.offered.offer;
    let binding = &offered.binding;
    let owner_detach = matches!(intent(&cfg.state_dir)?, Some(Intent::Owner { owner_confirmed }) if &owner_confirmed == binding);
    let history = a.result.as_ref().context("stopped result scope absent")?;
    let frozen_output = history.source.export.is_some();
    ensure!(
        &history.scope.binding.launch == binding
            && (owner_detach || (history.claim.is_some() && history.stop.is_some()))
            && history.receipt.is_none(),
        "expected a bound stopped result eligible for detachment"
    );
    verify_no_quarantine(&cfg.state_dir, attempt, history.claim.as_ref())?;
    let checkout = Source::recorded(&cfg.git_root, a, &history.scope)?;
    let primary = &history.scope.workspace.path;
    let result_root = cfg.state_dir.join("result").join(attempt.to_string());
    let source = a.source.as_ref().context("detach source absent")?;
    // Only Git checkout custody follows the granted PR branch. Terminal receipts
    // and the launch binding still belong to the assigned (possibly repair) task.
    let git_task = source.checkout_task(attempt)?;
    let manifest = source
        .manifest
        .as_ref()
        .context("admitted export absent from the journal")?;
    ensure!(
        history.scope.root == result_root,
        "result is outside the original slot generation"
    );
    let identity = if frozen_output {
        ensure!(
            !started(&cfg.state_dir, attempt)?,
            "terminal input custody was already journaled; reconcile the original operation with the AQ owner"
        );
        None
    } else {
        Some(Identity::from_attempt(
            a,
            worker.node_id,
            &manifest.checkpoint.hex,
        )?)
    };
    let roots = result::salvage_roots(history)?;
    let StorageStage::Ready { pins, .. } = &history.scope.storage else {
        bail!("stopped result storage is not ready");
    };
    let submission = aq_agent_client::completion::storage::retained_submission(
        &result_root,
        pins,
        &history.scope.binding,
    )
    .context("verify stopped result outbox")?;
    if frozen_output && let Some(submission) = submission {
        ensure!(
            history
                .claim
                .as_ref()
                .context("original result claim missing")?
                .submission()?
                == submission,
            "retained outbox differs from the original result claim; preserve the slot and escalate to the AQ owner"
        );
    }
    verify_sandbox(cfg, binding, owner_detach)
        .await
        .context("verify stopped sandbox custody")?;
    let git = cfg.git_client(worker)?;
    let managed = if frozen_output || owner_detach || matches!(checkout, Source::Managed(_)) {
        let head = match &history.source.checkpoint {
            Some(checkpoint) if frozen_output || !owner_detach => &checkpoint.source,
            _ => &manifest.checkpoint,
        };
        checkout.verify(&git, history, git_task, &head.hex).await?
    } else {
        None
    };
    let has_siblings = !aq_node_git::workspaces::load(primary)?
        .workspaces
        .is_empty();
    let primary = primary.clone();
    let binding = binding.clone();
    let generation = binding.assignment_generation;
    let repository = manifest.source.repository_id;
    // Keep the slot fenced until the custody move completes. For output transfers
    // the journal keeps the authoritative source receipt, including after a crash.
    fence(&cfg.state_dir, &held, &binding)?;
    if frozen_output {
        let transfer = TransferClient::from_config(worker, 1)?;
        let receipt = result::resume_frozen_output(journal, attempt, roots, git.clone(), &transfer)
            .await
            .context("reconcile original output custody with the AQ server")?;
        tracing::info!(%attempt, generation, transfer_id = %receipt.transfer_id,
            receipt_id = %receipt.receipt_id, checkpoint = %receipt.source.hex, "stopped output custody confirmed");
    }
    if managed.is_some() && !has_siblings {
        if let Some(identity) = identity {
            Operation::open(&cfg.state_dir, &held, identity)?
                .acknowledge(link)
                .await?;
        }
        return Ok((generation, managed));
    }
    let repositories = &cfg
        .node_git
        .as_ref()
        .context("node Git required for terminal checkout custody")?
        .repositories;
    ensure!(
        !repositories
            .canonicalize()
            .context("open node Git cache")?
            .starts_with(&cfg.state_dir),
        "node Git cache is inside the polling slot"
    );
    let node = git
        .node
        .context("node Git required for terminal checkout custody")?;
    if let Some(identity) = identity {
        if managed.is_none() {
            let generation = retain(
                &cfg.state_dir,
                &held,
                identity,
                link,
                &node,
                primary,
                (repository, git_task),
            )
            .await?;
            return Ok((generation, None));
        }
        Operation::open(&cfg.state_dir, &held, identity)?
            .acknowledge(link)
            .await?;
    }
    if managed.is_some() {
        node.retain_sibling_checkouts(attempt, primary).await?;
    } else {
        node.retain_checkouts(attempt, primary, repository, git_task)
            .await
            .context("preserve stopped Git checkouts")?;
    }
    Ok((generation, managed))
}

pub(super) fn verify_no_quarantine(
    root: &Path,
    attempt: Uuid,
    claim: Option<&ClaimRecord>,
) -> Result<()> {
    let marker = read(&root.with_file_name("held"))?;
    if let Some(bytes) = marker {
        let why = std::str::from_utf8(&bytes).context("invalid slot hold reason")?;
        let quarantine = match hold_code(why) {
            "credential_in_workspace" => Some("credential_in_workspace"),
            "copy_back_refused" => Some("copy_back_refused"),
            _ => None,
        };
        if let Some(code) = quarantine {
            return Err(RecoveryHold(
                code,
                anyhow::anyhow!("keep the quarantined sandbox and escalate to the AQ owner"),
            )
            .into());
        }
    }
    ensure!(
        !claim.is_some_and(|claim| aq_handoff_note::preserved_claim_bytes(&claim.bytes))
            && !preserved_sandbox_record(root, attempt).try_exists()?,
        "keep the credential or copy-back quarantine in place and escalate to the AQ owner"
    );
    Ok(())
}

pub(super) async fn retain(
    root: &Path,
    held: &std::fs::File,
    identity: Identity,
    link: &ServerLink,
    node: &aq_node_git::Node,
    primary: PathBuf,
    (repository, git_task): (Uuid, Uuid),
) -> Result<u64> {
    let (binding, _) = identity.scope();
    let (attempt, generation) = (binding.attempt_id, binding.assignment_generation);
    Operation::open(root, held, identity)?
        .acknowledge(link)
        .await?;
    node.retain_checkouts(attempt, primary, repository, git_task)
        .await
        .context("preserve stopped Git checkouts")?;
    Ok(generation)
}

async fn verify_sandbox(
    cfg: &NativeConfig,
    binding: &LaunchBinding,
    require_absent: bool,
) -> Result<()> {
    let SessionIdentity::Remote {
        node_id, boot_id, ..
    } = binding.session
    else {
        bail!("original remote sandbox binding absent");
    };
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &cfg.executor else {
        bail!("docker-local executor required for terminal custody");
    };
    let mut backend = DockerLocalBackend::connect_unix(settings.host.docker_local.clone()).await?;
    for entry in backend.list_owned(node_id).await? {
        if entry.sandbox.owner.attempt_id == binding.attempt_id {
            ensure!(
                !require_absent
                    && entry.sandbox.owner.boot_id == boot_id
                    && entry.state == SandboxState::Stopped,
                "sandbox of the stopped attempt is active or has a different owner"
            );
        }
    }
    Ok(())
}

pub(in crate::service) fn print_custody(layout: &Layout, slot: u32, node: Uuid) {
    let Ok(entries) = layout.slot_state(slot).read_dir() else {
        return;
    };
    for entry in entries.flatten() {
        let root = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("terminal-") {
            continue;
        }
        let Ok(Some(binding)) = pending(&root) else {
            println!("    terminal custody unreadable at {}", root.display());
            continue;
        };
        let attempt = binding.attempt_id;
        let generation = binding.assignment_generation;
        if matches!(binding.session, SessionIdentity::Remote { node_id, .. } if node_id == node)
            && root == layout.terminal_custody(slot, attempt, generation)
        {
            println!(
                "    retained attempt {attempt} generation {generation} at {}",
                root.display()
            );
            match layout.retained_checkout(slot, attempt, generation) {
                Ok(checkout) => println!("      checkout {}", checkout.display()),
                Err(error) => println!("      checkout unreadable: {error:#}"),
            }
            println!(
                "      result {}",
                root.join("result").join(attempt.to_string()).display()
            );
        } else {
            println!(
                "    terminal custody identity mismatch at {}",
                root.display()
            );
        }
    }
}
