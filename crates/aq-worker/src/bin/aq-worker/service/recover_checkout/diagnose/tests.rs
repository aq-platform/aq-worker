use super::*;
use aq_admission::{SessionIdentity, startup::NativeOffer, transport::WorkerIdentity};
use aq_node_service::session::lock_state_root;
use aq_worker::native::{http::test_clock::TestClock, journal::RuntimeIdentity};
use std::{fs, os::unix::fs::DirBuilderExt};

struct Fixture {
    _dir: tempfile::TempDir,
    machine: Layout,
    layout: Layout,
    query: DiagnoseHold,
    offer: NativeOffer,
    identity: WorkerIdentity,
    generation: u64,
    credential: String,
}

fn limits() -> Limits {
    Limits {
        slots: 1,
        memory_bytes: 1 << 40,
        cpu_millis: 100_000,
        disk_bytes: 1 << 40,
    }
}

impl Fixture {
    fn new(slot: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let machine = Layout {
            node: None,
            config_dir: path.join("config"),
            state_root: path.join("state"),
            runtime_root: path.join("run"),
        };
        let fixture: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/aq-admission-0.1.7/artifacts/control.fixture.json"
        )))
        .unwrap();
        let offer: NativeOffer = serde_json::from_value(fixture["native_offer"].clone()).unwrap();
        let binding = &offer.offered.offer.binding;
        let SessionIdentity::Remote {
            node_id, boot_id, ..
        } = binding.session
        else {
            panic!("native offer must be remote")
        };
        let generation = binding.assignment_generation;
        let layout = machine.for_node(1);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(layout.current(slot))
            .unwrap();
        let credential = ["aqn", &Uuid::new_v4().simple().to_string()].join("_");
        EnrollmentFile {
            node_id,
            server_url: "http://127.0.0.1:9".into(),
            credential: credential.clone(),
            cf_client_id: None,
            cf_client_secret: None,
        }
        .save(&layout.slot_enrollment(slot))
        .unwrap();
        Self {
            _dir: dir,
            machine,
            layout,
            query: DiagnoseHold {
                profile: "test".into(),
                node: 1,
                node_id,
                slot,
                expected_attempt_id: binding.attempt_id,
                expected_generation: Some(generation),
                expected_boot_id: Some(boot_id),
            },
            offer,
            identity: WorkerIdentity { node_id, boot_id },
            generation,
            credential,
        }
    }

    fn journal(&self) -> PathBuf {
        self.layout.current(self.query.slot).join("journal")
    }

    fn hold(&self, reason: &str) {
        write_private(&self.layout.slot_held(self.query.slot), reason.as_bytes()).unwrap();
    }

    fn sample(&self) -> Diagnosis {
        self.query.inspect(&self.layout, limits())
    }

    fn reserve(&self) {
        let dir = self.journal();
        let mut journal = Journal::create_identity(&dir, self.identity.clone(), limits()).unwrap();
        let artifact = self.offer.offered.offer.manifest.harness.adapter.clone();
        let runtime = RuntimeIdentity {
            runtime: artifact.clone(),
            qualification: artifact,
        };
        let clock = TestClock::new();
        let now = aq_node_service::native_transport::boot_ns().unwrap();
        clock.advance_to(now);
        let deadline = now + self.offer.offered.reservation_ttl_ms * 1_000_000;
        journal
            .reserve(self.offer.clone(), runtime, deadline, 1)
            .unwrap();
    }
}

#[tokio::test]
async fn slot_hold_diagnosis_checks_current_identity_without_using_the_historical_start_as_proof() {
    let mut f = Fixture::new(3);
    let attempt = f.query.expected_attempt_id;
    f.reserve();
    let published = fs::read(f.journal().join("journal.json")).unwrap();
    let pending = f.journal().join("journal.pending");
    write_private(&pending, b"unacknowledged snapshot").unwrap();
    let hold = format!("recovery_exhausted: attempt {attempt}: {}", f.credential);
    f.hold(&hold);
    let shown = f.sample();
    assert_eq!(shown.hold_code, Some("recovery_exhausted"));
    assert_eq!(shown.hold_attempt_id, Some(attempt));
    assert_eq!(shown.missing_evidence, Some("physical_stop_missing"));
    assert!(shown.source_workspace.is_none());
    assert_eq!(shown.recovery_owner, "aq_owner");
    let evidence = shown.journal_attempt.as_ref().unwrap();
    assert_eq!(evidence.boot_id, f.identity.boot_id);
    assert_eq!(evidence.attempt_id, attempt);
    assert_eq!(evidence.generation, f.generation);
    assert_eq!(evidence.journal_revision, 2);
    assert!(
        !serde_json::to_string(&shown)
            .unwrap()
            .contains(&f.credential)
    );
    assert!(shown.observed_at_ms > 0);

    f.query.expected_generation = Some(f.generation + 1);
    assert_eq!(
        f.sample().missing_evidence,
        Some("expected_generation_mismatch")
    );
    f.query.expected_generation = Some(f.generation);
    f.query.expected_boot_id = Some(Uuid::new_v4());
    assert_eq!(f.sample().missing_evidence, Some("expected_boot_mismatch"));
    f.query.expected_boot_id = Some(f.identity.boot_id);
    f.query.expected_attempt_id = Uuid::new_v4();
    assert_eq!(
        f.sample().missing_evidence,
        Some("expected_attempt_mismatch")
    );
    f.query.expected_attempt_id = attempt;
    f.hold(&format!("copy_back_refused: attempt {}", Uuid::new_v4()));
    assert_eq!(
        f.sample().missing_evidence,
        Some("hold_journal_attempt_mismatch")
    );
    f.hold("copy_back_refused: attempt missing-id");
    assert_eq!(f.sample().missing_evidence, Some("hold_attempt_invalid"));
    f.hold(&format!(
        "journal_inconsistent: cause mentions attempt {attempt}"
    ));
    let unnamed = f.sample();
    assert_eq!(unnamed.hold_attempt_id, None);
    assert_eq!(unnamed.missing_evidence, Some("hold_attempt_missing"));
    assert_eq!(unnamed.journal_attempt.unwrap().generation, f.generation);
    f.hold(&hold);
    let lock = lock_state_root(&f.layout.current(f.query.slot)).unwrap();
    assert_eq!(f.sample().missing_evidence, Some("recovery_in_progress"));
    drop(lock);
    assert_eq!(
        fs::read(f.journal().join("journal.json")).unwrap(),
        published
    );
    assert_eq!(fs::read(pending).unwrap(), b"unacknowledged snapshot");
    assert_eq!(
        fs::read(f.layout.slot_held(f.query.slot)).unwrap(),
        hold.as_bytes()
    );
}

#[tokio::test]
async fn slot_hold_diagnosis_contains_only_allowlisted_data_for_bad_journals_and_unknown_codes() {
    let f = Fixture::new(1);
    assert_eq!(f.sample().missing_evidence, Some("journal_missing"));
    f.hold("journal_inconsistent");
    assert_eq!(f.sample().missing_evidence, Some("journal_missing"));
    f.reserve();
    let path = f.journal().join("journal.json");
    let published = fs::read(&path).unwrap();
    let malformed = format!(r#"{{"state":{{"private":"{}""#, f.credential);
    write_private(&path, malformed.as_bytes()).unwrap();
    let shown = f.sample();
    assert_eq!(shown.missing_evidence, Some("journal_format"));
    assert!(shown.journal_attempt.is_none());
    assert!(
        !serde_json::to_string(&shown)
            .unwrap()
            .contains(&f.credential)
    );
    assert_eq!(fs::read(&path).unwrap(), malformed.as_bytes());
    let mut altered: serde_json::Value = serde_json::from_slice(&published).unwrap();
    altered["state"]["revision"] = 3.into();
    write_private(&path, &serde_json::to_vec(&altered).unwrap()).unwrap();
    assert_eq!(f.sample().missing_evidence, Some("journal_checksum"));
    write_private(&path, &published).unwrap();
    f.hold(&format!(
        "{}: attempt {}",
        f.credential, f.query.expected_attempt_id
    ));
    let shown = f.sample();
    assert_eq!(shown.hold_code, Some("local_recovery"));
    assert_eq!(shown.hold_attempt_id, None);
    assert_eq!(
        shown.missing_evidence,
        Some("allowlisted_hold_code_missing")
    );
    assert!(
        !serde_json::to_string(&shown)
            .unwrap()
            .contains(&f.credential)
    );
    f.hold(&f.credential.repeat(512));
    assert_eq!(f.sample().missing_evidence, Some("hold_unreadable"));
}

#[tokio::test]
async fn slot_hold_diagnosis_enforces_enrollment_and_journal_node_identity() {
    use clap::Parser;

    let mut f = Fixture::new(5);
    f.reserve();
    let cli = crate::Cli::try_parse_from([
        "aq-worker",
        "service",
        "diagnose-hold",
        "--profile",
        "test",
        "--node",
        "1",
        "--node-id",
        &f.query.node_id.to_string(),
        "--slot",
        "5",
        "--expected-attempt-id",
        &f.query.expected_attempt_id.to_string(),
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        crate::Cmd::Service {
            command: ServiceCmd::DiagnoseHold(_)
        }
    ));
    assert!(f.query.enrolled_layout(&f.machine).is_ok());
    f.query.node_id = Uuid::new_v4();
    let err = f.query.enrolled_layout(&f.machine).err().unwrap();
    assert_eq!(err.to_string(), "node_identity_mismatch");
    f.hold("journal_unreadable: node");
    let shown = f.sample();
    assert_eq!(shown.missing_evidence, Some("journal_node_mismatch"));
    assert!(shown.journal_attempt.is_none());
    f.query.node = 2;
    assert!(f.query.enrolled_layout(&f.machine).is_err());
}

#[tokio::test]
async fn slot_hold_diagnosis_available_checks_scope_without_changing_journals() {
    let mut f = Fixture::new(8);
    f.reserve();
    let published = fs::read(f.journal().join("journal.json")).unwrap();
    // A running recovery owner does not make a read-only inspection mutate state.
    let held = lock_state_root(&f.layout.current(8)).unwrap();
    let shown = f.sample();
    let evidence = shown.available_slot.unwrap();
    assert_eq!(evidence.state, "unknown");
    assert_eq!(evidence.reason, Some("physical_stop_missing"));
    assert_eq!(evidence.launched, None);
    assert_eq!(evidence.inventory_stale, Some(true));
    assert_eq!(evidence.boot_id, Some(f.identity.boot_id));
    assert_eq!(evidence.generation, Some(f.generation));
    assert_eq!(evidence.stop_proof_digest, None);
    f.query.expected_boot_id = Some(Uuid::new_v4());
    assert_eq!(f.sample().missing_evidence, Some("expected_boot_mismatch"));
    f.query.expected_boot_id = None;
    assert_eq!(f.sample().missing_evidence, Some("expected_boot_mismatch"));
    f.query.expected_boot_id = Some(f.identity.boot_id);
    f.query.expected_generation = Some(f.generation + 1);
    assert_eq!(
        f.sample().missing_evidence,
        Some("expected_generation_mismatch")
    );
    assert_eq!(
        fs::read(f.journal().join("journal.json")).unwrap(),
        published
    );
    assert!(!f.layout.slot_held(8).exists());
    drop(held);
}

#[tokio::test]
async fn slot_hold_diagnosis_available_reports_reuse_without_claiming_old_stop() {
    let mut f = Fixture::new(8);
    f.reserve();
    let original_attempt = f.query.expected_attempt_id;
    let archive = f.layout.archive_current(8, false).unwrap().unwrap();
    f.layout.fresh_current(8).unwrap();
    let reused = Uuid::new_v4();
    let offer = &mut f.offer.offered.offer;
    offer.binding.attempt_id = reused;
    if let SessionIdentity::Remote { attempt_id, .. } = &mut offer.binding.session {
        *attempt_id = reused;
    }
    offer.manifest.bindings.attempt_id = reused;
    offer.manifest.bindings.session = offer.binding.session.clone();
    offer.binding.launch_manifest_digest =
        aq_session_protocol::canonical_digest(&offer.manifest).unwrap();
    f.offer.offered.lifecycle_binding = aq_admission::transport::lifecycle_binding(offer).unwrap();
    f.reserve();
    let current = fs::read(f.journal().join("journal.json")).unwrap();
    let archived = fs::read(archive.join("journal/journal.json")).unwrap();
    let evidence = f.sample().available_slot.unwrap();
    assert_eq!(evidence.state, "unknown");
    assert_eq!(evidence.reused_by_attempt_id, Some(reused));
    assert_eq!(evidence.generation, Some(f.generation));
    assert_eq!(f.query.expected_attempt_id, original_attempt);
    assert_eq!(evidence.stop_proof_digest, None);
    assert_eq!(fs::read(f.journal().join("journal.json")).unwrap(), current);
    assert_eq!(
        fs::read(archive.join("journal/journal.json")).unwrap(),
        archived
    );
    // If the old history disappears, the new occupant still cannot prove a stop.
    fs::remove_dir_all(&archive).unwrap();
    let evidence = f.sample().available_slot.unwrap();
    assert_eq!(evidence.state, "unknown");
    assert_eq!(evidence.reused_by_attempt_id, Some(reused));
    assert_eq!(evidence.stop_proof_digest, None);
}

#[test]
fn available_diagnosis_distinguishes_missing_attempt_from_unreadable_custody() {
    let f = Fixture::new(8);
    drop(Journal::create_identity(&f.journal(), f.identity.clone(), limits()).unwrap());
    let assert_unknown = |reason| {
        let diagnosis = f.sample();
        assert_eq!(diagnosis.missing_evidence, Some(reason));
        let report = serde_json::to_value(&diagnosis).unwrap();
        assert_eq!(report["next_action"], "inspect_retained_history");
        assert!(report.get("source_workspace").is_none());
        let evidence = diagnosis.available_slot.unwrap();
        assert_eq!(evidence.state, "unknown");
        assert_eq!(evidence.reason, Some(reason));
        assert_eq!(evidence.stop_proof_digest, None);
    };
    assert_unknown("journal_attempt_missing");

    let archive = f.layout.archive_dir(8).join("unreadable");
    fs::create_dir_all(&archive).unwrap();
    assert_unknown("journal_unreadable");
    fs::remove_dir(archive).unwrap();

    let retained = f
        .layout
        .terminal_custody(8, f.query.expected_attempt_id, f.generation);
    std::os::unix::fs::symlink(retained.with_extension("missing"), &retained).unwrap();
    assert_unknown("journal_unreadable");
    fs::remove_file(retained).unwrap();
    assert_unknown("journal_attempt_missing");
}

#[test]
fn setup_failures_produce_bounded_json_reasons() {
    let mut f = Fixture::new(1);
    let assert_reason = |reason| {
        let diagnosis = f.query.unavailable(reason);
        let value = serde_json::to_value(diagnosis).unwrap();
        assert_eq!(value["missing_evidence"], reason);
        assert!(!value["missing_evidence"].as_str().unwrap().is_empty());
        assert_eq!(value["next_action"], "verify_worker_configuration");
        assert!(!value.to_string().contains(&f.credential));
    };
    assert_reason(f.query.setup_profile(&f.machine).err().unwrap());
    assert_eq!(
        f.query.setup_profile(&f.machine).err(),
        Some("service_configuration_unavailable")
    );
    write_private(&f.machine.service_toml(), b"invalid private configuration").unwrap();
    assert_eq!(
        f.query.setup_profile(&f.machine).err(),
        Some("service_configuration_unavailable")
    );
    let config = format!(
        "schema_version = 1\nprofile = 'test'\nmachine_key = 'test'\nnodes = 1\nnative_template = '{}'\nstate_root = '{}'\nruntime_root = '{}'\n[aq_git]\nbinary = '/usr/bin/false'\ngit_executable = '/usr/bin/git'\n",
        f._dir.path().join("absent.json").display(),
        f.machine.state_root.display(),
        f.machine.runtime_root.display(),
    );
    write_private(&f.machine.service_toml(), config.as_bytes()).unwrap();
    assert_eq!(
        f.query.setup_profile(&f.machine).err(),
        Some("native_template_unavailable")
    );
    assert_reason(f.query.setup_profile(&f.machine).err().unwrap());
    fs::remove_file(f.layout.slot_enrollment(1)).unwrap();
    assert_eq!(
        f.query.enrolled_layout(&f.machine).err(),
        Some("node_enrollment_unavailable")
    );
    assert_reason(f.query.enrolled_layout(&f.machine).err().unwrap());
    f.query.node = 2;
    assert_eq!(
        f.query.enrolled_layout(&f.machine).err(),
        Some("node_not_enrolled")
    );
    f.query.profile = "../invalid".into();
    assert_eq!(f.query.setup().err(), Some("profile_unavailable"));
    f.query.slot = 0;
    assert_eq!(f.query.setup().err(), Some("invalid_diagnostic_scope"));
}

#[test]
fn a_recovery_hold_reports_saved_failures_even_while_recovery_owns_the_slot() {
    let f = Fixture::new(1);
    let attempt = f.query.expected_attempt_id;
    f.hold(&format!(
        "result_source_retention_failed: attempt {attempt}"
    ));
    let path = f
        .layout
        .current(1)
        .join(format!("result-source-{attempt}.failures"));
    write_private(
        &path,
        format!(
            "8\ntransient\nsource transfer endpoint returned 503 Service Unavailable: {}",
            f.credential
        )
        .as_bytes(),
    )
    .unwrap();
    let held = lock_state_root(&f.layout.current(1)).unwrap();
    let diagnosis = f.sample();
    assert_eq!(diagnosis.hold_code, Some("result_source_retention_failed"));
    assert_eq!(diagnosis.missing_evidence, Some("recovery_in_progress"));
    let value = serde_json::to_value(diagnosis).unwrap();
    assert_eq!(value["recovery_failures"]["count"], 8);
    assert_eq!(
        value["recovery_failures"]["last_cause"],
        "source_transport_unconfirmed"
    );
    assert!(!value.to_string().contains(&f.credential));
    drop(held);
    for (bytes, reason) in [
        (b"bad\nlast".as_slice(), "recovery_failures_invalid"),
        (b"1\n\xff".as_slice(), "recovery_failures_invalid"),
    ] {
        write_private(&path, bytes).unwrap();
        assert_eq!(f.sample().missing_evidence, Some(reason));
    }
    write_private(&path, &vec![b'x'; 8193]).unwrap();
    assert_eq!(
        f.sample().missing_evidence,
        Some("recovery_failures_unreadable")
    );
}

#[test]
fn filesystem_failures_have_specific_diagnosis_gaps() {
    let f = Fixture::new(1);
    f.hold(&format!(
        "recovery_exhausted: attempt {}",
        f.query.expected_attempt_id
    ));
    let current = f.layout.current(1);
    fs::remove_dir(&current).unwrap();
    assert_eq!(f.sample().missing_evidence, Some("current_state_missing"));
    write_private(&current, b"not a directory").unwrap();
    assert_eq!(
        f.sample().missing_evidence,
        Some("current_state_unavailable")
    );
    fs::remove_file(&current).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&current).unwrap();
    let journal = Journal::create_identity(&f.journal(), f.identity.clone(), limits()).unwrap();
    drop(journal);
    assert_eq!(f.sample().missing_evidence, Some("journal_attempt_missing"));
    write_private(&f.layout.slot_held(1), b"\xff").unwrap();
    assert_eq!(f.sample().missing_evidence, Some("hold_unreadable"));
    let root = f.layout.slot_state(1);
    let retained = root.with_file_name("retained-slot");
    fs::rename(&root, &retained).unwrap();
    std::os::unix::fs::symlink(&retained, &root).unwrap();
    assert_eq!(f.sample().missing_evidence, Some("slot_state_unavailable"));
}

#[tokio::test]
async fn independent_diagnosis_reads_only_a_verified_idle_poll_without_taking_ownership() {
    const ROOT: &str = "AQ_TEST_POLL_STATE";
    const BOOT: &str = "AQ_TEST_POLL_BOOT";
    const REASON: &str = "AQ_TEST_POLL_REASON";
    let mut f = Fixture::new(8);
    if let Some(state) = std::env::var_os(ROOT) {
        f.layout.state_root = state.into();
        f.query.expected_boot_id = Some(Uuid::new_v4());
        let result = f.sample();
        let evidence = result.available_slot.unwrap();
        assert_eq!(evidence.state, "unknown");
        assert_eq!(evidence.reason.unwrap(), std::env::var(REASON).unwrap());
        assert!(evidence.stop_proof_digest.is_none() && evidence.launched.is_none());
        assert!(evidence.boot_id.is_none() && evidence.reused_by_attempt_id.is_none());
        f.query.expected_boot_id = Some(std::env::var(BOOT).unwrap().parse().unwrap());
        assert_eq!(f.sample().missing_evidence, Some("journal_unreadable"));
        return;
    }
    let boot = Uuid::new_v4();
    let run = |reason| {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("independent_diagnosis_reads_only_a_verified_idle_poll_without_taking_ownership")
            .env(ROOT, &f.layout.state_root)
            .env(BOOT, boot.to_string())
            .env(REASON, reason)
            .output()
            .unwrap();
        assert!(child.status.success(), "{child:?}");
    };
    let writer = Journal::create_identity(
        &f.journal(),
        WorkerIdentity {
            node_id: f.identity.node_id,
            boot_id: boot,
        },
        limits(),
    )
    .unwrap();
    let path = f.journal().join("journal.json");
    let bytes = fs::read(&path).unwrap();
    run("journal_unreadable"); // The journal lock alone isn't a live poll.
    let root = f.layout.current(8);
    let held = aq_node_service::session::own_state_root(&root).unwrap();
    run("journal_attempt_missing");
    assert!(lock_state_root(&root).is_err());
    assert!(Journal::inspect(&f.journal(), f.identity.node_id, limits()).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let pending = f.journal().join("journal.pending");
    write_private(&pending, b"pending").unwrap();
    run("journal_unreadable");
    assert_eq!(fs::read(&pending).unwrap(), b"pending");
    fs::remove_file(&pending).unwrap();
    let mut damaged: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    damaged["digest"] = serde_json::json!("0".repeat(64));
    write_private(&path, &serde_json::to_vec(&damaged).unwrap()).unwrap();
    run("journal_unreadable");
    write_private(&path, &bytes).unwrap();
    let archive = f.layout.archive_dir(8).join("unknown");
    fs::create_dir_all(&archive).unwrap();
    run("journal_unreadable");
    fs::remove_dir(archive).unwrap();
    run("journal_attempt_missing");
    drop(writer);
    fs::rename(f.journal(), root.join("previous")).unwrap();
    f.reserve();
    let _writer = Journal::open(&f.journal(), f.identity.node_id, limits()).unwrap();
    run("journal_unreadable");
    drop(held);
}

#[tokio::test]
async fn held_slot_reports_exact_identity_across_boots_and_explicit_unknown_evidence() {
    use aq_machine_load::slot_availability::{HeldSlotIdentity, SlotHistory};
    let f = Fixture::new(1);
    f.reserve();
    f.hold(&format!(
        "recovery_exhausted: attempt {}: private cause",
        f.query.expected_attempt_id
    ));
    let published = fs::read(f.journal().join("journal.json")).unwrap();
    let snapshot = |boot| {
        // A fresh history models a restarted supervisor; identity comes from disk.
        let mut history = SlotHistory::default();
        history.observe(1, Some("recovery_exhausted"), 1);
        let mut report = history.snapshot(f.identity.node_id, boot, 1, 2).unwrap();
        crate::service::machine_reporting::enrich_held_slots(
            &mut report,
            &f.layout,
            Some(limits()),
        );
        assert_eq!(report.unavailable.len(), 1);
        assert_eq!(report.unavailable[0].code, "recovery_exhausted");
        report
    };
    for boot in [f.identity.boot_id, Uuid::new_v4()] {
        let report = snapshot(boot);
        let identity = &report.unavailable[0].identity;
        assert_eq!(
            identity,
            &HeldSlotIdentity::Known {
                attempt_id: f.query.expected_attempt_id,
                assignment_generation: f.generation,
                boot_id: f.identity.boot_id,
            }
        );
        let wire = serde_json::to_value(&report).unwrap();
        assert_eq!(wire["boot_id"], boot.to_string());
        assert_eq!(
            wire["unavailable"][0]["identity"],
            serde_json::json!({
                "status": "known", "attempt_id": f.query.expected_attempt_id,
                "assignment_generation": f.generation, "boot_id": f.identity.boot_id,
            })
        );
        assert!(
            !serde_json::to_string(&wire)
                .unwrap()
                .contains("private cause")
        );
        assert_eq!(f.sample().journal_attempt.unwrap().generation, f.generation);
    }
    assert_eq!(
        fs::read(f.journal().join("journal.json")).unwrap(),
        published
    );
    // The report's inspection yields to a slot owner such as recovery, and still
    // reports the owner's published binding without waiting for it.
    let owner = lock_state_root(&f.layout.current(1)).unwrap();
    assert_eq!(
        snapshot(Uuid::new_v4()).unavailable[0].identity,
        HeldSlotIdentity::Known {
            attempt_id: f.query.expected_attempt_id,
            assignment_generation: f.generation,
            boot_id: f.identity.boot_id,
        }
    );
    drop(owner);
    fs::write(f.journal().join("journal.json"), b"corrupt").unwrap();
    assert_eq!(
        snapshot(Uuid::new_v4()).unavailable[0].identity,
        HeldSlotIdentity::Unknown {
            missing_evidence: "journal_format".into(),
        }
    );
    fs::remove_file(f.journal().join("journal.json")).unwrap();
    let unknown = snapshot(Uuid::new_v4());
    assert_eq!(
        serde_json::to_value(&unknown).unwrap()["unavailable"][0]["identity"],
        serde_json::json!({"status": "unknown", "missing_evidence": "journal_missing"})
    );
    assert!(f.layout.slot_held(1).exists());
}

fn held_slot_identity(f: &Fixture) -> aq_machine_load::slot_availability::HeldSlotIdentity {
    held_identity(
        &f.layout,
        f.identity.node_id,
        f.query.slot,
        Some(limits()),
        "result_source_retention_failed",
    )
}

/// The held-slot report and an enrolled hold diagnosis while a retrying source-recovery
/// pass owns the slot: the identity is reported from the published binding on every
/// pass, and is undetermined only before any binding is durable. No pass keeps the lock
/// into the supervisor's back-off.
#[tokio::test]
async fn a_retrying_source_hold_reports_its_identity_while_recovery_owns_the_slot() {
    use aq_machine_load::slot_availability::HeldSlotIdentity;
    use aq_node_service::session::inspect_state_root;
    let f = Fixture::new(1);
    let attempt = f.query.expected_attempt_id;
    let current = f.layout.current(1);
    f.hold(&format!(
        "result_source_retention_failed: attempt {attempt}: {}",
        f.credential
    ));
    let busy = || HeldSlotIdentity::Unknown {
        missing_evidence: "recovery_in_progress".into(),
    };
    // Before any binding is durable the identity is truly undetermined.
    let owner = lock_state_root(&current).unwrap();
    assert_eq!(held_slot_identity(&f), busy());
    assert_eq!(f.sample().missing_evidence, Some("recovery_in_progress"));
    let journal = Journal::create_identity(&f.journal(), f.identity.clone(), limits()).unwrap();
    assert_eq!(held_slot_identity(&f), busy());
    drop((journal, owner));
    fs::remove_dir_all(f.journal()).unwrap();
    f.reserve();
    let known = HeldSlotIdentity::Known {
        attempt_id: attempt,
        assignment_generation: f.generation,
        boot_id: f.identity.boot_id,
    };
    assert_eq!(held_slot_identity(&f), known);

    let passes = std::sync::atomic::AtomicU32::new(0);
    for pass in 1..=5u32 {
        // A pass owns the state root and the journal writer, as salvage does, and fails
        // transiently.
        let recover = async {
            let _owner = lock_state_root(&current).unwrap();
            let _writer = Journal::open(&f.journal(), f.identity.node_id, limits()).unwrap();
            passes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(inspect_state_root(&current).is_err());
            assert_eq!(held_slot_identity(&f), known);
            // The enrolled hold diagnosis answers with the identity and a typed busy gap.
            let shown = f.sample();
            assert_eq!(shown.missing_evidence, Some("recovery_in_progress"));
            assert_eq!(shown.hold_attempt_id, Some(attempt));
            assert!(shown.source_workspace.is_none());
            let value = serde_json::to_value(&shown).unwrap();
            assert_eq!(value["next_action"], "retry_inspection");
            assert_eq!(value["journal_attempt"]["attempt_id"], attempt.to_string());
            assert_eq!(value["journal_attempt"]["generation"], f.generation);
            assert_eq!(
                value["journal_attempt"]["boot_id"],
                f.identity.boot_id.to_string()
            );
            assert!(!value.to_string().contains(&f.credential));
            // Real identity mismatches still win over the busy gap.
            let mut other = DiagnoseHold {
                profile: f.query.profile.clone(),
                node: f.query.node,
                node_id: f.query.node_id,
                slot: f.query.slot,
                expected_attempt_id: attempt,
                expected_generation: Some(f.generation + 1),
                expected_boot_id: f.query.expected_boot_id,
            };
            assert_eq!(
                other.inspect(&f.layout, limits()).missing_evidence,
                Some("expected_generation_mismatch")
            );
            other.expected_generation = Some(f.generation);
            other.expected_attempt_id = Uuid::new_v4();
            assert_eq!(
                other.inspect(&f.layout, limits()).missing_evidence,
                Some("expected_attempt_mismatch")
            );
            Err(anyhow::anyhow!(
                "source transfer endpoint returned 503 Service Unavailable"
            ))
        };
        let outcome =
            crate::service::recovery::source_retries(&current, attempt, 3, recover, async {
                panic!("a transient failure needs no release lookup")
            })
            .await;
        assert_eq!(outcome.is_err(), pass < 3, "pass {pass}");
        // Between passes (the supervisor's back-off) nothing holds the slot lock.
        drop(inspect_state_root(&current).unwrap());
        assert_eq!(held_slot_identity(&f), known);
    }
    assert_eq!(passes.load(std::sync::atomic::Ordering::SeqCst), 5);
    // The read-only inspections changed nothing.
    assert!(!f.journal().join("journal.pending").exists());
    assert!(
        fs::read_to_string(f.layout.slot_held(1))
            .unwrap()
            .starts_with("result_source_retention_failed")
    );
}

/// aq-worker e6f06260: desktop-pg slot 6 was listed as `result_source_retention_failed` with an
/// unknown identity for hours while its owed push was refused. While an owed push is pending
/// (its hold, its failure count and give-up record in `current`), the report names the attempt.
#[tokio::test]
async fn a_slot_held_for_an_owed_push_reports_its_attempt() {
    use aq_machine_load::slot_availability::{HeldSlotIdentity, SlotHistory};
    let f = Fixture::new(1);
    f.reserve();
    let attempt = f.query.expected_attempt_id;
    let current = f.layout.current(1);
    for given_up in [false, true] {
        let cause = if given_up {
            "owed source push given up after 18 failed pushes; workspace kept for recovery"
        } else {
            "owed source push failed (3 of 6), retried"
        };
        f.hold(&format!(
            "result_source_retention_failed: attempt {attempt}: {cause}: publication of \
             refs/heads/aq/task refused (HTTP 403)"
        ));
        write_private(
            &current.join(format!("owed-push-{attempt}.failures")),
            b"3\npublication of refs/heads/aq/task refused (HTTP 403)",
        )
        .unwrap();
        if given_up {
            write_private(
                &current.join(format!("owed-push-{attempt}.given-up.json")),
                br#"{"schema_version":1}"#,
            )
            .unwrap();
        }
        let mut history = SlotHistory::default();
        history.observe(1, Some("result_source_retention_failed"), 1);
        let mut report = history
            .snapshot(f.identity.node_id, f.identity.boot_id, 1, 2)
            .unwrap();
        crate::service::machine_reporting::enrich_held_slots(
            &mut report,
            &f.layout,
            Some(limits()),
        );
        assert_eq!(report.unavailable[0].code, "result_source_retention_failed");
        assert_eq!(
            report.unavailable[0].identity,
            HeldSlotIdentity::Known {
                attempt_id: attempt,
                assignment_generation: f.generation,
                boot_id: f.identity.boot_id,
            },
            "given up: {given_up}"
        );
    }
}
