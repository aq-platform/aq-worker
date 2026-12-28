//! Stopped-only, finite source effects through the original Git owner.
use super::*;
mod export;
use crate::{
    source::{GitAction, GitClient, GitManifest, PendingGitOperation},
    source_transfer::{
        UploadState,
        steps::{self, UploadAcknowledgment},
    },
    transfer_client::{TransferClient, TransferHttpError},
};
use aq_worker_protocol::{
    AttemptRef, NodeIdentity, SourceRole, TransferFile, TransferManifest, TransferStatus,
    TransferStatusRequest, Validate as _,
};
use export::verify_export;
use sha2::{Digest as _, Sha256};
use std::io::Read;
#[cfg(test)]
#[path = "../../../tests/source/managed_recording.rs"]
mod managed_recording;
impl InputPipeline {
    /// Retains any committed or pushed worktree branch head in the durable result journal.
    /// Returns `Ok(true)` if the branch head is already pushed to the remote task ref.
    pub async fn retain_branch_head_if_pushed(&self, id: Uuid) -> Result<bool> {
        let node = self
            .results
            .custody(id)?
            .and_then(|c| c.scope.inputs.workspace().git().node.clone());
        self.retain_branch_head_with_node(id, node).await
    }

    pub(crate) async fn retain_branch_head_with_node(
        &self,
        id: Uuid,
        node: Option<Arc<aq_node_git::Node>>,
    ) -> Result<bool> {
        let (worktree, already_pushed) = self
            .storage(move |owner| {
                let a = owner.journal.state().result_attempt(id)?;
                let worktree = a.source.as_ref().and_then(|s| s.worktree.clone());
                let pushed = a.result.as_ref().is_some_and(|h| h.source.pushed.is_some());
                Ok((worktree, pushed))
            })
            .await?;
        if already_pushed {
            return Ok(true);
        }
        let (Some(node), Some(path)) = (node, worktree) else {
            return Ok(false);
        };
        let branch = node.inspect_branch_head(path, id).await?;
        if !branch.committed && branch.pushed.is_none() {
            return Ok(false);
        }
        let is_pushed = branch.pushed.is_some();
        self.storage(move |owner| {
            let digest = owner.journal.state().result_history(id)?.digest()?;
            owner.journal.update_result(id, &digest, move |h, _| {
                if h.source.head.is_none() {
                    h.source.head = Some(branch.head);
                }
                if h.source.pushed.is_none() {
                    h.source.pushed = branch.pushed;
                }
                Ok(())
            })?;
            Ok(())
        })
        .await?;
        Ok(is_pushed)
    }

    /// Retains source through the stopped owner, with a bounded upload and durable intents.
    pub async fn retain_result_source(
        &self,
        stopped: &DurableStoppedResult,
        client: &TransferClient,
    ) -> Result<()> {
        retain(&Live(self, stopped), client, &self.client).await
    }
    /// Retains the worktree source of a stop that left no result claim: checkpoint commit
    /// (uncommitted changes included), push to the attempt's aq-git task branch and the
    /// durable terminal-retention receipt. Returns `None` when the attempt has no worktree.
    pub async fn retain_unclaimed_source(
        &self,
        stopped: &UnclaimedStop,
    ) -> Result<Option<UnclaimedRetention>> {
        retain_unclaimed(&UnclaimedLive(self, stopped), &self.client).await
    }
    /// Removes a worktree attempt's worktree once its report is recorded.
    pub async fn end_result_source(&self, stopped: &DurableStoppedResult) {
        cleanup(&Live(self, stopped)).await;
    }
}
pub(super) async fn cleanup<O: StoppedOwner>(o: &O) {
    let (Some(node), Ok(h)) = (o.git().node.clone(), snapshot(o).await) else {
        return;
    };
    let id = o.attempt_id();
    if let Err(error) = node.end_siblings(&h.scope.workspace.path).await {
        tracing::warn!(attempt_id=%id, %error, "sibling worktrees not removed");
    }
    if h.source.has_confirmed_retention()
        && h.receipt.is_some()
        && let Err(error) = node.end(h.scope.workspace.path).await
    {
        tracing::warn!(attempt_id=%id, %error, "attempt worktree not removed");
    }
}
/// After the stopped-writer proof: commit and push under the grant's lease.
async fn push<O: StoppedOwner>(o: &O) -> Result<bool> {
    o.verify()?;
    let id = o.attempt_id();
    let (path, required) = o
        .journal(move |j| {
            let attempt = &j.state().attempts[&id];
            Ok((
                attempt.source.as_ref().and_then(|s| s.worktree.clone()),
                attempt.reservation.workspace_required,
            ))
        })
        .await?;
    let expected = snapshot(o).await?;
    let needs_tree_observation = expected.claim.is_some() && expected.report.is_none();
    if path.is_some()
        && expected.source.has_confirmed_retention()
        && (!needs_tree_observation || expected.source.commit_tree_changed.is_some())
    {
        return Ok(true);
    }
    ensure!(
        required == aq_node_git::workspaces::load(&expected.scope.workspace.path)?.has_resources(),
        "workspace_required_mismatch: frozen supplemental result plan absent or changed",
    );
    ensure!(
        !required || o.git().node.is_some(),
        "supplemental result needs node Git"
    );
    if let Some(node) = o.git().node.clone() {
        node.finish_siblings_with_checkpoint(
            id,
            &expected.scope.workspace.path,
            expected.scope.git_author.clone(),
            Some(expected.scope.operations.checkpoint),
        )
        .await?;
        o.verify()?;
    }
    let Some(path) = path else {
        return Ok(false);
    };
    let node = o.git().node.clone().context("node git is not configured")?;
    // A legacy push projection is not a retention receipt. Retry under the
    // original lease using the exact frozen head, including after a lost reply.
    let frozen = expected
        .source
        .head
        .clone()
        .or_else(|| match &expected.source.pushed {
            Some(aq_node_git::Pushed::Pushed { commit, .. }) => {
                Some(aq_worker_protocol::ObjectId {
                    algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
                    hex: commit.clone(),
                })
            }
            _ => None,
        });
    // A failed push (a moved task ref included) is an error: the commit stays on the
    // worktree's HEAD, the report waits, and each recovery pass retries. Never forced.
    let pushed = if let Some(pushed) = expected
        .source
        .pushed
        .as_ref()
        .filter(|_| expected.source.has_confirmed_retention())
    {
        pushed.clone()
    } else {
        node.finish_result_with_checkpoint(
            path.clone(),
            id,
            expected.scope.git_author.clone(),
            frozen.clone(),
            Some(aq_node_git::lfs::LfsCheckpoint {
                operation: expected.scope.operations.checkpoint,
                binding_generation: expected.scope.source.binding_generation,
            }),
            async |head| {
                update(o, expected.digest()?, move |h| {
                    h.source.head = Some(head);
                    Ok(())
                })
                .await?;
                o.verify()
            },
        )
        .await?
    };
    // Only tells the server a zero-turn stop pushed nothing of the agent's: never blocks.
    let started_head = node.started_head(path.clone(), id).await.ok().flatten();
    // A legacy report is immutable. Repair its source without changing its conclusion.
    let tree_changed = if needs_tree_observation {
        Some(
            node.result_tree_changed(path, id, expected.scope.source.base.hex.clone(), &pushed)
                .await?,
        )
    } else {
        None
    };
    let digest = snapshot(o).await?.digest()?;
    update(o, digest, move |h| {
        if h.source.head.is_none() {
            h.source.head = frozen;
        }
        if let Some(tree_changed) = tree_changed {
            h.source.commit_tree_changed = Some(tree_changed);
        }
        h.source.pushed = Some(pushed);
        h.source.started_head = started_head;
        Ok(())
    })
    .await?;
    Ok(true)
}
pub(super) async fn snapshot<O: StoppedOwner>(o: &O) -> Result<ResultHistory> {
    o.verify()?;
    let id = o.attempt_id();
    o.journal(move |j| j.state().result_history(id).cloned())
        .await
}
async fn update(
    o: &impl StoppedOwner,
    digest: Digest,
    change: impl FnOnce(&mut ResultHistory) -> Result<()> + Send + 'static,
) -> Result<ResultHistory> {
    o.verify()?;
    let id = o.attempt_id();
    o.journal(move |j| j.update_result(id, &digest, |h, _| change(h)))
        .await
}
pub(super) async fn retain(
    o: &impl StoppedOwner,
    transfer: &TransferClient,
    client: &NativeClient,
) -> Result<()> {
    if push(o).await? {
        confirm_terminal_retention(o, client).await?;
    } else {
        {
            let _lane = o.source_lane()?;
            git_effect(o, "checkpoint").await?;
            git_effect(o, "export").await?;
        }
        complete_upload(o, transfer).await?;
    }
    Ok(())
}
/// What a stop without a result claim retained centrally.
#[derive(Clone, Debug)]
pub struct UnclaimedRetention {
    pub attempt_id: Uuid,
    /// The checkpoint commit pushed to the attempt's task branch.
    pub head: aq_worker_protocol::ObjectId,
    pub pushed: aq_node_git::Pushed,
    /// The server's terminal-retention receipt reference.
    pub terminal_retention: aq_session_protocol::ArtifactRef,
}
/// A stop without a result claim: commit the worktree (uncommitted changes included), push
/// it to the attempt's task branch and durably journal the server terminal-retention receipt,
/// through the same crash-safe steps as a claimed worktree result. No claim, no report.
/// `None`: the attempt has no linked worktree (a bundle capture needs a claim).
pub(super) async fn retain_unclaimed<O: StoppedOwner>(
    o: &O,
    client: &NativeClient,
) -> Result<Option<UnclaimedRetention>> {
    ensure!(
        snapshot(o).await?.claim.is_none(),
        "unclaimed source retention for a claimed result"
    );
    if !push(o).await? {
        return Ok(None);
    }
    confirm_terminal_retention(o, client).await?;
    let h = snapshot(o).await?;
    Ok(Some(UnclaimedRetention {
        attempt_id: o.attempt_id(),
        head: h.source.head.context("retained head absent")?,
        pushed: h.source.pushed.context("retained push absent")?,
        terminal_retention: h
            .source
            .terminal_retention_receipt
            .context("terminal retention receipt absent")?,
    }))
}
/// After the worktree commit has been pushed to central `aq-git`, obtain and durably
/// journal the server terminal-retention receipt before reporting the result or releasing
/// the slot. Uses the crash-safe request/receipt outbox (`terminal_retention::Operation`).
async fn confirm_terminal_retention<O: StoppedOwner>(o: &O, client: &NativeClient) -> Result<()> {
    o.verify()?;
    let id = o.attempt_id();
    let (state_dir, node_id, expected_digest, already, attempt) = o
        .journal(move |j| {
            let state_dir = j.state_dir().to_path_buf();
            let node_id = j.state().identity.node_id;
            let a = j.state().result_attempt(id)?;
            let h = a.result.as_ref().context("result history absent")?;
            let already = h.source.terminal_retention_receipt.is_some();
            let digest = h.digest()?;
            Ok((state_dir, node_id, digest, already, Box::new(a.clone())))
        })
        .await?;
    if already {
        return Ok(());
    }
    let retention =
        super::terminal_retention::confirm_pushed_attempt(client, &state_dir, &attempt, node_id)
            .await?;
    o.verify()?;
    update(o, expected_digest, move |h| {
        h.source.terminal_retention_receipt = Some(retention);
        Ok(())
    })
    .await?;
    Ok(())
}
pub(super) async fn complete_upload(
    o: &impl StoppedOwner,
    transfer: &TransferClient,
) -> Result<()> {
    for _ in 0..transfer_bound(&snapshot(o).await?)? {
        let _lane = o.source_lane()?;
        if transfer_step(o, transfer).await? {
            return Ok(());
        }
    }
    anyhow::bail!("native result source transfer step bound exhausted")
}
pub(super) async fn verify_upload_replay(client: &TransferClient, h: &ResultHistory) -> Result<()> {
    let upload = h.source.upload.as_ref().context("frozen upload missing")?;
    let manifest = h
        .source
        .transfer
        .as_ref()
        .context("frozen transfer missing")?;
    // Complete transfers can finalize from the server's staged bytes.
    if upload.is_complete(manifest) {
        return Ok(());
    }
    inspect_frozen_upload(client, h).await?;
    let history = h.clone();
    tokio::task::spawn_blocking(move || {
        let export = history
            .source
            .export
            .as_ref()
            .context("frozen output export missing")?;
        let saved = history
            .source
            .operations
            .get("export")
            .and_then(|op| op.result.as_ref())
            .context("frozen export operation result missing")?;
        let actual = verify_export(&history.scope.managed_root, saved, &history)?;
        ensure!(
            actual.manifest_digest == export.manifest_digest
                && actual.manifest_bytes == export.manifest_bytes,
            "frozen output export bytes changed; preserve the checkout and contact the AQ owner"
        );
        Ok(())
    })
    .await?
}
pub(super) async fn inspect_frozen_upload(
    client: &TransferClient,
    history: &ResultHistory,
) -> Result<Option<TransferStatus>> {
    let upload = history
        .source
        .upload
        .as_ref()
        .context("original frozen output upload missing")?;
    let manifest = history
        .source
        .transfer
        .as_ref()
        .context("original frozen output transfer missing")?;
    let request = TransferStatusRequest {
        identity: upload.identity.clone(),
        operation_id: Uuid::new_v4(),
        transfer_id: manifest.transfer_id,
    };
    let status = match client.status(&request).await {
        Ok(status) => status,
        Err(error)
            if !upload.begun
                && error
                    .downcast_ref::<TransferHttpError>()
                    .is_some_and(|e| e.status == reqwest::StatusCode::NOT_FOUND) =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(error)
                .context("inspect original stopped output transfer with the AQ server");
        }
    };
    let offsets = (status.manifest_offset, status.bundle_offset);
    let local = (upload.manifest_offset, upload.bundle_offset);
    let pending = upload.pending.as_ref().map(|p| match p.file {
        TransferFile::Manifest => (local.0 + u64::from(p.length), local.1),
        TransferFile::Bundle => (local.0, local.1 + u64::from(p.length)),
    });
    ensure!(
        offsets == local || Some(offsets) == pending,
        "AQ server upload offsets conflict with the original stopped upload; reconcile the transfer with the AQ owner"
    );
    let Some(receipt) = &status.receipt else {
        return Ok(None);
    };
    ensure!(
        upload.is_complete(manifest),
        "AQ server receipt conflicts with local upload progress; reconcile the transfer with the AQ owner"
    );
    let export = history
        .source
        .export
        .as_ref()
        .context("original frozen output export missing")?;
    steps::validate_retention_claim(
        receipt,
        manifest,
        &export.manifest,
        (&history.scope.source, &export.manifest.source),
    )?;
    Ok(Some(status))
}
/// Finite transfer bound: every manifest and bundle chunk, plus begin and finalize.
fn transfer_bound(h: &ResultHistory) -> Result<u64> {
    let export = h
        .source
        .export
        .as_ref()
        .context("actual result export absent")?;
    let chunk = aq_worker_protocol::MAX_CHUNK_BYTES as u64;
    export
        .manifest_bytes
        .div_ceil(chunk)
        .checked_add(export.manifest.bundle_size.div_ceil(chunk))
        .and_then(|n| n.checked_add(2))
        .context("result transfer finite bound overflow")
}
async fn git_effect<O: StoppedOwner>(o: &O, key: &'static str) -> Result<()> {
    o.verify()?;
    let expected = snapshot(o).await?;
    if expected
        .source
        .operations
        .get(key)
        .is_some_and(|op| op.result.is_some())
    {
        return Ok(());
    }
    let git = o.git();
    let prepared = prepare_git_intent(o, key, &git, expected).await?;
    let operation = prepared.source.operations[key].clone();
    let expected_digest = prepared.digest()?;
    let roots = o.roots();
    let (value, export) = tokio::task::spawn_blocking(move || -> Result<_> {
        roots.verify()?;
        let value = git.exchange(&operation.request)?;
        ensure!(
            serde_json::to_vec(&value)?.len() <= MAX_GIT_REPLY_BYTES,
            "oversized result source reply; original operation retained"
        );
        let export = if key == "export" {
            Some(verify_export(git.root(), &value, &prepared)?)
        } else {
            None
        };
        roots.verify()?;
        Ok((value, export))
    })
    .await??;
    update(o, expected_digest, move |h| {
        let op = h
            .source
            .operations
            .get_mut(key)
            .context("result source intent absent")?;
        ensure!(op.result.is_none(), "result source effect raced");
        op.result = Some(value.clone());
        if key == "checkpoint" {
            h.source.checkpoint = Some(serde_json::from_value(value)?)
        } else {
            h.source.export = export
        }
        Ok(())
    })
    .await
    .map(drop)
}
async fn prepare_git_intent<O: StoppedOwner>(
    o: &O,
    key: &'static str,
    git: &GitClient,
    expected: ResultHistory,
) -> Result<ResultHistory> {
    if expected.source.operations.contains_key(key) {
        return Ok(expected);
    }
    // Query/census before freezing ONLY the first checkpoint intent.
    // A retry always uses the original expected head/generation/UUID.
    let (head, size) = if key == "checkpoint" {
        let (head, bytes) = checkpoint_observation(o, git.clone(), expected.scope.clone()).await?;
        (Some(head), Some(bytes))
    } else {
        (None, None)
    };
    ensure!(
        key != "checkpoint"
            || expected.scope.git_author.is_none()
            || git.supports_checkpoint_author(),
        "local aq-git no longer supports the reserved checkpoint author"
    );
    update(o, expected.digest()?, move |h| {
        freeze_operation(h, key, head, size)
    })
    .await
}

async fn checkpoint_observation<O: StoppedOwner>(
    o: &O,
    git: GitClient,
    scope: ScopeRecord,
) -> Result<(aq_worker_protocol::ObjectId, u64)> {
    let id = o.attempt_id();
    let binding = scope.source.clone();
    let workspace = scope.workspace.clone();
    let roots = o.roots();
    // The original complete allocation receipt is retained by this
    // same journal owner. It is a comparison pin, not current proof.
    let original = o
        .journal(move |journal| {
            journal.state().attempts[&id]
                .source
                .as_ref()
                .and_then(|s| s.operations.get("create"))
                .and_then(|o| o.result.clone())
                .context("result original workspace allocation absent")
        })
        .await?;
    tokio::task::spawn_blocking(move || -> Result<_> {
        roots.verify()?;
        let bytes = crate::source::workspace_bytes(&workspace.path)?;
        ensure!(
            bytes <= scope.workspace_limit_bytes,
            "stopped workspace exceeds original reservation"
        );
        let head = git.stopped_checkpoint_head(&binding, &workspace, &original)?;
        roots.verify()?;
        Ok((head, bytes))
    })
    .await?
}

fn freeze_operation(
    h: &mut ResultHistory,
    key: &str,
    head: Option<aq_worker_protocol::ObjectId>,
    size: Option<u64>,
) -> Result<()> {
    let (operation, action) = match key {
        "checkpoint" => {
            h.source.head = head;
            h.source.workspace_bytes = size;
            ensure!(
                size.is_some_and(|n| n <= h.scope.workspace_limit_bytes),
                "stopped workspace exceeds original reservation"
            );
            (
                h.scope.operations.checkpoint,
                GitAction::Checkpoint {
                    workspace_id: h.scope.workspace.workspace_id,
                    generation: h.scope.workspace.generation,
                    head: h.source.head.clone().unwrap(),
                },
            )
        }
        "export" => {
            let checkpoint = h
                .source
                .checkpoint
                .as_ref()
                .context("result checkpoint absent")?;
            (
                h.scope.operations.export,
                GitAction::Export {
                    source: checkpoint.source.clone(),
                    retention_handle: checkpoint.retention_handle,
                },
            )
        }
        _ => anyhow::bail!("unsupported result source action"),
    };
    h.source.operations.insert(
        key.into(),
        PendingGitOperation {
            operation_id: operation,
            request: action.request_as(&h.scope.source, operation, h.scope.git_author.as_ref()),
            result: None,
        },
    );
    Ok(())
}
pub(super) async fn transfer_step<O: StoppedOwner>(o: &O, client: &TransferClient) -> Result<bool> {
    let mut history = prepare_upload(o).await?;
    if history.source.receipt.is_some() {
        return Ok(true);
    }
    let manifest = history.source.transfer.as_ref().unwrap().clone();
    let upload = history.source.upload.as_ref().unwrap();
    let node = upload.identity.node_id;
    let plan = steps::propose_upload(upload, &manifest, Some(&history.scope.managed_root), node)?;
    // Persist even the original pending request before any network exchange.
    let observed = history.digest()?;
    let state = plan.state;
    let action = plan.action;
    history = update(o, observed, move |h| {
        h.source.upload = Some(state);
        Ok(())
    })
    .await?;
    o.verify()?;
    let status = action.execute(client).await?;
    o.verify()?;
    let next = steps::acknowledge_upload(
        history.source.upload.as_ref().unwrap(),
        &manifest,
        (&action, status),
        node,
    )?;
    let digest = history.digest()?;
    let updated = update(o, digest, move |h| {
        match next {
            UploadAcknowledgment::Progress(state) => h.source.upload = Some(state),
            UploadAcknowledgment::RetentionClaim(receipt) => h.source.receipt = Some(receipt),
        }
        // Journal persistence validates the exact export against any new receipt.
        Ok(())
    })
    .await?;
    Ok(updated.source.receipt.is_some())
}

pub(super) async fn prepare_upload(o: &impl StoppedOwner) -> Result<ResultHistory> {
    let history = snapshot(o).await?;
    if history.source.transfer.is_some() {
        return Ok(history);
    }
    // Commit the transport ID and original attempt binding before the first request.
    update(o, history.digest()?, start_upload).await
}

fn start_upload(h: &mut ResultHistory) -> Result<()> {
    let e = h.source.export.as_ref().context("result export absent")?;
    let b = &h.scope.binding.launch;
    let aq_session_protocol::SessionIdentity::Remote {
        node_id,
        boot_id,
        session_id,
        ..
    } = b.session
    else {
        anyhow::bail!("result remote session absent")
    };
    let manifest = TransferManifest {
        transfer_id: h.scope.operations.transfer,
        role: SourceRole::Checkpoint,
        checkpoint: e.manifest.source.clone(),
        attempt: AttemptRef {
            attempt_id: b.attempt_id,
            session_id,
            generation: b.assignment_generation,
        },
        resolved_spec_digest: b.execution_spec_digest.as_str().into(),
        source: h.scope.source.clone(),
        artifact_id: e.artifact,
        manifest_digest: e.manifest_digest.clone(),
        bundle_digest: e.manifest.bundle_sha256.clone(),
        manifest_bytes: e.manifest_bytes,
        bundle_bytes: e.manifest.bundle_size,
    };
    manifest.validate()?;
    h.source.transfer = Some(manifest);
    h.source.upload = Some(UploadState {
        identity: NodeIdentity { node_id, boot_id },
        begin_operation: h.scope.operations.upload_begin,
        finalize_operation: h.scope.operations.upload_finalize,
        begun: false,
        manifest_offset: 0,
        bundle_offset: 0,
        pending: None,
    });
    Ok(())
}
#[cfg(test)]
#[path = "../../../tests/source/frozen_output.rs"]
mod tests;
