use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
#[path = "../../../tests/support/result_history.rs"]
mod history_fixture;
#[path = "../../../tests/support/result_pending_submission.rs"]
mod pending_submission_tests;
use crate::native::journal::RuntimeIdentity;
use history_fixture::binding;
pub(crate) use history_fixture::history;
use pending_submission_tests::directories;
pub(crate) use pending_submission_tests::pending_submission;

fn publish(storage: &ChannelStorage) -> wire::Binding {
    let b = binding();
    let presence = wire::Presence {
        schema_version: 1,
        binding_digest: b.digest().unwrap(),
        kernel_boot_id: Uuid::from_u128(99),
        original_execution_deadline_boot_ns: 100,
        original_hard_deadline_boot_ns: 200,
    };
    storage.publish(&b, &presence).unwrap();
    storage.verify_control(&b, &presence).unwrap();
    b
}
#[test]
fn result_storage_control_custody_and_first_intake_lock_are_actual() {
    let (_temp, workspace, path) = directories();
    let storage = ChannelStorage::create(&path, &workspace).unwrap();
    let b = publish(&storage);
    assert!(storage.intake_open().unwrap());
    assert!(storage.read_submission().unwrap().is_none());
    let submission = wire::Submission::new(
        b,
        wire::SubmissionInput {
            schema_version: 1,
            conclusion: wire::Conclusion::new("Change made; tests passed; limits unknown").unwrap(),
        },
    )
    .unwrap();
    let bytes = wire::encode(&submission).unwrap();
    let p = storage.submissions().join("submission.json");
    std::fs::write(&p, &bytes).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(storage.read_submission().unwrap().unwrap(), bytes);
    storage.close_intake();
    assert!(!storage.intake_open().unwrap());
    let presence = std::fs::File::open(path.join("owner.lock")).unwrap();
    assert!(
        fs2::FileExt::try_lock_shared(&presence).is_err(),
        "completion owner remains present after closing new intake"
    );
    storage.release_presence();
    fs2::FileExt::try_lock_shared(&presence).unwrap();
    assert!(ChannelStorage::create(&path, &workspace).is_err()); // Never adopt a previous directory.
}
/// R13: the next worker process takes over exactly the published intake, one owner at a time.
#[test]
fn a_released_intake_is_reopened_by_one_owner_with_the_original_control_files() {
    let (_temp, workspace, path) = directories();
    let storage = ChannelStorage::create(&path, &workspace).unwrap();
    let pins = storage.pins().clone();
    let binding = publish(&storage);
    let bytes = std::fs::read(path.join(wire::PRESENCE_FILE)).unwrap();
    let presence: wire::Presence = wire::decode(&bytes).unwrap();
    let reopen = |presence| ChannelStorage::reopen(&path, &pins, &binding, presence);
    assert!(reopen(&presence).is_err(), "its worker still owns it");
    drop(storage);
    let again = reopen(&presence).unwrap();
    assert!(again.intake_open().unwrap());
    assert!(reopen(&presence).is_err());
    drop(again);
    let mut changed = presence.clone();
    changed.original_execution_deadline_boot_ns += 1;
    assert!(reopen(&changed).is_err(), "a restart extends no deadline");
}
/// R13: the driver's claim, made while no worker process owns the intake, is not refused: it
/// waits, and the next worker that reopens the intake finds it.
#[test]
fn a_driver_claim_made_between_two_workers_is_taken_by_the_next() {
    use crate::sandbox_driver::{ClaimOutcome, submit_claim_now, submit_claim_with};
    let (_temp, workspace, path) = directories();
    let storage = ChannelStorage::create(&path, &workspace).unwrap();
    let pins = storage.pins().clone();
    let b = binding();
    let now = aq_agent_client::journal::Stamp::now().unwrap();
    let presence = wire::Presence {
        schema_version: 1,
        binding_digest: b.digest().unwrap(),
        kernel_boot_id: now.boot_id,
        original_execution_deadline_boot_ns: (now.boottime_ms + 3_600_000) * 1_000_000,
        original_hard_deadline_boot_ns: (now.boottime_ms + 3_600_000) * 1_000_000,
    };
    storage.publish(&b, &presence).unwrap();
    drop(storage); // its worker stops
    // A completion timeout must end even when the peer stays absent. It must
    // not enter the ordinary claim's one-hour owner-recovery wait below.
    let failed = submit_claim_now(Some(&path), "Runner failure: notify_wait_exceeded".into());
    assert!(matches!(&failed, ClaimOutcome::Refused(why) if why.contains("owner_unavailable")));
    assert_eq!(
        failed.exit_code(3),
        crate::sandbox_driver::CLAIM_REFUSED_EXIT
    );
    let mut next = None;
    let claimed = submit_claim_with(Some(&path), "Changes: none".into(), || {
        assert!(next.is_none(), "the claim waits once, for the next worker");
        next = Some(ChannelStorage::reopen(&path, &pins, &b, &presence).unwrap());
    });
    assert_eq!(claimed, ClaimOutcome::Submitted { exit_code: 10 });
    let next = next.expect("the claim waited for an owner");
    assert!(next.read_submission().unwrap().is_some());
}
#[test]
fn result_storage_refuses_route_replacement_and_workspace_overlap() {
    let (temp, workspace, path) = directories();
    let storage = ChannelStorage::create(&path, &workspace).unwrap();
    std::fs::rename(&path, temp.path().join("retained-original")).unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    assert!(storage.verify().is_err());
    assert!(ChannelStorage::create(&workspace.join("result"), &workspace).is_err());
}
#[test]
fn result_storage_refuses_links_special_members_and_wrong_modes() {
    let (temp, workspace, path) = directories();
    let storage = ChannelStorage::create(&path, &workspace).unwrap();
    let p = storage.submissions().join("submission.json");
    let foreign = temp.path().join("foreign");
    std::fs::write(&foreign, b"{}").unwrap();
    std::os::unix::fs::symlink(&foreign, &p).unwrap();
    assert!(storage.read_submission().is_err());
    std::fs::remove_file(&p).unwrap();
    std::fs::hard_link(&foreign, &p).unwrap();
    assert!(storage.read_submission().is_err());
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&p, b"{}").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(storage.read_submission().is_err());
}
#[test]
fn result_ack_is_projection_and_unknown_pending_is_preserved() {
    let (_temp, workspace, path) = directories();
    let storage = ChannelStorage::create(&path, &workspace).unwrap();
    let b = publish(&storage);
    let ack = wire::Acknowledgment {
        schema_version: 1,
        operation_id: b.operation_id,
        report_id: b.report_id,
        binding_digest: b.digest().unwrap(),
        submission_digest: Digest::of(b"example"),
        phase: wire::Phase::Accepted,
    };
    storage.write_ack(&ack).unwrap();
    assert_eq!(
        std::fs::read(path.join("ack.json")).unwrap(),
        wire::encode(&ack).unwrap()
    );
    std::fs::write(path.join("ack.pending"), b"unknown prior write").unwrap();
    assert!(storage.write_ack(&ack).is_err());
    assert_eq!(
        std::fs::read(path.join("ack.pending")).unwrap(),
        b"unknown prior write"
    );
}
#[test]
fn result_module_alone_does_not_prove_counted_startup_delivery() {
    let value:serde_json::Value=serde_json::from_slice(include_bytes!("../../../../../vendor/aq-phase-terminal-protocol-0.1.1/tests/data/preparation-v2.fixture.json")).unwrap();
    let mut offer: aq_admission::startup::NativeOffer =
        serde_json::from_value(value["proposal"]["original"].clone()).unwrap();
    let startup = wire::startup_artifact();
    offer.offered.offer.manifest.modules.push(startup.clone());
    assert!(!counted_startup(&offer));
    let mut context = offer.offered.offer.manifest.context.references[0].clone();
    context.artifact = startup.clone();
    context.bytes = wire::STARTUP_TEXT.len() as u64;
    context.required = true;
    context.delivery = aq_session_protocol::ContextDelivery::Startup;
    offer
        .offered
        .offer
        .manifest
        .context
        .references
        .push(context);
    assert!(!counted_startup(&offer));
    offer
        .startup
        .startup_inputs
        .push(aq_admission::startup::InputSpan {
            artifact: startup,
            offset: 0,
            bytes: wire::STARTUP_TEXT.len() as u64,
        });
    assert!(counted_startup(&offer));
}
#[test]
fn result_namespace_is_owned_and_allocates_disjoint_attempt_children() {
    let (temp, _, _) = directories();
    let path = temp.path().join("results");
    let ns = storage::Namespace::create(&path).unwrap();
    let first = ns.attempt(&path, Uuid::from_u128(1)).unwrap();
    let second = ns.attempt(&path, Uuid::from_u128(2)).unwrap();
    assert_ne!(first, second);
    assert_eq!(first.parent(), Some(path.as_path()));
    assert!(
        storage::Namespace::create(&path).is_err(),
        "a new owner cannot adopt a retained namespace"
    );
    std::fs::rename(&path, temp.path().join("retained-results")).unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    assert!(ns.attempt(&path, Uuid::from_u128(3)).is_err());
}

#[test]
fn reports_without_agent_turns_still_parse_with_their_digests() {
    use aq_admission::{result_record, stopped, transport::ResultReport};
    let vendor = |name: &str| -> serde_json::Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vendor/aq-admission-0.1.13/artifacts")
            .join(name);
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let old = vendor("result-record.fixture.json")["report"].clone();
    let mut report: ResultReport = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(report.agent_turns, None);
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        old,
        "absent stays absent"
    );
    assert_eq!(
        result_record::report_digest(&report).unwrap().as_str(),
        vendor("result-record.python-vectors.json")["report_digest"]
    );
    report.agent_turns = Some(0);
    let sent = serde_json::to_value(&report).unwrap();
    assert_eq!(sent["agent_turns"], 0);
    assert_eq!(
        serde_json::from_value::<ResultReport>(sent)
            .unwrap()
            .agent_turns,
        Some(0)
    );

    // Self-repair R11, R12: the typed provider limit and the started head are sent the same way.
    assert!(report.provider_limit.is_none() && report.started_head.is_none());
    report.provider_limit = Some(aq_admission::transport::ProviderLimit { reset_at_ms: None });
    report.started_head = Some("a".repeat(40));
    result_record::validate_report(&report).unwrap();
    let sent = serde_json::to_value(&report).unwrap();
    assert_eq!(sent["provider_limit"], serde_json::json!({}));
    assert_eq!(sent["started_head"], "a".repeat(40));

    let old = vendor("stopped.fixture.json");
    let mut request: stopped::Request = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(request.agent_turns, None);
    assert_eq!(serde_json::to_value(&request).unwrap(), old);
    assert_eq!(
        request.digest().unwrap().as_str(),
        vendor("stopped.python-vectors.json")["request"]
    );
    request.agent_turns = Some(3);
    let sent = serde_json::to_vec(&request).unwrap();
    assert_eq!(stopped::decode_request(&sent).unwrap().agent_turns, Some(3));
}

#[test]
fn agent_turns_are_unknown_without_a_transcript_directory() {
    use crate::native::launch::{agent_turns, claude_driver_dir, driver_transcript_dir};
    let root = tempfile::tempdir().unwrap();
    let launch = Uuid::from_u128(5);
    assert_eq!(agent_turns(root.path(), launch), None);
    let dir = driver_transcript_dir(&claude_driver_dir(root.path(), launch));
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(agent_turns(root.path(), launch), Some(0));
    let finish = serde_json::json!({"type":"step_finish","part":{"id":"prt_1"}});
    std::fs::write(dir.join("run.jsonl"), format!("{finish}\n")).unwrap();
    assert_eq!(agent_turns(root.path(), launch), Some(1));
}
