//! Read only the current slot's bounded hold marker and sealed native journal.
mod available;
mod identity;
pub(in crate::service) use identity::held_identity;

use super::super::recovery::SourceFailure;
use super::*;
use aq_admission::Digest;
use aq_machine_load::{now_ms, slot_availability::public_code};
use aq_node_service::session::{check_state_root, inspect_state_root};
use aq_worker::native::{
    journal::{Limits, State},
    result::{StoppedWorkspaceEvidence, StoppedWorkspaceState, observe_stopped_workspace},
};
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
        let diagnosis = match self.setup() {
            Ok((layout, limits)) => self.inspect(&layout, limits),
            Err(reason) => self.unavailable(reason),
        };
        println!("{}", serde_json::to_string(&diagnosis)?);
        Ok(())
    }

    fn setup(&self) -> std::result::Result<(Layout, Limits), &'static str> {
        if !(1..=aq_protocol::MAX_NODE_SLOTS).contains(&self.slot)
            || self.node_id.is_nil()
            || self.expected_attempt_id.is_nil()
            || self.expected_generation == Some(0)
            || self.expected_boot_id.is_some_and(|id| id.is_nil())
        {
            return Err("invalid_diagnostic_scope");
        }
        let defaults = Layout::for_profile(&self.profile).map_err(|_| "profile_unavailable")?;
        self.setup_profile(&defaults)
    }

    fn setup_profile(
        &self,
        defaults: &Layout,
    ) -> std::result::Result<(Layout, Limits), &'static str> {
        let service = ServiceConfig::inspect(&defaults.service_toml())
            .map_err(|_| "service_configuration_unavailable")?;
        let machine = Layout::for_service(&defaults.config_dir, &service);
        let layout = self.enrolled_layout(&machine)?;
        let limits = NativeConfig::load(&service.native_template)
            .map_err(|_| "native_template_unavailable")?
            .capacity;
        Ok((layout, limits))
    }

    fn enrolled_layout(&self, machine: &Layout) -> std::result::Result<Layout, &'static str> {
        if !machine.enrolled_nodes().contains(&self.node) {
            return Err("node_not_enrolled");
        }
        let layout = machine.for_node(self.node);
        let enrolled = EnrollmentFile::load(&layout.slot_enrollment(self.slot))
            .map_err(|_| "node_enrollment_unavailable")?;
        if enrolled.node_id != self.node_id {
            return Err("node_identity_mismatch");
        }
        Ok(layout)
    }

    fn unavailable(&self, reason: &'static str) -> Diagnosis {
        Diagnosis {
            schema_version: 1,
            node_id: self.node_id,
            slot: self.slot,
            expected_attempt_id: self.expected_attempt_id,
            expected_generation: self.expected_generation,
            hold_code: None,
            hold_attempt_id: None,
            recovery_failures: None,
            journal_attempt: None,
            completion_waits: Vec::new(),
            available_slot: None,
            source_workspace: None,
            missing_evidence: Some(reason),
            next_action: NextAction::for_gap(reason),
            recovery_owner: "aq_owner",
            observed_at_ms: now_ms(),
        }
    }

    fn inspect(&self, layout: &Layout, mut limits: Limits) -> Diagnosis {
        limits.slots = 1;
        let mut diagnosis = self.unavailable("inspection_incomplete");
        diagnosis.missing_evidence = self.observe(layout, limits.clone(), &mut diagnosis).err();
        if diagnosis.missing_evidence == Some("hold_absent") {
            let evidence =
                available::observe(self, layout, limits, &mut diagnosis.source_workspace);
            diagnosis.missing_evidence = evidence.reason;
            diagnosis.available_slot = Some(evidence);
        }
        diagnosis.observed_at_ms = now_ms();
        diagnosis.next_action = match (diagnosis.missing_evidence, &diagnosis.source_workspace) {
            (None | Some("exact_output_retention_receipt_missing"), Some(evidence)) => {
                match evidence.state {
                    StoppedWorkspaceState::Present => NextAction::PreserveAndRecoverWorkspace,
                    StoppedWorkspaceState::RecordedPathMissing => {
                        NextAction::CheckOtherSourceCustody
                    }
                    StoppedWorkspaceState::Unverified => NextAction::VerifyWorkspaceRoute,
                }
            }
            (Some(reason), _) => NextAction::for_gap(reason),
            (None, None) => NextAction::InspectRetainedHistory,
        };
        if diagnosis.missing_evidence.is_none() {
            diagnosis.recovery_owner = "enrolled_worker_owner";
        }
        diagnosis
    }

    fn observe_workspace(&self, journal: &State) -> Option<StoppedWorkspaceEvidence> {
        if self.expected_boot_id != Some(journal.identity.boot_id) {
            return None;
        }
        let attempt = journal.attempts.get(&self.expected_attempt_id)?;
        let binding = &attempt.reservation.offer.offered.offer.binding;
        if self.expected_generation != Some(binding.assignment_generation) {
            return None;
        }
        observe_stopped_workspace(attempt)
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
        if let Some(attempt) = diagnosis.hold_attempt_id
            && current.symlink_metadata().is_ok_and(|meta| meta.is_dir())
        {
            diagnosis.recovery_failures = recovery_failures(&current, attempt)?;
        }
        let root = current.join("journal");
        let (journal, source_workspace, busy) = match inspect_state_root(&current) {
            Ok(held) => {
                let journal = Journal::inspect(&root, self.node_id, limits);
                let source_workspace = journal
                    .as_ref()
                    .ok()
                    .filter(|_| diagnosis.hold_attempt_id == Some(self.expected_attempt_id))
                    .and_then(|state| self.observe_workspace(state));
                let unchanged = check_state_root(&current, &held).is_ok()
                    && matches!(terminal_retention::read(&marker), Ok(Some(after)) if after == bytes);
                // A concurrent fork can retain this file description after the inspection returns.
                fs2::FileExt::unlock(&held).map_err(|_| "current_state_unavailable")?;
                if !unchanged {
                    return Err("slot_state_changed");
                }
                (
                    journal.map_err(|e| journal_gap(&root, &e))?,
                    source_workspace,
                    false,
                )
            }
            // A recovery pass owns the slot. Answer from its sealed, published binding
            // without waiting: identity and assignment checks, then a typed busy gap.
            // The workspace that pass may be changing is not observed.
            Err(e) if owned(&e) => {
                let journal = match sealed_journal(&current, &marker, &bytes, self.node_id, &limits)
                {
                    Ok(journal) if journal.attempts.is_empty() => {
                        return Err("recovery_in_progress");
                    }
                    Err("journal_missing") => return Err("recovery_in_progress"),
                    other => other?,
                };
                (journal, None, true)
            }
            Err(e) => {
                return Err(
                    match e.downcast_ref::<std::io::Error>().map(std::io::Error::kind) {
                        Some(std::io::ErrorKind::NotFound) => "current_state_missing",
                        _ => "current_state_unavailable",
                    },
                );
            }
        };
        // The sealed journal binds the launch directory even while recovery owns
        // the writer. Read only fixed, bounded completion stage receipts.
        if let Some(found) = journal.attempts.get(&self.expected_attempt_id)
            && self.expected_boot_id == Some(journal.identity.boot_id)
            && self.expected_generation
                == Some(
                    found
                        .reservation
                        .offer
                        .offered
                        .offer
                        .binding
                        .assignment_generation,
                )
            && let Some(host) = &found.native_host
        {
            let directory = aq_worker::native::launch::claude_driver_dir(
                &host.intent.host_root,
                host.intent.launch_id,
            );
            diagnosis.completion_waits = aq_worker::sandbox_driver::completion_evidence(
                &directory,
                self.expected_attempt_id,
            );
        }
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
            report_intent_recorded: found.result.as_ref().is_some_and(|h| h.report.is_some()),
            result_failure: found.result.as_ref().and_then(|h| h.failure.clone()),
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
            .expected_boot_id
            .is_some_and(|id| id != evidence.boot_id)
        {
            Err("expected_boot_mismatch")
        } else if self
            .expected_generation
            .is_some_and(|g| g != evidence.generation)
        {
            Err("expected_generation_mismatch")
        } else if busy {
            Err("recovery_in_progress")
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
        diagnosis.source_workspace = source_workspace;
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
        "result_source_retention_failed" => "result_source_retention_failed",
        "result_source_workspace_missing" => "result_source_workspace_missing",
        "result_source_workspace_changed" => "result_source_workspace_changed",
        "result_scope_absent" => "result_scope_absent",
        "sandbox_ambiguous" => "sandbox_ambiguous",
        "sandbox_staging_unproven" => "sandbox_staging_unproven",
        "terminal_detach_failed" => "terminal_detach_failed",
        "terminal_retention_journaled" => "terminal_retention_journaled",
        "terminal_retention_pending" => "terminal_retention_pending",
        code => public_code(code),
    }
}

/// Whether a read-only inspection found the slot owned, by recovery or an attempt.
fn owned(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .map(std::io::Error::kind)
        == Some(std::io::ErrorKind::WouldBlock)
}

/// The held slot's last published journal, read while a recovery pass owns its state
/// root, without any lock and without waiting for that pass.
///
/// A published snapshot is immutable: the writer only renames a complete, sealed
/// snapshot over it, and an assignment binding (attempt, generation, boot) never changes
/// once reserved. The state root and the hold marker must be unchanged around the read,
/// so the snapshot is the held slot's own, as with the locked inspection.
fn sealed_journal(
    current: &Path,
    marker: &Path,
    hold: &[u8],
    node_id: Uuid,
    limits: &Limits,
) -> std::result::Result<State, &'static str> {
    use std::os::unix::fs::OpenOptionsExt;
    let held = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(current)
        .map_err(|_| "current_state_unavailable")?;
    check_state_root(current, &held).map_err(|_| "current_state_unavailable")?;
    let root = current.join("journal");
    let journal = crate::service::journal_snapshot::published(&root, node_id)
        .and_then(|raw| Journal::inspect_snapshot(&raw, limits))
        .map_err(|e| journal_gap(&root, &e));
    let unchanged = check_state_root(current, &held).is_ok()
        && matches!(terminal_retention::read(marker), Ok(Some(after)) if after == hold);
    if !unchanged {
        return Err("slot_state_changed");
    }
    journal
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
struct RecoveryFailures {
    count: u32,
    last_cause: &'static str,
}

fn recovery_failures(
    current: &Path,
    attempt: Uuid,
) -> std::result::Result<Option<RecoveryFailures>, &'static str> {
    let path = current.join(format!("result-source-{attempt}.failures"));
    let Some(bytes) =
        terminal_retention::read(&path).map_err(|_| "recovery_failures_unreadable")?
    else {
        return Ok(None);
    };
    let saved = std::str::from_utf8(&bytes).map_err(|_| "recovery_failures_invalid")?;
    let (count, cause) = saved.split_once('\n').ok_or("recovery_failures_invalid")?;
    let count = count.parse().map_err(|_| "recovery_failures_invalid")?;
    let (kind, cause) = SourceFailure::saved(cause);
    let cause = cause.strip_prefix("held\n").unwrap_or(cause);
    // The file stores private command diagnostics. Return a bounded cause category,
    // never command text, paths, URLs or credentials from those diagnostics.
    let last_cause = if cause.is_empty() {
        "last_pass_interrupted"
    } else if diagnostic_code(cause) != "local_recovery" {
        diagnostic_code(cause)
    } else {
        match kind {
            SourceFailure::Transient => "source_transport_unconfirmed",
            SourceFailure::Refused => "source_access_refused",
            SourceFailure::Other => "source_recovery_failed",
        }
    };
    Ok(Some(RecoveryFailures { count, last_cause }))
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
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery_failures: Option<RecoveryFailures>,
    journal_attempt: Option<AttemptEvidence>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    completion_waits: Vec<aq_worker::sandbox_driver::CompletionEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_slot: Option<available::Evidence>,
    // The enrolled receiver projects the fixed v1 fields. This observation is
    // local operator evidence until the server has a contract that accepts it.
    #[serde(skip_serializing_if = "Option::is_none")]
    source_workspace: Option<StoppedWorkspaceEvidence>,
    missing_evidence: Option<&'static str>,
    next_action: NextAction,
    recovery_owner: &'static str,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum NextAction {
    CheckAssignment,
    InspectRetainedHistory,
    RetryInspection,
    VerifyWorkerConfiguration,
    PreserveAndRecoverWorkspace,
    CheckOtherSourceCustody,
    VerifyWorkspaceRoute,
}

impl NextAction {
    fn for_gap(reason: &str) -> Self {
        match reason {
            "invalid_diagnostic_scope"
            | "node_identity_mismatch"
            | "expected_attempt_mismatch"
            | "expected_boot_mismatch"
            | "expected_generation_mismatch"
            | "hold_journal_attempt_mismatch" => Self::CheckAssignment,
            "recovery_in_progress" | "slot_state_changed" => Self::RetryInspection,
            "profile_unavailable"
            | "service_configuration_unavailable"
            | "native_template_unavailable"
            | "node_not_enrolled"
            | "node_enrollment_unavailable" => Self::VerifyWorkerConfiguration,
            _ => Self::InspectRetainedHistory,
        }
    }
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
    report_intent_recorded: bool,
    result_failure: Option<aq_agent_result_local::RecoveryCode>,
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
