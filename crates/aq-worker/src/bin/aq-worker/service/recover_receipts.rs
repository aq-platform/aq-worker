//! Bounded recovery of acknowledged terminal outboxes. Never grants execution or settlement.
mod client;
mod history;
#[cfg(test)]
mod tests;

use super::*;
use aq_session_protocol::Digest;
use client::{ReceiptClient, ServerReceipts};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
        let (machine, config) = loaded(&self.profile)?;
        ensure!(
            config.machine_key == binding.machine_key,
            "machine_identity_conflict"
        );
        ensure!(
            machine.enrolled_nodes().contains(&self.node),
            "node_not_enrolled"
        );
        ensure!(
            (1..=aq_protocol::MAX_NODE_SLOTS).contains(&binding.slot)
                && binding.generation > 0
                && !binding.attempt_id.is_nil()
                && !binding.node_id.is_nil()
                && !binding.boot_id.is_nil(),
            "invalid_recovery_binding"
        );
        let layout = machine.for_node(self.node);
        let worker = WorkerConfig::load(&layout.slot_enrollment(binding.slot))?;
        ensure!(worker.node_id == binding.node_id, "node_identity_conflict");
        let mut limits = NativeConfig::load(&config.native_template)?.capacity;
        limits.slots = 1;
        let client =
            client::EnrolledClient(aq_worker::native::http::NativeClient::from_config(&worker)?);
        let outcome = async {
            let retained = history::locate(&layout, &binding, limits)?;
            let plan = history::plan(&retained.state, binding.clone())?;
            recover(&client, &plan, || retained.check()).await
        }
        .await;
        // The audit is separate from sealed history and from the slot's current hold.
        // It carries only binding, fixed reason codes and verified facts, never outbox data.
        let report = match &outcome {
            Ok(report) => report.clone(),
            Err(e) if e.is::<RecoveryFailure>() => {
                e.downcast_ref::<RecoveryFailure>().unwrap().0.clone()
            }
            Err(e) => Report {
                binding,
                reason: reason(e),
                replayed: vec![],
                journal_digest: None,
                receipts_verified: false,
                compute_released: false,
                delivery_handoff: false,
            },
        };
        let path = layout
            .slot_state(self.slot)
            .join(format!("receipt-recovery-{}.json", self.attempt_id));
        write_private(&path, &serde_json::to_vec(&report)?)?;
        std::fs::File::open(layout.slot_state(self.slot))?.sync_all()?;
        println!("{}", serde_json::to_string(&report)?);
        outcome.map(|_| ())
    }
}

#[derive(Clone, Debug, Serialize)]
struct Report {
    binding: Binding,
    reason: &'static str,
    replayed: Vec<Kind>,
    journal_digest: Option<Digest>,
    receipts_verified: bool,
    compute_released: bool,
    delivery_handoff: bool,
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
    e.downcast_ref::<Refusal>().map_or_else(
        || {
            e.downcast_ref::<client::ServerRefusal>()
                .map_or("recovery_transport_unknown", |e| e.reason())
        },
        |e| e.0,
    )
}

fn compare(plan: &Plan, inventory: &ServerReceipts) -> Result<Vec<Kind>> {
    if inventory.binding != plan.binding {
        return Err(refuse("central_identity_conflict"));
    }
    // Exact Started bytes include operation, full launch binding, grant, guardian,
    // reservation and phase lineage. A matching attempt ID alone is insufficient.
    if inventory.started_sequence != plan.started_sequence
        || inventory.started_request != plan.started_request
        || inventory.started_receipt != plan.started_receipt
    {
        return Err(refuse("central_started_lineage_conflict"));
    }
    if inventory
        .receipts
        .keys()
        .any(|kind| !plan.outboxes.iter().any(|o| &o.kind == kind))
    {
        return Err(refuse("central_unexpected_receipt"));
    }
    let mut missing = vec![];
    for outbox in &plan.outboxes {
        match inventory.receipts.get(&outbox.kind) {
            Some(receipt)
                if receipt.receipt != outbox.receipt
                    || receipt.sequence != outbox.sequence
                    || receipt.digest != outbox.digest =>
            {
                return Err(refuse("central_receipt_conflict"));
            }
            None => missing.push(outbox.kind),
            _ => {}
        }
    }
    // A retained result with a missing predecessor contradicts terminal lineage.
    if missing.contains(&Kind::Stopped) && inventory.receipts.contains_key(&Kind::Result) {
        return Err(refuse("central_terminal_lineage_conflict"));
    }
    Ok(missing)
}

async fn recover(
    client: &impl ReceiptClient,
    plan: &Plan,
    check: impl Fn() -> Result<()>,
) -> Result<Report> {
    let mut report = Report {
        binding: plan.binding.clone(),
        reason: "verified",
        replayed: vec![],
        journal_digest: Some(plan.journal_digest.clone()),
        receipts_verified: false,
        compute_released: false,
        delivery_handoff: false,
    };
    let outcome: Result<()> = async {
        check()?;
        let inventory = client.inventory(plan).await?;
        let missing = compare(plan, &inventory)?;
        for kind in missing {
            check()?;
            let current = client.inventory(plan).await?;
            let current_missing = compare(plan, &current)?;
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
            let receipt = client.replay(plan, outbox).await?;
            if receipt != outbox.receipt {
                return Err(refuse("replayed_receipt_conflict"));
            }
            // Re-read central inventory after every effect, including partially recovered retries.
            let observed = client.inventory(plan).await?;
            let remaining = compare(plan, &observed)?;
            if remaining.contains(&kind) {
                return Err(refuse("central_receipt_missing_after_replay"));
            }
            report.replayed.push(kind);
        }
        check()?;
        let final_state = client.inventory(plan).await?;
        if !compare(plan, &final_state)?.is_empty() {
            return Err(refuse("central_receipt_missing_after_replay"));
        }
        check()?;
        report.receipts_verified = true;
        report.compute_released = final_state.compute_released;
        report.delivery_handoff = final_state.delivery_handoff;
        if !report.compute_released {
            return Err(refuse("compute_release_unverified"));
        }
        if !report.delivery_handoff {
            return Err(refuse("delivery_handoff_unverified"));
        }
        Ok(())
    }
    .await;
    match outcome {
        Ok(()) => Ok(report),
        Err(e) => {
            report.reason = reason(&e);
            Err(RecoveryFailure(report).into())
        }
    }
}
