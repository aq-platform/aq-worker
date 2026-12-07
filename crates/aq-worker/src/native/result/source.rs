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
    /// Only an actual stopped owner can checkpoint/export. Fresh current grant
    /// is intentionally unnecessary for preserving already-produced source.
    pub async fn capture_result_source(&self, stopped: &DurableStoppedResult) -> Result<()> {
        let _lane = self
            .bulk_slots
            .clone()
            .try_acquire_owned()
            .context("native source capture overloaded")?;
        capture(&Live(self, stopped)).await
    }
    /// One bounded authenticated transfer step; intent precedes I/O and the
    /// original pending chunk/finalize is reused after response loss.
    pub async fn transfer_result_source_step(
        &self,
        stopped: &DurableStoppedResult,
        client: &TransferClient,
    ) -> Result<bool> {
        let _lane = self
            .bulk_slots
            .clone()
            .try_acquire_owned()
            .context("native result transfer overloaded")?;
        transfer_step(&Live(self, stopped), client).await
    }
}
impl InputPipeline {
    /// Spec 0016 §5.3: a worktree attempt commits and pushes its task ref
    /// instead of checkpoint, export and upload. False: not a worktree attempt.
    pub async fn push_result_source(&self, stopped: &DurableStoppedResult) -> Result<bool> {
        push(&Live(self, stopped)).await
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
    if h.source.pushed.is_some()
        && let Err(error) = node.end(h.scope.workspace.path).await
    {
        tracing::warn!(attempt_id=%id, %error, "attempt worktree not removed");
    }
}
/// After the stopped-writer proof: commit and push under the grant's lease.
pub(super) async fn push<O: StoppedOwner>(o: &O) -> Result<bool> {
    o.verify()?;
    let id = o.attempt_id();
    let (at, required) = o
        .journal(move |j| {
            let attempt = &j.state().attempts[&id];
            Ok((
                attempt.source.clone(),
                attempt.reservation.workspace_required,
            ))
        })
        .await?;
    let expected = snapshot(o).await?;
    ensure!(
        required == aq_node_git::workspaces::load(&expected.scope.workspace.path)?.has_resources(),
        "workspace_required_mismatch: frozen supplemental result plan absent or changed",
    );
    ensure!(
        !required || o.git().node.is_some(),
        "supplemental result needs node Git"
    );
    if let Some(node) = o.git().node.clone() {
        o.roots().verify()?;
        node.finish_siblings(
            id,
            &expected.scope.workspace.path,
            expected.scope.git_author.clone(),
        )
        .await?;
        o.verify()?;
    }
    let Some(path) = at.and_then(|s| s.worktree) else {
        return Ok(false);
    };
    if expected.source.pushed.is_some() {
        return Ok(true);
    }
    let node = o.git().node.clone().context("node git is not configured")?;
    // A moved task ref is recorded as push_conflict and reported; never forced.
    let (_, pushed) = node
        .finish_as(
            path,
            format!("AQ attempt {id}"),
            expected.scope.git_author.clone(),
        )
        .await?;
    o.verify()?;
    o.journal(move |journal| {
        let digest = expected.digest()?;
        journal.update_result(id, &digest, |h, _| {
            h.source.pushed = Some(pushed);
            Ok(())
        })?;
        Ok(true)
    })
    .await
}
pub(super) async fn snapshot<O: StoppedOwner>(o: &O) -> Result<ResultHistory> {
    o.verify()?;
    let id = o.attempt_id();
    o.journal(move |journal| {
        Ok(journal.state().attempts[&id]
            .result
            .as_ref()
            .context("result history absent")?
            .clone())
    })
    .await
}
pub(super) async fn capture<O: StoppedOwner>(o: &O) -> Result<()> {
    git_effect(o, "checkpoint").await?;
    git_effect(o, "export").await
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
pub(crate) fn transfer_bound(h: &ResultHistory) -> Result<u64> {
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
    let id = o.attempt_id();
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
    o.verify()?;
    o.journal(move |journal| {
        journal.update_result(id, &expected_digest, |h, _| {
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
        })?;
        Ok(())
    })
    .await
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
    let id = o.attempt_id();
    // Query/census before freezing ONLY the first checkpoint intent.
    // A retry always uses the original expected head/generation/UUID.
    let (head, size) = if key == "checkpoint" {
        let (head, bytes) = checkpoint_observation(o, git.clone(), expected.scope.clone()).await?;
        (Some(head), Some(bytes))
    } else {
        (None, None)
    };
    o.verify()?;
    ensure!(
        key != "checkpoint"
            || expected.scope.git_author.is_none()
            || git.supports_checkpoint_author(),
        "local aq-git no longer supports the reserved checkpoint author"
    );
    o.journal(move |journal| {
        let digest = expected.digest()?;
        journal.update_result(id, &digest, |h, _| freeze_operation(h, key, head, size))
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
    let id = o.attempt_id();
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
    history = o
        .journal(move |journal| {
            journal.update_result(id, &observed, |h, _| {
                h.source.upload = Some(state);
                Ok(())
            })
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
    o.journal(move |journal| {
        let updated = journal.update_result(id, &digest, |h, _| {
            match next {
                UploadAcknowledgment::Progress(state) => h.source.upload = Some(state),
                UploadAcknowledgment::RetentionClaim(receipt) => h.source.receipt = Some(receipt),
            }
            // Journal persistence validates the exact export against any new receipt.
            Ok(())
        })?;
        Ok(updated.source.receipt.is_some())
    })
    .await
}

pub(super) async fn prepare_upload(o: &impl StoppedOwner) -> Result<ResultHistory> {
    let history = snapshot(o).await?;
    if history.source.transfer.is_some() {
        return Ok(history);
    }
    let id = o.attempt_id();
    let digest = history.digest()?;
    // Commit the transport ID and original attempt binding before the first request.
    o.journal(move |journal| journal.update_result(id, &digest, |h, _| start_upload(h)))
        .await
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
