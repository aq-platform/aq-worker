//! Operation IDs bind each artifact mutation to an attempt, role and artifact.
use anyhow::{Result, ensure};
use aq_lifecycle_protocol::{
    ArtifactRef, ArtifactRole, Binding, Digest, RetentionReceipt, Text, Validate,
    validate_retention,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::future::Future;
use uuid::Uuid;

/// Server-side maximum `PUT .../data` body.
pub const CHUNK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginArtifact {
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub artifact: ArtifactRef,
    pub role: ArtifactRole,
    pub bytes: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactTransferStatus {
    pub transfer_id: Uuid,
    pub offset: u64,
    pub bytes: u64,
    pub state: String,
    pub receipt: Option<RetentionReceipt>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitArtifact {
    pub operation_id: Uuid,
}

/// The three mutating artifact routes.
pub trait ArtifactRoutes {
    fn begin(
        &self,
        request: &BeginArtifact,
    ) -> impl Future<Output = Result<ArtifactTransferStatus>> + Send;
    fn chunk(
        &self,
        transfer: Uuid,
        operation_id: Uuid,
        offset: u64,
        bytes: &[u8],
    ) -> impl Future<Output = Result<ArtifactTransferStatus>> + Send;
    fn commit(
        &self,
        transfer: Uuid,
        request: &CommitArtifact,
    ) -> impl Future<Output = Result<ArtifactTransferStatus>> + Send;
}

fn operation_id(
    binding: &Binding,
    artifact: &ArtifactRef,
    role: &ArtifactRole,
    step: &str,
) -> Uuid {
    let role = serde_json::to_string(role).unwrap_or_default();
    let hash = Sha256::digest(format!(
        "aq-worker/artifact/v1/{}/{}/{}/{}/{role}/{step}",
        binding.attempt_id,
        binding.attempt_generation,
        artifact.id.as_str(),
        artifact.digest.as_str(),
    ));
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// Upload `bytes` as one artifact for `binding`'s attempt and return the
/// central receipt only after it names exactly this artifact and passes
/// [`validate_retention`] against `binding`.
pub async fn retain_artifact<R: ArtifactRoutes>(
    routes: &R,
    binding: &Binding,
    role: ArtifactRole,
    id: &str,
    bytes: &[u8],
) -> Result<RetentionReceipt> {
    binding.validate()?;
    ensure!(!bytes.is_empty(), "empty artifact cannot be retained");
    let total = bytes.len() as u64;
    let artifact = ArtifactRef {
        id: Text::new(id)?,
        version: Text::new("1")?,
        digest: Digest::of(bytes),
    };
    let op = |step: &str| operation_id(binding, &artifact, &role, step);
    let begin = BeginArtifact {
        operation_id: op("begin"),
        attempt_id: binding.attempt_id,
        artifact: artifact.clone(),
        role: role.clone(),
        bytes: total,
    };
    let mut status = routes.begin(&begin).await?;
    let transfer = status.transfer_id;
    ensure!(
        status.bytes == total && status.offset <= total,
        "artifact begin association mismatch"
    );
    while status.receipt.is_none() && status.offset < total {
        let start = status.offset as usize;
        let end = (start + CHUNK_BYTES).min(bytes.len());
        status = routes
            .chunk(
                transfer,
                op(&format!("data/{start}")),
                status.offset,
                &bytes[start..end],
            )
            .await?;
        ensure!(
            status.transfer_id == transfer && status.offset == end as u64,
            "artifact chunk progress mismatch"
        );
    }
    if status.receipt.is_none() {
        let commit = CommitArtifact {
            operation_id: op("commit"),
        };
        status = routes.commit(transfer, &commit).await?;
    }
    retained_receipt(status, transfer, &begin, binding)
}

fn retained_receipt(
    status: ArtifactTransferStatus,
    transfer: Uuid,
    begun: &BeginArtifact,
    binding: &Binding,
) -> Result<RetentionReceipt> {
    ensure!(
        status.transfer_id == transfer && status.state == "retained",
        "artifact not retained"
    );
    let receipt = status
        .receipt
        .ok_or_else(|| anyhow::anyhow!("retained artifact without receipt"))?;
    ensure!(
        receipt.artifact == begun.artifact
            && receipt.role == begun.role
            && receipt.bytes == begun.bytes,
        "retention receipt does not name the uploaded artifact"
    );
    validate_retention(std::slice::from_ref(&receipt), binding)?;
    Ok(receipt)
}
