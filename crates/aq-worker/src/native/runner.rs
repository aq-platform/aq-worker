//! Readiness precedes admission; retained journal/resources survive every exit.
mod admission;
#[cfg(test)]
pub(crate) use admission::test_dispatch as test_admission_dispatch;
mod claude_docker;
mod codex;
mod config;
pub mod sandbox;
#[cfg(feature = "project_environments")]
pub use claude_docker::offered_pins;
pub use claude_docker::{
    ClaudeDockerExecutor, ClaudeDockerSettings, CodexDockerSettings, InstalledExecutor,
    OpenCodeDockerSettings, destroy_claimed_sandboxes, launch_pins, release_claimed_sandboxes,
    release_preserved_sandbox, write_back_login,
};
pub use codex::{CodexExecutor, CodexSettings, Detached, ExecutorConfig};
#[cfg(all(test, feature = "test-support"))]
pub(crate) use codex::{DriveOptions, PreStop, RunningHost};
pub(in crate::native) mod final_message;
mod heartbeat;
mod parking;
<<<<<<< HEAD
pub use parking::{ParkingHeld, recover_parking};
=======
pub use parking::resume_owner_wait;
>>>>>>> refs/remotes/central/main
mod prepare;
mod upload_recovery;
#[cfg(test)]
pub(crate) use prepare::Preparation as TestPreparation;
mod profile;
mod readoption;
pub use readoption::{Readopted, forget_agent_channel, readopt_running};
mod recovery;
#[cfg(test)]
pub(crate) use recovery::StoppedArchive as TestStoppedArchive;
pub use recovery::{
    LostWork, OwedSource, ReconcileDisposition, SalvageDisposition, claimed_attempts,
    claimed_worktree_needs_retention, lock_recovery_scope, needs_pushed_retention_or_report,
    owed_source_candidates, push_lost_work, reclamation_receipts, reclamation_receipts_at,
    reconcile_native, retained_attempts, salvage_interrupted, settled_claimed_attempts,
    source_retention_unknown, unclaimed_source_unretained, unconfirmed_retention_attempt,
    unconfirmed_worktree_claim,
};
pub(super) mod publish_output;
use super::{
    http::NativeClient,
    journal::{Journal, Limits, RuntimeIdentity},
    materials::MaterialStore,
    preparation::{DurablePhaseExecution, InputPipeline, QualifiedPresenceProfile},
};
use crate::{config::WorkerConfig, source::GitClient};
use anyhow::{Context, Result, ensure};
use aq_admission::{
    Resources,
    transport::{Poll, Register},
};
pub use config::{ConfiguredPreparation, NativeConfig};
use std::{
    future::Future,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    pin::Pin,
    sync::Arc,
};
use tokio::sync::watch;
use uuid::Uuid;

pub type ExecutionFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
/// Trusted installed implementation. This seam is not an inbound protocol or
/// executable selector. A peer used in tests never makes a CLI runtime eligible.
pub trait NativeExecutor: Send {
    /// Verify actual installed runtime/qualification support before registration,
    /// journal publication or offer polling. Private pins alone are insufficient.
    fn preflight(&mut self, config: &NativeConfig) -> Result<()>;
    /// Consume the real durable execution owner. Implementations own their host
    /// stop/cleanup and exact lifecycle/output reporting, including on errors.
    /// A shutdown signal must request cleanup, not drop the running host future.
    fn execute<'a>(
        &'a mut self,
        pipeline: Arc<InputPipeline>,
        grant: DurablePhaseExecution,
        shutdown: watch::Receiver<bool>,
    ) -> ExecutionFuture<'a>;
}
/// Until the concrete production host adapter qualifies, ordinary CLI admission
/// refuses here before any journal, registration, inventory or poll mutation.
pub struct UnavailableExecutor;
impl NativeExecutor for UnavailableExecutor {
    fn preflight(&mut self, _: &NativeConfig) -> Result<()> {
        anyhow::bail!("no qualified native executor installed; no admission attempted")
    }
    fn execute<'a>(
        &'a mut self,
        _: Arc<InputPipeline>,
        _: DurablePhaseExecution,
        _: watch::Receiver<bool>,
    ) -> ExecutionFuture<'a> {
        Box::pin(async { anyhow::bail!("native executor unavailable") })
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum RunDisposition {
    ShutdownBeforeAdmission,
    NoOffer,
    AttemptStopped,
    AttemptParked,
    PollingPaused,
}
pub use aq_node_service::polling::{IDLE_POLL_INTERVAL, PollLoop, poll_until_offer};

pub async fn run_once<E: NativeExecutor>(
    worker: &WorkerConfig,
    config: NativeConfig,
    executor: &mut E,
    shutdown: watch::Receiver<bool>,
) -> Result<RunDisposition> {
    let polling = admission::Polling::new(shutdown, None, None);
    admission::run(worker, config, executor, polling).await
}
/// Poll until offer/pause/shutdown, renewing inventory near expiry; for `hold` it only reports.
pub async fn run_until_attempt<E: NativeExecutor>(
    worker: &WorkerConfig,
    config: NativeConfig,
    executor: &mut E,
    shutdown: watch::Receiver<bool>,
    pause: watch::Receiver<bool>,
    hold: std::time::Duration,
) -> Result<RunDisposition> {
    let polling = admission::Polling::new(shutdown, Some((pause, hold)), None);
    admission::run(worker, config, executor, polling).await
}
/// A slot in a node boot already registered by the service, independently of recovery.
pub async fn run_node_slot<E: NativeExecutor>(
    worker: &WorkerConfig,
    config: NativeConfig,
    executor: &mut E,
    shutdown: watch::Receiver<bool>,
    // The pause signal and, as in `run_until_attempt`, the hold during which it only reports.
    pause: (watch::Receiver<bool>, std::time::Duration),
    node: Arc<aq_node_service::session::NodeSession>,
    slot: u32,
) -> Result<RunDisposition> {
    let polling = admission::Polling::new(shutdown, Some(pause), Some((node, slot)));
    admission::run(worker, config, executor, polling).await
}
/// The node's one inventory stream (its gate held): every slot uses the sequence the node last
/// had acknowledged, and a new report is sent only when that one has `need_ns` or less left.
async fn node_inventory(
    pipeline: &InputPipeline,
    producer: &super::preparation::ScopedPresenceProducer,
    ttl_ms: u64,
    need_ns: u64,
) -> Result<u64> {
    if let Some(sequence) = pipeline.inventory.current(super::http::boot_ns()?, need_ns) {
        return Ok(sequence);
    }
    let models = aq_node_service::ollama_inventory::Inventory::discover(producer.ollama).await;
    let inventory = producer.begin_with_models(ttl_ms, models)?;
    // A 503 (`overloaded`) is resent with the same operation first (`scoped_inventory`); what
    // still fails names the report, so the slot's error says which request the server refused.
    let deadline = (producer.publish_inventory(&inventory).await)
        .context("node inventory report not acknowledged")?
        .deadline_ns();
    ensure!(
        super::http::boot_ns()? < deadline,
        "native inventory expired before poll"
    );
    let sequence = inventory.request().sequence;
    pipeline.inventory.record(sequence, deadline);
    Ok(sequence)
}
/// Keeps node-level inventory and `docker_local_bind_paths` freshness alive while all slots
/// are busy (blocked in `await_capacity`) or paused on recovery holds. No-op when idle
/// slots are already polling within the refresh window.
pub async fn keep_node_presence(
    worker: &WorkerConfig,
    config: &NativeConfig,
    node: &aq_node_service::session::NodeSession,
) -> Result<()> {
    if !node.registered() {
        return Ok(());
    }
    let ttl_ms = config.inventory_ttl_ms;
    let need_ns = ttl_ms.saturating_mul(333_333);
    let now = super::http::boot_ns()?;
    let inventory_due = node.inventory.current(now, need_ns).is_none();
    let poll_due = node.full() && node.inventory.poll_stale(now, need_ns);
    if !inventory_due
        && !poll_due
        && !node
            .inventory
            .poll_stale(now, ttl_ms.saturating_mul(666_666))
    {
        return Ok(());
    }
    let _guard = node.inventory.gate.lock().await;
    let now = super::http::boot_ns()?;
    let inventory_due = node.inventory.current(now, need_ns).is_none();
    let poll_due = (node.full() && node.inventory.poll_stale(now, need_ns))
        || node
            .inventory
            .poll_stale(now, ttl_ms.saturating_mul(666_666));
    if !inventory_due && !poll_due {
        return Ok(());
    }
    let template = config.resolved_launch_template().await;
    let workspace_expansion = config.node_git.is_some()
        && matches!(
            config.executor.as_ref(),
            Some(codex::ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. })
                if settings.host.docker_local.project_bind_paths().is_some_and(|paths| {
                    paths.on_daemon(&config.git_root).is_ok()
                        || paths.on_daemon(&config.state_dir).is_ok()
                })
        );
    let client = NativeClient::from_config(worker)?
        .with_git_author_support(config.node_git.is_some())
        .with_workspace_expansion(workspace_expansion)
        .with_sandbox_template(template.as_ref())
        // As every slot's inventory does (`Admission`): without these the node-level report
        // would drop its copy bound and task PostgreSQL while all slots are busy.
        .with_sandbox_capacity(&config.sandbox_capacity().await)
        .for_node_slot(1, node.registered_slots().max(1));
    let identity = aq_admission::transport::WorkerIdentity {
        node_id: worker.node_id,
        boot_id: node.boot_id,
    };
    if inventory_due {
        let profile = config.presence_profile()?;
        let (harnesses, ollama) = config.inventory_profile(template.as_ref());
        let discovered = aq_node_service::ollama_inventory::Inventory::discover(ollama).await;
        let sequence = node.inventory.next(0)?;
        let request = super::preparation::build_inventory_v2(
            identity.clone(),
            &profile,
            &harnesses,
            discovered,
            sequence,
            ttl_ms,
        )?;
        let deadline = client.post_node_inventory(&request).await?;
        ensure!(
            super::http::boot_ns()? < deadline,
            "native inventory expired on node refresh"
        );
        node.inventory.record(sequence, deadline);
    }
    let sequence = node
        .inventory
        .acknowledged
        .load(std::sync::atomic::Ordering::SeqCst);
    if sequence > 0 && poll_due {
        let _ = client
            .poll(&Poll {
                schema_version: 1,
                operation_id: Uuid::new_v4(),
                identity,
                inventory_sequence: sequence,
                available: Resources {
                    slots: 0,
                    memory_bytes: 0,
                    cpu_millis: 0,
                    disk_bytes: 0,
                },
                limit: 1,
                after_offer: None,
            })
            .await?;
        node.inventory.record_poll(super::http::boot_ns()?);
    }
    Ok(())
}
fn check_root(config: &NativeConfig, held: &std::fs::File) -> Result<()> {
    aq_node_service::session::check_state_root(&config.state_dir, held)
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
#[path = "runner/config_tests.rs"]
mod config_tests;
#[cfg(test)]
#[path = "runner/profile_tests.rs"]
mod profile_tests;

fn open_journal(config: &NativeConfig, node: Uuid) -> Result<Journal> {
    let root = config.state_dir.join("journal");
    match std::fs::symlink_metadata(&root) {
        Ok(_) => return Journal::open(&root, node, config.capacity.clone()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    ensure!(
        std::fs::symlink_metadata(config.state_dir.join("materials"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "orphan native materials require reconciliation"
    );
    Journal::create(&root, node, config.capacity.clone())
}
