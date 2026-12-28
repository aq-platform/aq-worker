//! Blocking compatibility adapter for the journaled hibernation state machines.
use crate::artifact_client::{ArtifactClient, ArtifactRoutes, BeginArtifact, CommitArtifact};
use anyhow::{Context, Result, ensure};
use aq_lifecycle_protocol::{ArtifactRef, ArtifactRole, RetentionReceipt};
use aq_lifecycle_protocol::{Binding, Message, Packet, Receipt};
pub use aq_node_service::lifecycle::{
    CONTINUATION_ACKNOWLEDGMENT_PATH, DIRECTIVES_PATH, Directives, LifecycleClient,
    LifecycleStatus, LifecycleUnconfirmed, PACKETS_PATH,
};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

use super::LifecycleApi;

/// Owns a current-thread runtime. Use from a plain thread or `spawn_blocking`.
pub struct HttpLifecycleApi {
    client: LifecycleClient,
    runtime: Arc<tokio::runtime::Runtime>,
}
impl HttpLifecycleApi {
    pub fn new(base: &str, credential: &str) -> Result<Self> {
        let client = LifecycleClient::new(base, credential, None)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self::with_runtime(client, Arc::new(runtime)))
    }

    pub(crate) fn with_runtime(
        client: LifecycleClient,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Self {
        Self { client, runtime }
    }

    pub fn directives(&self, attempt_id: Uuid) -> Result<Directives> {
        self.runtime.block_on(self.client.directives(attempt_id))
    }
}
impl LifecycleApi for HttpLifecycleApi {
    fn send(&mut self, packet: &Packet) -> Result<Receipt> {
        self.runtime.block_on(self.client.send(packet))
    }
}

/// Poll the authenticated directive route every five seconds until AQ sends a
/// suspension directive for exactly `binding` that differs from `last`.
pub(crate) async fn observe_suspension(
    client: &LifecycleClient,
    binding: &Binding,
    last: Option<&Packet>,
) -> Packet {
    observe_suspension_every(client, binding, last, Duration::from_secs(5)).await
}

/// [`observe_suspension`] with an explicit poll period. A missing directive, a
/// failed poll, a directive bound to another attempt and a repeat of `last` all
/// keep polling; the running attempt is never touched until a match arrives.
pub async fn observe_suspension_every(
    client: &LifecycleClient,
    binding: &Binding,
    last: Option<&Packet>,
    period: Duration,
) -> Packet {
    let attempt_id = binding.attempt_id;
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let directive = match client.directives(attempt_id).await {
            Ok(directives) => directives.suspend,
            Err(error) => {
                tracing::debug!(%attempt_id, "suspension directive poll: {error:#}");
                continue;
            }
        };
        let Some(packet) = directive else { continue };
        if last == Some(&packet) {
            continue;
        }
        if let Message::Suspend(intent) = &packet.body.message {
            if &intent.binding == binding {
                return packet;
            }
            tracing::debug!(%attempt_id, "stale suspension directive has a different binding");
        }
    }
}

/// Production transfer port. The suspension journal owns the offset and
/// begin operation; every data/commit operation is derived from that identity.
pub struct HttpRetention {
    api: HttpLifecycleApi,
    routes: ArtifactClient,
    reader: Binding,
    upload: Option<(Uuid, Uuid, u64)>,
    upload_deadline: Option<tokio::time::Instant>,
}

impl HttpRetention {
    pub fn new(api: HttpLifecycleApi, routes: ArtifactClient, reader: Binding) -> Self {
        Self {
            api,
            routes,
            reader,
            upload: None,
            upload_deadline: None,
        }
    }

    fn transfer(&self, operation: Uuid) -> Result<(Uuid, u64)> {
        let (original, transfer, bytes) = self.upload.context("artifact upload not opened")?;
        ensure!(operation == original, "artifact upload operation changed");
        Ok((transfer, bytes))
    }

    fn call<T>(&self, call: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        let deadline = self
            .upload_deadline
            .context("artifact upload deadline absent")?;
        self.api.runtime.block_on(async {
            tokio::time::timeout_at(deadline, call)
                .await
                .context("artifact retention deadline elapsed; retry the journaled upload")?
        })
    }
}

fn upload_step(operation: Uuid, step: &str) -> Uuid {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("aq-suspension/{operation}/{step}"));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::from_bytes(bytes)
}

impl super::CentralRetention for HttpRetention {
    fn begin_upload(
        &mut self,
        operation: Uuid,
        artifact: &ArtifactRef,
        role: &ArtifactRole,
        binding: &Binding,
        bytes: u64,
    ) -> Result<()> {
        self.upload_deadline
            .get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_secs(90));
        let status = self.call(self.routes.begin(&BeginArtifact {
            operation_id: operation,
            attempt_id: binding.attempt_id,
            artifact: artifact.clone(),
            role: role.clone(),
            bytes,
        }))?;
        ensure!(
            !status.transfer_id.is_nil() && status.bytes == bytes && status.offset <= bytes,
            "retention begin response differs from the planned artifact"
        );
        self.upload = Some((operation, status.transfer_id, bytes));
        Ok(())
    }

    fn upload_chunk(&mut self, operation: Uuid, offset: u64, chunk: &[u8]) -> Result<u64> {
        let (transfer, bytes) = self.transfer(operation)?;
        let step = upload_step(operation, &format!("data/{offset}"));
        let status = self.call(self.routes.chunk(transfer, step, offset, chunk))?;
        ensure!(
            status.transfer_id == transfer && status.bytes == bytes,
            "retention chunk response changed transfer"
        );
        Ok(status.offset)
    }

    fn commit(
        &mut self,
        operation: Uuid,
        _artifact: &ArtifactRef,
        _role: ArtifactRole,
        _binding: &Binding,
    ) -> Result<RetentionReceipt> {
        let (transfer, bytes) = self.transfer(operation)?;
        let status = self.call(self.routes.commit(
            transfer,
            &CommitArtifact {
                operation_id: upload_step(operation, "commit"),
            },
        ))?;
        ensure!(
            status.transfer_id == transfer
                && status.bytes == bytes
                && status.offset == bytes
                && status.state == "retained",
            "retention commit response differs from the planned transfer"
        );
        status
            .receipt
            .context("artifact commit omitted the retention receipt")
    }

    /// A continuation reads the retained source archive (bounded like its
    /// capture) and the small checkpoint documents.
    fn fetch(&self, receipt: &RetentionReceipt) -> Result<Vec<u8>> {
        let bound = match receipt.role {
            ArtifactRole::Source => super::archive::MAX_SOURCE_BYTES,
            _ => super::suspend::AGENT_CHECKPOINT_MAX_BYTES,
        };
        self.api
            .runtime
            .block_on(self.api.client.fetch_retained(&self.reader, receipt, bound))
    }
}
