//! Node-credentialed CON-03 artifact routes.
use crate::{config::WorkerConfig, transfer_client::TransferClient};
use anyhow::{Result, ensure};
use aq_lifecycle_protocol::{Digest, MAX_EVENT_BYTES};
use aq_node_service::agent_checkpoint::{CheckpointRoutes, EffectsRequest, EffectsResponse};
pub use aq_node_service::artifacts::*;
use reqwest::Method;
use serde::Serialize;
use uuid::Uuid;

const PREFIX: &str = "v1/execution/artifacts";
const JSON_LIMIT: usize = 64 * 1024;

/// Node-credentialed HTTP client sharing the source transport's connection
/// policy (timeouts, no redirects, status-only errors).
#[derive(Clone)]
pub struct ArtifactClient {
    transport: TransferClient,
}
impl ArtifactClient {
    pub fn from_config(config: &WorkerConfig) -> Result<Self> {
        Ok(Self {
            transport: TransferClient::from_config(config, 1)?,
        })
    }
    async fn post(&self, path: &str, body: &impl Serialize) -> Result<ArtifactTransferStatus> {
        self.status(
            self.transport
                .at(Method::POST, path)
                .header("x-aq-request", "1")
                .json(body),
        )
        .await
    }
    async fn status(&self, request: reqwest::RequestBuilder) -> Result<ArtifactTransferStatus> {
        let bytes = TransferClient::bytes(request, JSON_LIMIT).await?;
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid artifact response"))
    }
}
impl ArtifactRoutes for ArtifactClient {
    async fn begin(&self, request: &BeginArtifact) -> Result<ArtifactTransferStatus> {
        self.post(&format!("{PREFIX}/begin"), request).await
    }
    async fn chunk(
        &self,
        transfer: Uuid,
        operation_id: Uuid,
        offset: u64,
        bytes: &[u8],
    ) -> Result<ArtifactTransferStatus> {
        ensure!(bytes.len() <= CHUNK_BYTES, "artifact chunk exceeds bound");
        let digest = Digest::of(bytes);
        self.status(
            self.transport
                .at(Method::PUT, &format!("{PREFIX}/{transfer}/data"))
                .header("x-aq-request", "1")
                .query(&[
                    ("operation_id", operation_id.to_string()),
                    ("offset", offset.to_string()),
                    ("digest", digest.as_str().to_owned()),
                ])
                .body(bytes.to_vec()),
        )
        .await
    }
    async fn commit(
        &self,
        transfer: Uuid,
        request: &CommitArtifact,
    ) -> Result<ArtifactTransferStatus> {
        self.post(&format!("{PREFIX}/{transfer}/commit"), request)
            .await
    }
}

impl CheckpointRoutes for ArtifactClient {
    async fn effects(&self, request: &EffectsRequest) -> Result<EffectsResponse> {
        let call = self
            .transport
            .at(Method::POST, "v1/worker/lifecycle/effects")
            .header("x-aq-request", "1")
            .json(request);
        let bytes = TransferClient::bytes(call, MAX_EVENT_BYTES).await?;
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid effects response"))
    }
}
<<<<<<< HEAD

mod retention;
pub(crate) use retention::HttpRetention;
=======
>>>>>>> refs/remotes/central/main
