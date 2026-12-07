//! Unattended custody of a stopped publication whose grant was refused.
use super::*;
use aq_admission::{LaunchBinding, SessionIdentity};
use aq_worker::native::result::history::StorageStage;
use terminal_retention::{Identity, Operation, read, started};

const INTENT: &str = "terminal-detach.json";

pub(in crate::service) fn pending(root: &Path) -> Result<Option<LaunchBinding>> {
    read(&root.join(INTENT))?
        .map(|bytes| {
            serde_json::from_slice(&bytes).context("invalid automatic terminal detach intent")
        })
        .transpose()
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
        Ok(generation) => RecoverOutcome::TerminalRetained {
            attempt,
            generation,
        },
        Err(error) => RecoverOutcome::Held(format!(
            "{}: {error:#}",
            held_attempt("terminal_retention_pending", attempt)
        )),
    }
}

async fn prepare(
    cfg: &NativeConfig,
    worker: &WorkerConfig,
    link: &ServerLink,
    attempt: Uuid,
) -> Result<u64> {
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
    let history = a.result.as_ref().context("stopped result scope absent")?;
    ensure!(
        &history.scope.binding.launch == binding
            && history.claim.is_some()
            && history.stop.is_some()
            && history.receipt.is_none(),
        "expected a bound stopped result with an unreported claim"
    );
    let primary = cfg.git_root.join("worktrees").join(attempt.to_string());
    let result_root = cfg.state_dir.join("result").join(attempt.to_string());
    let source = a.source.as_ref().context("detach source absent")?;
    let manifest = source
        .manifest
        .as_ref()
        .context("admitted export absent from the journal")?;
    ensure!(
        source.worktree.as_ref() == Some(&primary)
            && history.scope.workspace.path == primary
            && history.scope.managed_root == cfg.git_root
            && history.scope.root == result_root,
        "checkout or result is outside the original slot generation"
    );
    // The server confirms the admitted input export. The refused output stays
    // at its own local head and is never used as the server's retention identity.
    let identity = Identity::from_attempt(a, worker.node_id, &manifest.checkpoint.hex)?;
    fence(&cfg.state_dir, &held, binding)?;
    result::salvage_roots(history)?;
    let StorageStage::Ready { pins, .. } = &history.scope.storage else {
        bail!("stopped result storage is not ready");
    };
    aq_agent_client::completion::storage::retained_submission(
        &result_root,
        pins,
        &history.scope.binding,
    )
    .context("verify stopped result outbox")?;
    verify_sandbox(cfg, binding)
        .await
        .context("verify stopped sandbox custody")?;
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
    let node = cfg
        .git_client(worker)?
        .node
        .context("node Git required for terminal checkout custody")?;
    retain(
        &cfg.state_dir,
        &held,
        identity,
        link,
        &node,
        primary,
        manifest.source.repository_id,
    )
    .await
}

pub(super) async fn retain(
    root: &Path,
    held: &std::fs::File,
    identity: Identity,
    link: &ServerLink,
    node: &aq_node_git::Node,
    primary: PathBuf,
    repository: Uuid,
) -> Result<u64> {
    let (binding, task) = identity.scope();
    let (attempt, generation) = (binding.attempt_id, binding.assignment_generation);
    Operation::open(root, held, identity)?
        .acknowledge(link)
        .await?;
    node.retain_checkouts(attempt, primary, repository, task)
        .await
        .context("preserve stopped Git checkouts")?;
    Ok(generation)
}

async fn verify_sandbox(cfg: &NativeConfig, binding: &LaunchBinding) -> Result<()> {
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
                entry.sandbox.owner.boot_id == boot_id && entry.state == SandboxState::Stopped,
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
            let worktree = root.join("git/worktrees").join(attempt.to_string());
            println!(
                "    retained attempt {attempt} generation {generation} at {}",
                root.display()
            );
            println!("      checkout {}", worktree.display());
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
