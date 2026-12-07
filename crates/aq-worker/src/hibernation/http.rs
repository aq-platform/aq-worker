//! Blocking compatibility adapter for the journaled hibernation state machines.
use anyhow::{Context, Result, ensure};
use aq_lifecycle_protocol::{Binding, Message, Packet, Receipt, Validate};
pub use aq_node_service::lifecycle::{
    DIRECTIVES_PATH, Directives, LifecycleClient, LifecycleStatus, PACKETS_PATH,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

use super::{
    CredentialLayout, LifecycleApi, Suspended, Suspender, SuspensionPorts, journal::Journal,
};
use crate::artifact_client::{ArtifactClient, CHUNK_BYTES, HttpRetention};

/// Owns a current-thread runtime. Use from a plain thread or `spawn_blocking`.
pub struct HttpLifecycleApi {
    client: LifecycleClient,
    runtime: Arc<tokio::runtime::Runtime>,
}
impl HttpLifecycleApi {
    pub fn new(base: &str, credential: &str) -> Result<Self> {
        Ok(Self {
            client: LifecycleClient::new(base, credential, None)?,
            runtime: suspension_runtime()?,
        })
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
