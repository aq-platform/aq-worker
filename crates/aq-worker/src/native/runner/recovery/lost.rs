//! R15: the work of an attempt lost with its guardian (a reboot, a crash) reaches its task
//! branch before the server is asked to release it. Once released, the server refuses the
//! attempt's pushes and its next attempt starts without the work.
use super::*;

/// What became of a lost attempt's work before its release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LostWork {
    /// Nothing to push: no node-git worktree, or it holds nothing its task ref lacks.
    None,
    /// `commit` is on the task branch; with `copied`, it holds the stopped sandbox's tree.
    Pushed { commit: String, copied: bool },
    /// The server refused the push: the attempt no longer holds its task. The commit stays on
    /// the worktree's HEAD, and the slot's owed push keeps it under `refs/aq-kept`.
    Refused { copied: bool },
}

/// Copies the stopped sandbox's work into the lost attempt's worktree (unless its driver did,
/// before its claim), commits it and pushes HEAD to the attempt's task branch. A sandbox that
/// cannot be copied back leaves the commits its agent recorded, which are pushed alone. Safe to
/// repeat: a landed push owes nothing more. An error (the push did not land and was not
/// refused) is to be tried again before the release.
pub async fn push_lost_work(
    worker: &WorkerConfig,
    config: &NativeConfig,
    attempt: Uuid,
) -> Result<LostWork> {
    // shortcut: a managed clone (no node Git) is not pushed here; add it if such nodes return.
    let Some(node) = config.git_node(worker) else {
        return Ok(LostWork::None);
    };
    let owed = owed_source_candidates(config, worker.node_id)?;
    let Some(owed) = owed.into_iter().find(|c| c.attempt == attempt) else {
        return Ok(LostWork::None);
    };
    let copied = !owed.claimed && copy_back(worker, config, &owed).await;
    let tree = owed.claimed || copied;
    if !(node.owes_push(owed.worktree.clone(), attempt, tree)).await? {
        return Ok(LostWork::None);
    }
    match node
        .push_owed(owed.worktree, attempt, tree, owed.author)
        .await
    {
        Ok(aq_node_git::Pushed::Pushed { commit, .. }) => Ok(LostWork::Pushed { commit, copied }),
        Ok(aq_node_git::Pushed::Conflict) => anyhow::bail!("the task branch moved"),
        Err(e) if refused(&e, attempt) => Ok(LostWork::Refused { copied }),
        Err(e) => Err(e.context("push the lost attempt's work to its task branch")),
    }
}

fn refused(error: &anyhow::Error, attempt: Uuid) -> bool {
    (error.chain())
        .filter_map(|e| e.downcast_ref::<aq_node_git::PublicationRefused>())
        .any(|refusal| refusal.attempt == attempt)
}

/// Whether the stopped sandbox's tree is now in the worktree. A refusal (no sandbox, no
/// staging evidence, a credential in the tree) is logged and leaves the sandbox kept.
async fn copy_back(worker: &WorkerConfig, config: &NativeConfig, owed: &OwedSource) -> bool {
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &config.executor
    else {
        return false;
    };
    let copied = copy_back_stopped_sandbox(
        settings.host.docker_local.clone(),
        worker.node_id,
        owed.attempt,
        &owed.worktree,
        config.node_git.as_ref(),
    )
    .await;
    match copied {
        Ok(changed) => {
            tracing::warn!(attempt = %owed.attempt, changed = changed.len(),
                "lost attempt: stopped sandbox work copied back");
            true
        }
        Err(e) => {
            tracing::warn!(attempt = %owed.attempt,
                "lost attempt: stopped sandbox not copied back, its recorded commits are pushed alone: {e:#}");
            false
        }
    }
}
