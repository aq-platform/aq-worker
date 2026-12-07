//! Blocking compatibility adapter for the journaled hibernation state machines.
use anyhow::Result;
use aq_lifecycle_protocol::{Binding, Message, Packet, Receipt};
pub use aq_node_service::lifecycle::{
    DIRECTIVES_PATH, Directives, LifecycleClient, LifecycleStatus, PACKETS_PATH,
};
use uuid::Uuid;

use super::LifecycleApi;

/// Owns a current-thread runtime. Use from a plain thread or `spawn_blocking`.
pub struct HttpLifecycleApi {
    client: LifecycleClient,
    runtime: tokio::runtime::Runtime,
}
impl HttpLifecycleApi {
    pub fn new(base: &str, credential: &str) -> Result<Self> {
        Ok(Self {
            client: LifecycleClient::new(base, credential, None)?,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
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

pub(crate) async fn observe_suspension(
    lifecycle: Option<(LifecycleClient, Binding)>,
) -> std::convert::Infallible {
    let Some((client, binding)) = lifecycle else {
        return std::future::pending().await;
    };
    let attempt_id = binding.attempt_id;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_directive = None;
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
        if last_directive.as_ref() == Some(&packet) {
            continue;
        }
        if let Message::Suspend(intent) = &packet.body.message {
            if intent.binding == binding {
                let wait_id = intent.continuation.wait.wait_id;
                tracing::warn!(%attempt_id, %wait_id,
                    "suspension held: the installed harness has no mediated checkpoint and closed input fence");
            } else {
                tracing::warn!(%attempt_id, "stale suspension directive has a different binding");
            }
        }
        last_directive = Some(packet);
    }
}
