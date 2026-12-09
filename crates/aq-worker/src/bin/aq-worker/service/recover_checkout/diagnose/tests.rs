use super::*;
use aq_admission::{SessionIdentity, startup::NativeOffer, transport::WorkerIdentity};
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
    assert_eq!(
        f.sample().missing_evidence,
        Some("current_state_unavailable")
    );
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
    assert_eq!(err.to_string(), "diagnostic node identity mismatch");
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
