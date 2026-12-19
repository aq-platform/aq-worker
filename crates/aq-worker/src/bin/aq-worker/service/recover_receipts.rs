//! Bounded recovery of acknowledged terminal outboxes. Never grants execution or settlement.
mod client;
mod history;
mod restored;
#[cfg(test)]
mod tests;

use super::*;
use aq_session_protocol::Digest;
pub(super) use client::CONTRACT as INVENTORY_CONTRACT;
use client::{Handoff, HandoffState, ReceiptClient, Release, ReleaseState, WireRefusal};
use restored::VerifiedStop;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    machine_key: String,
    node_id: Uuid,
    boot_id: Uuid,
    slot: u32,
    generation: u64,
    attempt_id: Uuid,
}

#[derive(Args)]
pub struct RecoverReceipts {
    #[arg(long)]
    profile: String,
    #[arg(long)]
    node: u32,
    #[arg(long)]
    machine_key: String,
    #[arg(long)]
    node_id: Uuid,
    /// Original worker boot, not the current service boot.
    #[arg(long)]
    boot_id: Uuid,
    #[arg(long)]
    slot: u32,
    #[arg(long)]
    generation: u64,
    #[arg(long)]
    attempt_id: Uuid,
}

fn load_slot_limits(path: &Path) -> Result<aq_worker::native::journal::Limits> {
    let bytes = aq_handoff_note::read_private(path, 65536)?;
    let native: NativeConfig = serde_json::from_slice(&bytes)?;
    let mut limits = native.capacity;
    limits.slots = 1;
    ensure!(
        limits.memory_bytes > 0 && limits.cpu_millis > 0 && limits.disk_bytes > 0,
        "invalid native capacity"
    );
    Ok(limits)
}

impl RecoverReceipts {
    pub(super) async fn run(&self) -> Result<()> {
        let binding = Binding {
            machine_key: self.machine_key.clone(),
            node_id: self.node_id,
            boot_id: self.boot_id,
            slot: self.slot,
            generation: self.generation,
            attempt_id: self.attempt_id,
        };
        let defaults =
            Layout::for_profile(&self.profile).map_err(|_| refuse("profile_unavailable"))?;
        let config = ServiceConfig::inspect(&defaults.service_toml())
            .map_err(|_| refuse("service_configuration_unavailable"))?;
        let machine = Layout::for_service(&defaults.config_dir, &config);
        if config.machine_key != binding.machine_key {
            return Err(refuse("machine_identity_conflict"));
        }
        if !machine.enrolled_nodes().contains(&self.node) {
            return Err(refuse("node_not_enrolled"));
        }
        if !aq_protocol::valid_machine_key(&binding.machine_key)
            || !(1..=aq_protocol::MAX_NODE_SLOTS).contains(&binding.slot)
            || binding.generation == 0
            || binding.attempt_id.is_nil()
            || binding.node_id.is_nil()
            || binding.boot_id.is_nil()
        {
            return Err(refuse("invalid_recovery_binding"));
        }
        let layout = machine.for_node(self.node);
        let mut skipped_archives = vec![];
        let outcome = async {
            let worker = WorkerConfig::load(&layout.slot_enrollment(binding.slot))
                .map_err(|_| refuse("node_enrollment_unavailable"))?;
            if worker.node_id != binding.node_id {
                return Err(refuse("node_identity_conflict"));
            }
            let limits = load_slot_limits(&config.native_template)
                .map_err(|_| refuse("native_template_unavailable"))?;
            let client = client::EnrolledClient::new(&worker)
                .map_err(|_| refuse("receipt_inventory_transport"))?;
            let retained = history::locate(&layout, &binding, limits, &mut skipped_archives)?;
            let plan = history::plan_for_slot(&layout, &retained, binding.clone())?;
            recover(&client, &plan, || retained.check()).await
        }
        .await;
        // The audit is separate from sealed history and from the slot's current hold.
        // It carries binding, skipped paths, fixed reason codes and verified facts, never outbox data.
        let mut report = match &outcome {
            Ok(report) => report.clone(),
            Err(e) if e.is::<RecoveryFailure>() => {
                e.downcast_ref::<RecoveryFailure>().unwrap().0.clone()
            }
            Err(e) => Report {
                binding,
                skipped_archives: vec![],
                reason: reason(e),
                refusal: e.downcast_ref::<WireRefusal>().copied(),
                replayed: vec![],
                journal_digest: None,
                receipts_verified: false,
                compute_released: false,
                delivery_handoff: false,
                release: None,
                handoff: None,
            },
        };
        report.skipped_archives = skipped_archives;
        let slot_state = layout.slot_state(self.slot);
        if report.journal_digest.is_some() || slot_state.is_dir() {
            let path = slot_state.join(format!("receipt-recovery-{}.json", self.attempt_id));
            write_private(&path, &serde_json::to_vec(&report)?)?;
            std::fs::File::open(&slot_state)?.sync_all()?;
        }
        println!("{}", serde_json::to_string(&report)?);
        outcome.map(|_| ())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct SkippedArchive {
    path: PathBuf,
    reason: &'static str,
}

#[derive(Clone, Debug, Serialize)]
struct Report {
    binding: Binding,
    skipped_archives: Vec<SkippedArchive>,
    reason: &'static str,
    refusal: Option<WireRefusal>,
    replayed: Vec<Kind>,
    journal_digest: Option<Digest>,
    receipts_verified: bool,
    compute_released: bool,
    delivery_handoff: bool,
    release: Option<Release>,
    handoff: Option<Handoff>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Stopped,
    Result,
}

#[derive(Clone)]
struct Outbox {
    kind: Kind,
    sequence: u64,
    bytes: Vec<u8>,
    digest: Digest,
    receipt: Vec<u8>,
    headers: Vec<(&'static str, String)>,
}
struct Plan {
    binding: Binding,
    journal_digest: Digest,
    started_sequence: u64,
    started_request: Vec<u8>,
    started_receipt: Vec<u8>,
    outboxes: Vec<Outbox>,
}

#[derive(Debug)]
struct Refusal(&'static str);
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Refusal {}
fn refuse(code: &'static str) -> anyhow::Error {
    Refusal(code).into()
}
#[derive(Debug)]
struct RecoveryFailure(Report);
impl std::fmt::Display for RecoveryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.reason)
    }
}
impl std::error::Error for RecoveryFailure {}

fn reason(e: &anyhow::Error) -> &'static str {
    if let Some(failure) = e.downcast_ref::<RecoveryFailure>() {
        return failure.0.reason;
    }
    if let Some(refusal) = e.downcast_ref::<WireRefusal>() {
        return refusal.reason();
    }
    e.downcast_ref::<Refusal>()
        .map_or("recovery_transport_unknown", |e| e.0)
}

async fn recover(
    client: &impl ReceiptClient,
    plan: &Plan,
    check: impl Fn() -> Result<()>,
) -> Result<Report> {
    let mut report = Report {
        binding: plan.binding.clone(),
        skipped_archives: vec![],
        reason: "verified",
        refusal: None,
        replayed: vec![],
        journal_digest: Some(plan.journal_digest.clone()),
        receipts_verified: false,
        compute_released: false,
        delivery_handoff: false,
        release: None,
        handoff: None,
    };
    let outcome: Result<()> = async {
        check()?;
        let inventory = client.inventory(plan).await?;
        let mut stopped = inventory.stopped;
        for kind in inventory.missing {
            check()?;
            let current = client.inventory(plan).await?;
            restored::observe(&mut stopped, current.stopped)?;
            let current_missing = current.missing;
            if !current_missing.contains(&kind) {
                continue;
            }
            if kind == Kind::Result && current_missing.contains(&Kind::Stopped) {
                return Err(refuse("central_stopped_receipt_missing_before_result"));
            }
            check()?;
            let outbox = plan.outboxes.iter().find(|o| o.kind == kind).unwrap();
            if Digest::of(&outbox.bytes) != outbox.digest {
                return Err(refuse("outbox_changed"));
            }
            let receipt = client.replay(plan, outbox, stopped.as_ref()).await?;
            // Re-read central inventory after every effect, including partially recovered retries.
            let observed = client.inventory(plan).await?;
            if observed.missing.contains(&kind) {
                return Err(refuse("central_receipt_missing_after_replay"));
            }
            restored::observe(&mut stopped, observed.stopped)?;
            restored::verify(outbox, &receipt, stopped.as_ref())?;
            report.replayed.push(kind);
        }
        check()?;
        let final_state = client.inventory(plan).await?;
        restored::observe(&mut stopped, final_state.stopped)?;
        if !final_state.missing.is_empty() {
            return Err(refuse("central_receipt_missing_after_replay"));
        }
        check()?;
        report.receipts_verified = true;
        report.release = Some(final_state.release);
        report.handoff = Some(final_state.handoff);
        report.compute_released = final_state.release.state == ReleaseState::Released;
        report.delivery_handoff = final_state.handoff.state == HandoffState::Delivered;
        match final_state.release.state {
            ReleaseState::Held => return Err(refuse("compute_release_held")),
            ReleaseState::None => return Err(refuse("compute_release_unverified")),
            ReleaseState::Released => {}
        }
        match final_state.handoff.state {
            HandoffState::Pending => return Err(refuse("handoff_pending")),
            HandoffState::None => return Err(refuse("delivery_handoff_unverified")),
            HandoffState::Delivered => {}
        }
        Ok(())
    }
    .await;
    match outcome {
        Ok(()) => Ok(report),
        Err(e) => {
            report.reason = reason(&e);
            report.refusal = e.downcast_ref::<WireRefusal>().copied();
            Err(RecoveryFailure(report).into())
        }
    }
}
