//! Blocking compatibility adapter for the journaled hibernation state machines.
<<<<<<< HEAD
use anyhow::{Context, Result, ensure};
use aq_lifecycle_protocol::{Binding, Message, Packet, Receipt, Validate};
pub use aq_node_service::lifecycle::{
    DIRECTIVES_PATH, Directives, LifecycleClient, LifecycleStatus, PACKETS_PATH,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
=======
use crate::artifact_client::{ArtifactClient, ArtifactRoutes, BeginArtifact, CommitArtifact};
use anyhow::{Context, Result, ensure};
use aq_lifecycle_protocol::{ArtifactRef, ArtifactRole, RetentionReceipt};
use aq_lifecycle_protocol::{Binding, Message, Packet, Receipt};
pub use aq_node_service::lifecycle::{
    DIRECTIVES_PATH, Directives, LifecycleClient, LifecycleStatus, PACKETS_PATH,
};
use std::time::Duration;
>>>>>>> refs/remotes/central/main
use uuid::Uuid;

use super::{
    CredentialLayout, LifecycleApi, Suspended, Suspender, SuspensionPorts, journal::Journal,
};
use crate::artifact_client::{ArtifactClient, CHUNK_BYTES, HttpRetention};

/// Owns a current-thread runtime. Use from a plain thread or `spawn_blocking`.
pub struct HttpLifecycleApi {
    client: LifecycleClient,
<<<<<<< HEAD
    runtime: Arc<tokio::runtime::Runtime>,
}
impl HttpLifecycleApi {
    pub fn new(base: &str, credential: &str) -> Result<Self> {
        Ok(Self {
            client: LifecycleClient::new(base, credential, None)?,
            runtime: suspension_runtime()?,
=======
    runtime: tokio::runtime::Runtime,
}
impl HttpLifecycleApi {
    pub fn new(base: &str, credential: &str) -> Result<Self> {
        Self::from_client(LifecycleClient::new(base, credential, None)?)
    }

    pub(crate) fn from_client(client: LifecycleClient) -> Result<Self> {
        Ok(Self {
            client,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
>>>>>>> refs/remotes/central/main
        })
    }

    pub fn directives(&self, attempt_id: Uuid) -> Result<Directives> {
        self.runtime.block_on(self.client.directives(attempt_id))
    }
}
impl LifecycleApi for HttpLifecycleApi {
    fn send(&mut self, packet: &Packet) -> Result<Receipt> {
        self.runtime.block_on(self.client.send(packet))
<<<<<<< HEAD
=======
    }
}

pub(crate) async fn observe_suspension(
    client: &LifecycleClient,
    binding: &Binding,
    last: Option<&Packet>,
) -> Packet {
    let attempt_id = binding.attempt_id;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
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

    fn fetch(&self, receipt: &RetentionReceipt) -> Result<Vec<u8>> {
        self.api.runtime.block_on(self.api.client.fetch_retained(
            &self.reader,
            receipt,
            super::suspend::AGENT_CHECKPOINT_MAX_BYTES,
        ))
>>>>>>> refs/remotes/central/main
    }
}

/// The directive outbox lives beside the input fence and suspender journal.
pub struct SuspensionDispatch {
    directory: PathBuf,
    binding: Binding,
    client: LifecycleClient,
}

impl SuspensionDispatch {
    pub fn new(directory: PathBuf, binding: Binding, client: LifecycleClient) -> Self {
        Self {
            directory,
            binding,
            client,
        }
    }

    pub(crate) fn read(directory: &Path) -> Result<Option<Packet>> {
        if !directory.try_exists()? {
            return Ok(None);
        }
        Journal::new(directory, "directive")?.load()
    }

    pub fn recorded(&self) -> Result<Option<Packet>> {
        let packet = Self::read(&self.directory)?;
        if let Some(packet) = &packet {
            packet.validate()?;
            ensure!(
                self.matches(packet),
                "journaled suspension directive binding mismatch"
            );
        }
        Ok(packet)
    }

    fn matches(&self, packet: &Packet) -> bool {
        matches!(&packet.body.message, Message::Suspend(intent) if intent.binding == self.binding)
    }

    /// Poll the same authenticated route for both installed providers. Once a
    /// directive is admitted, recovery can replay it even after AQ clears it.
    pub async fn observe(&self) -> Result<Packet> {
        if let Some(packet) = self.recorded()? {
            return Ok(packet);
        }
        let attempt_id = self.binding.attempt_id;
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_stale = None;
        loop {
            tick.tick().await;
            let directive = match self.client.directives(attempt_id).await {
                Ok(directives) => directives.suspend,
                Err(error) => {
                    tracing::debug!(%attempt_id, "suspension directive poll: {error:#}");
                    continue;
                }
            };
            let Some(packet) = directive else { continue };
            if !self.matches(&packet) {
                if last_stale != Some(packet.body.message_id) {
                    tracing::warn!(%attempt_id, "suspension held: stale directive binding");
                    last_stale = Some(packet.body.message_id);
                }
                continue;
            }
            let journal = Journal::new(&self.directory, "directive")?;
            let _guard = journal.lock()?;
            if let Some(original) = self.recorded()? {
                return Ok(original);
            }
            journal
                .store(&packet)
                .context("journal suspension directive")?;
            // The worker can recover the directory entry as well as its file.
            for parent in self.directory.ancestors().skip(1).take(2) {
                std::fs::File::open(parent)?.sync_all()?;
            }
            return Ok(packet);
        }
    }

    /// Run an admitted predecessor with its real receipt and artifact routes.
    /// The caller owns the blocking lane and the attempt's exclusive slot lock.
    pub fn suspend(
        &self,
        packet: &Packet,
        layout: CredentialLayout,
        artifacts: ArtifactClient,
        ports: &mut impl SuspensionPorts,
    ) -> Result<Suspended> {
        self.suspend_on(packet, layout, artifacts, ports, suspension_runtime()?)
    }

    pub(crate) fn suspend_on(
        &self,
        packet: &Packet,
        layout: CredentialLayout,
        artifacts: ArtifactClient,
        ports: &mut impl SuspensionPorts,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Result<Suspended> {
        ensure!(
            self.recorded()?.as_ref() == Some(packet),
            "suspension directive not journaled"
        );
        let mut aq = HttpLifecycleApi {
            client: self.client.clone(),
            runtime: runtime.clone(),
        };
        let mut retention = HttpRetention::new(
            artifacts,
            self.client.clone(),
            self.binding.clone(),
            runtime,
        );
        Suspender::new(&self.directory, self.binding.clone(), layout)
            .with_chunk_bytes(CHUNK_BYTES)
            .suspend(packet, ports, &mut aq, &mut retention)
    }
}

pub(crate) fn suspension_runtime() -> Result<Arc<tokio::runtime::Runtime>> {
    Ok(Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?,
    ))
}
