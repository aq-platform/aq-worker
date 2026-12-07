use super::*;
use crate::hibernation::{CentralRetention, http::LifecycleClient};
use anyhow::Context;
use aq_lifecycle_protocol::{ArtifactRef, ArtifactRole, Binding, RetentionReceipt};
use sha2::{Digest as _, Sha256};
use std::sync::Arc;

/// Blocking adapter for the suspension journal's sequential artifact uploads.
pub(crate) struct HttpRetention {
    runtime: Arc<tokio::runtime::Runtime>,
    routes: ArtifactClient,
    lifecycle: LifecycleClient,
    binding: Binding,
    upload: Option<(Uuid, ArtifactTransferStatus)>,
}

impl HttpRetention {
    pub(crate) fn new(
        routes: ArtifactClient,
        lifecycle: LifecycleClient,
        binding: Binding,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Self {
        Self {
            runtime,
            routes,
            lifecycle,
            binding,
            upload: None,
        }
    }

    fn upload(&mut self, id: Uuid) -> Result<&mut ArtifactTransferStatus> {
        self.upload
            .as_mut()
            .filter(|(active, _)| *active == id)
            .map(|(_, status)| status)
            .context("artifact upload not begun")
    }
}

fn operation(id: Uuid, step: &str) -> Uuid {
    let bytes = Sha256::digest(format!("aq-worker/parking/{id}/{step}"));
    let mut uuid = [0; 16];
    uuid.copy_from_slice(&bytes[..16]);
    uuid::Builder::from_custom_bytes(uuid).into_uuid()
}

impl CentralRetention for HttpRetention {
    fn begin_upload(
        &mut self,
        id: Uuid,
        artifact: &ArtifactRef,
        role: &ArtifactRole,
        binding: &Binding,
        total: u64,
    ) -> Result<()> {
        ensure!(&self.binding == binding, "artifact upload binding changed");
        let status = self.runtime.block_on(self.routes.begin(&BeginArtifact {
            operation_id: id,
            attempt_id: binding.attempt_id,
            artifact: artifact.clone(),
            role: role.clone(),
            bytes: total,
        }))?;
        ensure!(
            !status.transfer_id.is_nil() && status.bytes == total && status.offset <= total,
            "artifact upload begin association mismatch"
        );
        self.upload = Some((id, status));
        Ok(())
    }

    fn upload_chunk(&mut self, id: Uuid, offset: u64, chunk: &[u8]) -> Result<u64> {
        let status = self.upload(id)?;
        let end = offset + chunk.len() as u64;
        ensure!(
            offset <= status.offset && end <= status.bytes,
            "artifact upload offset mismatch"
        );
        if end <= status.offset {
            // The previous process may have died after central acknowledged the chunk.
            return Ok(end);
        }
        ensure!(
            offset == status.offset,
            "artifact upload has a partial chunk"
        );
        let (transfer, bytes) = (status.transfer_id, status.bytes);
        let next = self.runtime.block_on(self.routes.chunk(
            transfer,
            operation(id, &offset.to_string()),
            offset,
            chunk,
        ))?;
        ensure!(
            next.transfer_id == transfer && next.bytes == bytes && next.offset == end,
            "artifact upload chunk association mismatch"
        );
        *self.upload(id)? = next;
        Ok(end)
    }

    fn commit(
        &mut self,
        id: Uuid,
        _artifact: &ArtifactRef,
        _role: ArtifactRole,
        _binding: &Binding,
    ) -> Result<RetentionReceipt> {
        let status = self.upload(id)?;
        let (transfer, bytes) = (status.transfer_id, status.bytes);
        let status = if status.receipt.is_some() {
            status.clone()
        } else {
            self.runtime.block_on(self.routes.commit(
                transfer,
                &CommitArtifact {
                    operation_id: operation(id, "commit"),
                },
            ))?
        };
        ensure!(
            status.transfer_id == transfer
                && status.bytes == bytes
                && status.offset == bytes
                && status.state == "retained",
            "retained artifact association mismatch"
        );
        status.receipt.context("retained artifact receipt absent")
    }

    fn fetch(&self, receipt: &RetentionReceipt) -> Result<Vec<u8>> {
        self.runtime.block_on(self.lifecycle.fetch_retained(
            &self.binding,
            receipt,
            crate::hibernation::suspend::AGENT_CHECKPOINT_MAX_BYTES,
        ))
    }
}
