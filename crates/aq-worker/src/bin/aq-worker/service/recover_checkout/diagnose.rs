//! Read only the current slot's bounded hold marker and sealed native journal.
mod available;

use super::*;
use aq_admission::Digest;
use aq_machine_load::{now_ms, slot_availability::public_code};
use aq_node_service::session::{check_state_root, lock_state_root};
use aq_worker::native::journal::Limits;
use serde::Serialize;

#[derive(Args)]
pub struct DiagnoseHold {
    #[arg(long)]
    profile: String,
    #[arg(long)]
    node: u32,
    #[arg(long)]
    node_id: Uuid,
    #[arg(long)]
    slot: u32,
    /// Attempt from the server's historical receipt, used only for comparison.
    #[arg(long)]
    expected_attempt_id: Uuid,
    #[arg(long)]
    expected_generation: Option<u64>,
    /// Historical worker boot; required for available-slot stop evidence.
    #[arg(long)]
    expected_boot_id: Option<Uuid>,
}

impl DiagnoseHold {
    pub(in crate::service) fn run(&self) -> Result<()> {
        ensure!(
            (1..=aq_protocol::MAX_NODE_SLOTS).contains(&self.slot)
                && !self.node_id.is_nil()
                && !self.expected_attempt_id.is_nil()
                && self.expected_generation != Some(0)
                && !self.expected_boot_id.is_some_and(|id| id.is_nil()),
            "invalid diagnostic scope"
        );
        let defaults = Layout::for_profile(&self.profile)
            .map_err(|_| anyhow::anyhow!("enrolled service profile unavailable"))?;
        let service = ServiceConfig::inspect(&defaults.service_toml())
            .map_err(|_| anyhow::anyhow!("enrolled service configuration unavailable"))?;
        let machine = Layout::for_service(&defaults.config_dir, &service);
        let layout = self.enrolled_layout(&machine)?;
        let limits = NativeConfig::load(&service.native_template)
            .map_err(|_| anyhow::anyhow!("enrolled native template unavailable"))?
            .capacity;
        let diagnosis = self.inspect(&layout, limits);
        println!("{}", serde_json::to_string(&diagnosis)?);
        Ok(())
    }

    fn enrolled_layout(&self, machine: &Layout) -> Result<Layout> {
        ensure!(
            machine.enrolled_nodes().contains(&self.node),
            "diagnostic node is not enrolled"
        );
        let layout = machine.for_node(self.node);
        let enrolled = EnrollmentFile::load(&layout.slot_enrollment(self.slot))
            .map_err(|_| anyhow::anyhow!("node enrollment unavailable"))?;
        ensure!(
            enrolled.node_id == self.node_id,
            "diagnostic node identity mismatch"
        );
        Ok(layout)
    }

    fn inspect(&self, layout: &Layout, mut limits: Limits) -> Diagnosis {
        limits.slots = 1;
        let mut diagnosis = Diagnosis {
            schema_version: 1,
            node_id: self.node_id,
            slot: self.slot,
            expected_attempt_id: self.expected_attempt_id,
            expected_generation: self.expected_generation,
            hold_code: None,
            hold_attempt_id: None,
            journal_attempt: None,
            available_slot: None,
            missing_evidence: None,
            recovery_owner: "aq_owner",
            observed_at_ms: 0,
        };
        diagnosis.missing_evidence = self.observe(layout, limits.clone(), &mut diagnosis).err();
        if diagnosis.missing_evidence == Some("hold_absent") {
            let evidence = available::observe(self, layout, limits);
            diagnosis.missing_evidence = evidence.reason;
            diagnosis.available_slot = Some(evidence);
        }
        diagnosis.observed_at_ms = now_ms();
        if diagnosis.missing_evidence.is_none() {
            diagnosis.recovery_owner = "enrolled_worker_owner";
        }
        diagnosis
    }

    fn observe(
        &self,
        layout: &Layout,
        limits: Limits,
        diagnosis: &mut Diagnosis,
    ) -> std::result::Result<(), &'static str> {
        let slot_root = layout.slot_state(self.slot);
        match slot_root.canonicalize() {
            Ok(path) if path == slot_root => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("hold_absent"),
            _ => return Err("slot_state_unavailable"),
        }
        let marker = layout.slot_held(self.slot);
        let bytes = terminal_retention::read(&marker)
            .map_err(|_| "hold_unreadable")?
            .ok_or("hold_absent")?;
        let reason = std::str::from_utf8(&bytes).map_err(|_| "hold_unreadable")?;
        let code = diagnostic_code(reason);
        diagnosis.hold_code = Some(code);
        // Only the writer's immediate, delimited attempt field is evidence. Free-form
        // causes can themselves mention an attempt and cannot bind this marker.
        let named = reason
            .split_once(':')
            .and_then(|(_, rest)| rest.trim_start().strip_prefix("attempt "))
            .map(|field| {
                field
                    .split(':')
                    .next()
                    .and_then(|id| Uuid::parse_str(id.trim()).ok().filter(|id| !id.is_nil()))
            });
        diagnosis.hold_attempt_id = named.flatten().filter(|_| code != "local_recovery");

        let current = layout.current(self.slot);
        let held = lock_state_root(&current).map_err(|e| {
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
            {
                "current_state_missing"
            } else {
                "current_state_unavailable"
            }
        })?;
        let root = current.join("journal");
        let journal = Journal::inspect(&root, self.node_id, limits);
        let unchanged = check_state_root(&current, &held).is_ok()
            && matches!(terminal_retention::read(&marker), Ok(Some(after)) if after == bytes);
        // A concurrent fork can retain this file description after the inspection returns.
        fs2::FileExt::unlock(&held).map_err(|_| "current_state_unavailable")?;
        if !unchanged {
            return Err("slot_state_changed");
        }
        let journal = journal.map_err(|e| journal_gap(&root, &e))?;
        // The validated one-slot journal has at most one attempt. Report it for
        // comparison even when the hold does not name that attempt.
        let found = journal
            .attempts
            .values()
            .next()
            .ok_or("journal_attempt_missing")?;
        let offered = &found.reservation.offer.offered.offer;
        let host = found.native_host.as_ref();
        let stop = host.and_then(terminal_retention::stopped_receipt);
        let evidence = AttemptEvidence {
            boot_id: journal.identity.boot_id,
            journal_revision: journal.revision,
            attempt_id: offered.binding.attempt_id,
            generation: offered.binding.assignment_generation,
            task_id: offered.manifest.bindings.task_id,
            physical_stop_recorded: host.is_some_and(|h| h.stopped.is_some()),
            stopped_receipt_digest: stop
                .map(|r| r.artifact().map(|artifact| artifact.digest))
                .transpose()
                .map_err(|_| "stopped_receipt_invalid")?,
            result_scope_recorded: found.result.is_some(),
            result_receipt_recorded: found.result.as_ref().is_some_and(|h| h.receipt.is_some()),
            output_transfer: found.result.as_ref().and_then(|h| {
                let export = h.source.export.as_ref()?;
                let upload = h.source.upload.as_ref();
                Some(OutputEvidence {
                    transfer_id: h.scope.operations.transfer,
                    checkpoint: export.manifest.source.hex.clone(),
                    repository_id: h.scope.source.repository_id,
                    binding_generation: h.scope.source.binding_generation,
                    manifest_offset: upload.map_or(0, |u| u.manifest_offset),
                    bundle_offset: upload.map_or(0, |u| u.bundle_offset),
                    receipt_id: h.source.receipt.as_ref().map(|r| r.receipt_id),
                })
            }),
        };
        let gap = if code == "local_recovery" {
            Err("allowlisted_hold_code_missing")
        } else if named == Some(None) {
            Err("hold_attempt_invalid")
        } else if diagnosis.hold_attempt_id.is_none() {
            Err("hold_attempt_missing")
        } else if diagnosis.hold_attempt_id != Some(evidence.attempt_id) {
            Err("hold_journal_attempt_mismatch")
        } else if self.expected_attempt_id != evidence.attempt_id {
            Err("expected_attempt_mismatch")
        } else if self
            .expected_generation
            .is_some_and(|g| g != evidence.generation)
        {
            Err("expected_generation_mismatch")
        } else if !evidence.physical_stop_recorded {
            Err("physical_stop_missing")
        } else if evidence.stopped_receipt_digest.is_none() {
            Err("stopped_receipt_missing")
        } else if !evidence.result_scope_recorded {
            Err("result_scope_missing")
        } else if evidence
            .output_transfer
            .as_ref()
            .is_some_and(|t| t.receipt_id.is_none())
        {
            Err("exact_output_retention_receipt_missing")
        } else {
            match code {
                "journal_inconsistent" => Err("consistent_recovery_history_missing"),
                "no_sandbox_executor" => Err("sandbox_executor_missing"),
                "sandbox_ambiguous" => Err("unique_sandbox_identity_missing"),
                "sandbox_staging_unproven" => Err("sandbox_staging_proof_missing"),
                _ => Ok(()),
            }
        };
        diagnosis.journal_attempt = Some(evidence);
        gap
    }
}

fn diagnostic_code(reason: &str) -> &'static str {
    match hold_code(reason) {
        "launch_closure_pending" => "launch_closure_pending",
        "no_sandbox_executor" => "no_sandbox_executor",
        "prepare_history_conflict" => "prepare_history_conflict",
        "prepare_reconciliation_scope_refused" => "prepare_reconciliation_scope_refused",
        "recovery_exhausted" => "recovery_exhausted",
        "result_scope_absent" => "result_scope_absent",
        "sandbox_ambiguous" => "sandbox_ambiguous",
        "sandbox_staging_unproven" => "sandbox_staging_unproven",
        "terminal_detach_failed" => "terminal_detach_failed",
        "terminal_retention_journaled" => "terminal_retention_journaled",
        "terminal_retention_pending" => "terminal_retention_pending",
        code => public_code(code),
    }
}

fn journal_gap(root: &Path, error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<RecoveryHold>().map(|hold| hold.0) {
        Some("journal_unreadable: format") => "journal_format",
        Some("journal_unreadable: checksum") => "journal_checksum",
        Some("journal_unreadable: node") => "journal_node_mismatch",
        Some("journal_inconsistent") => "journal_inconsistent",
        _ if root
            .join("journal.json")
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            "journal_missing"
        }
        _ => "journal_unreadable",
    }
}

#[derive(Serialize)]
struct Diagnosis {
    schema_version: u32,
    node_id: Uuid,
    slot: u32,
    observed_at_ms: u64,
    expected_attempt_id: Uuid,
    expected_generation: Option<u64>,
    hold_code: Option<&'static str>,
    hold_attempt_id: Option<Uuid>,
    journal_attempt: Option<AttemptEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_slot: Option<available::Evidence>,
    missing_evidence: Option<&'static str>,
    recovery_owner: &'static str,
}

#[derive(Serialize)]
struct AttemptEvidence {
    boot_id: Uuid,
    journal_revision: u64,
    attempt_id: Uuid,
    generation: u64,
    task_id: Uuid,
    physical_stop_recorded: bool,
    stopped_receipt_digest: Option<Digest>,
    result_scope_recorded: bool,
    result_receipt_recorded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_transfer: Option<OutputEvidence>,
}

#[derive(Serialize)]
struct OutputEvidence {
    transfer_id: Uuid,
    checkpoint: String,
    repository_id: Uuid,
    binding_generation: u64,
    manifest_offset: u64,
    bundle_offset: u64,
    receipt_id: Option<Uuid>,
}

#[cfg(test)]
mod tests;
