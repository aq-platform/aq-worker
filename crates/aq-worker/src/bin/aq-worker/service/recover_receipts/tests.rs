use super::*;
use client::ServerReceipts;
use std::sync::Mutex;

mod http;

fn terminal_fixture(refresh: bool) -> serde_json::Value {
    serde_json::from_slice(if refresh {
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/aq-phase-terminal-protocol-0.1.3/artifacts/refresh-v1/fixtures.json"
        ))
    } else {
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/aq-phase-terminal-protocol-0.1.3/artifacts/fixtures.json"
        ))
    })
    .unwrap()
}
fn plan_fixture(refresh: bool) -> Plan {
    let f = terminal_fixture(refresh);
    let r: serde_json::Value = serde_json::from_slice(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/aq-admission-0.1.13/artifacts/result-record.fixture.json"
    )))
    .unwrap();
    // Serialize through the normal client's types so the transport tests can
    // assert exact bytes, not just JSON equivalence.
    let (started_request, started_receipt, stopped_request, stopped_receipt) = if refresh {
        use aq_phase_terminal_protocol::refresh_v1 as w;
        (
            serde_json::to_vec(
                &serde_json::from_value::<w::StartedRequest>(f["started_request"].clone()).unwrap(),
            )
            .unwrap(),
            serde_json::to_vec(
                &serde_json::from_value::<w::StartedReceipt>(f["started_receipt"].clone()).unwrap(),
            )
            .unwrap(),
            serde_json::to_vec(
                &serde_json::from_value::<w::StoppedRequest>(f["stopped_request"].clone()).unwrap(),
            )
            .unwrap(),
            serde_json::to_vec(
                &serde_json::from_value::<w::StoppedReceipt>(f["stopped_receipt"].clone()).unwrap(),
            )
            .unwrap(),
        )
    } else {
        use aq_phase_terminal_protocol as w;
        (
            serde_json::to_vec(
                &serde_json::from_value::<w::StartedRequest>(f["started_request"].clone()).unwrap(),
            )
            .unwrap(),
            serde_json::to_vec(
                &serde_json::from_value::<w::StartedReceipt>(f["started_receipt"].clone()).unwrap(),
            )
            .unwrap(),
            serde_json::to_vec(
                &serde_json::from_value::<w::StoppedRequest>(f["stopped_request"].clone()).unwrap(),
            )
            .unwrap(),
            serde_json::to_vec(
                &serde_json::from_value::<w::StoppedReceipt>(f["stopped_receipt"].clone()).unwrap(),
            )
            .unwrap(),
        )
    };
    let mut request: aq_admission::transport::ResultReport =
        serde_json::from_value(r["report"].clone()).unwrap();
    let mut receipt: aq_admission::result_record::Receipt =
        serde_json::from_value(r["receipt"].clone()).unwrap();
    request.binding =
        serde_json::from_value(f["started_request"]["original"]["binding"].clone()).unwrap();
    request.stop =
        serde_json::from_value(f["stopped_request"]["original"]["evidence"].clone()).unwrap();
    let aq_session_protocol::SessionIdentity::Remote {
        node_id, boot_id, ..
    } = request.binding.session
    else {
        panic!()
    };
    request.identity = aq_admission::transport::WorkerIdentity { node_id, boot_id };
    receipt.binding = request.binding.clone();
    let stop_ack: aq_admission::stopped::Receipt =
        serde_json::from_value(f["stopped_receipt"]["original"].clone()).unwrap();
    receipt.stopped_receipt = stop_ack.artifact().unwrap();
    receipt.report_digest = aq_admission::result_record::report_digest(&request).unwrap();
    receipt.validate_for(&request).unwrap();
    let result_bytes = serde_json::to_vec(&request).unwrap();
    Plan {
        binding: Binding {
            machine_key: "test-machine".into(),
            node_id,
            boot_id,
            slot: 3,
            generation: request.binding.assignment_generation,
            attempt_id: request.binding.attempt_id,
        },
        journal_digest: Digest::of(b"sealed journal"),
        started_sequence: 7,
        started_request,
        started_receipt,
        outboxes: vec![
            Outbox {
                kind: Kind::Stopped,
                sequence: 9,
                digest: Digest::of(&stopped_request),
                bytes: stopped_request,
                receipt: stopped_receipt,
                headers: vec![],
            },
            Outbox {
                kind: Kind::Result,
                sequence: 12,
                digest: Digest::of(&result_bytes),
                bytes: result_bytes,
                receipt: serde_json::to_vec(&receipt).unwrap(),
                headers: vec![
                    (
                        aq_node_git::transport::PUSHED_REF_HEADER,
                        "refs/heads/saved-result".into(),
                    ),
                    (aq_node_git::transport::PUSHED_HEAD_HEADER, "c".repeat(40)),
                ],
            },
        ],
    }
}
type RecordedCall = (Kind, Vec<u8>, Vec<(&'static str, String)>);

struct Fake {
    present: Mutex<Vec<Kind>>,
    calls: Mutex<Vec<RecordedCall>>,
    fail_result_once: Mutex<bool>,
    inventory_reads: Mutex<usize>,
    lose_stop_at: Option<usize>,
    corrupt_reply: bool,
    release: bool,
    handoff: bool,
}
impl Fake {
    fn new() -> Self {
        Self {
            present: Mutex::new(vec![]),
            calls: Mutex::new(vec![]),
            fail_result_once: Mutex::new(false),
            inventory_reads: Mutex::new(0),
            lose_stop_at: None,
            corrupt_reply: false,
            release: true,
            handoff: true,
        }
    }
}
#[async_trait::async_trait]
impl ReceiptClient for Fake {
    async fn inventory(&self, plan: &Plan) -> Result<ServerReceipts> {
        let mut reads = self.inventory_reads.lock().unwrap();
        *reads += 1;
        let mut present = self.present.lock().unwrap();
        if self.lose_stop_at == Some(*reads) {
            present.retain(|kind| *kind != Kind::Stopped);
        }
        Ok(ServerReceipts {
            stopped: None,
            missing: plan
                .outboxes
                .iter()
                .map(|o| o.kind)
                .filter(|kind| !present.contains(kind))
                .collect(),
            release: Release {
                state: if self.release && present.contains(&Kind::Stopped) {
                    ReleaseState::Released
                } else {
                    ReleaseState::None
                },
                at_ms: None,
            },
            handoff: Handoff {
                state: if self.handoff && present.contains(&Kind::Result) {
                    HandoffState::Delivered
                } else {
                    HandoffState::None
                },
                report_id: None,
            },
        })
    }
    async fn replay(&self, _: &Plan, outbox: &Outbox, _: Option<&VerifiedStop>) -> Result<Vec<u8>> {
        self.calls.lock().unwrap().push((
            outbox.kind,
            outbox.bytes.clone(),
            outbox.headers.clone(),
        ));
        let mut fail = self.fail_result_once.lock().unwrap();
        if outbox.kind == Kind::Result && std::mem::take(&mut *fail) {
            return Err(refuse("injected_response_loss"));
        }
        self.present.lock().unwrap().push(outbox.kind);
        if self.corrupt_reply {
            return Ok(b"changed receipt".to_vec());
        }
        Ok(outbox.receipt.clone())
    }
}

#[tokio::test]
async fn acknowledged_outboxes_recover_missing_server_copies_and_allow_upgrade_convergence() {
    for refresh in [false, true] {
        let plan = plan_fixture(refresh);
        let fake = Fake::new();
        let report = recover(&fake, &plan, || Ok(())).await.unwrap();
        assert_eq!(report.replayed, [Kind::Stopped, Kind::Result]);
        assert!(report.receipts_verified && report.compute_released && report.delivery_handoff);
        {
            let calls = fake.calls.lock().unwrap();
            for (call, original) in calls.iter().zip(&plan.outboxes) {
                assert_eq!(
                    call,
                    &(
                        original.kind,
                        original.bytes.clone(),
                        original.headers.clone()
                    )
                );
            }
        }
        // Upgraded/restarted workers re-read the server instead of treating the
        // locally acknowledged journal as proof of central delivery.
        let report = recover(&fake, &plan, || Ok(())).await.unwrap();
        assert!(report.replayed.is_empty());
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn partially_recovered_retry_sends_only_the_missing_result() {
    let plan = plan_fixture(false);
    let fake = Fake::new();
    *fake.fail_result_once.lock().unwrap() = true;
    let failed = recover(&fake, &plan, || Ok(())).await.err().unwrap();
    assert_eq!(reason(&failed), "injected_response_loss");
    assert_eq!(
        failed.downcast_ref::<RecoveryFailure>().unwrap().0.replayed,
        [Kind::Stopped]
    );
    let report = recover(&fake, &plan, || Ok(())).await.unwrap();
    assert_eq!(report.replayed, [Kind::Result]);
    let calls = fake.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|c| c.0).collect::<Vec<_>>(),
        [Kind::Stopped, Kind::Result, Kind::Result]
    );
    assert_eq!(calls[1], calls[2]);
}

#[tokio::test]
async fn refuses_changed_local_evidence_changed_replay_receipts_and_unverified_settlement() {
    let plan = plan_fixture(false);
    let fake = Fake::new();
    assert_eq!(
        reason(
            &recover(&fake, &plan, || Err(refuse("history_changed")))
                .await
                .err()
                .unwrap()
        ),
        "history_changed"
    );
    assert!(fake.calls.lock().unwrap().is_empty());
    for (release, handoff, corrupt, expected) in [
        (false, true, false, "compute_release_unverified"),
        (true, false, false, "delivery_handoff_unverified"),
        (true, true, true, "replayed_receipt_conflict"),
    ] {
        let mut fake = Fake::new();
        fake.release = release;
        fake.handoff = handoff;
        fake.corrupt_reply = corrupt;
        assert_eq!(
            reason(&recover(&fake, &plan, || Ok(())).await.err().unwrap()),
            expected
        );
    }
}

#[test]
fn supervisor_cli_requires_the_full_original_binding() {
    use clap::Parser;
    let id = Uuid::from_u128(1).to_string();
    let args = [
        "aq-worker",
        "service",
        "recover-receipts",
        "--profile",
        "desktop",
        "--node",
        "1",
        "--machine-key",
        "desktop",
        "--node-id",
        &id,
        "--boot-id",
        &id,
        "--slot",
        "3",
        "--generation",
        "2",
        "--attempt-id",
        &id,
    ];
    assert!(crate::Cli::try_parse_from(args).is_ok());
    for flag in [
        "--machine-key",
        "--node-id",
        "--boot-id",
        "--slot",
        "--generation",
        "--attempt-id",
    ] {
        let position = args.iter().position(|a| a == &flag).unwrap();
        let mut absent = args.to_vec();
        absent.drain(position..position + 2);
        assert!(crate::Cli::try_parse_from(absent).is_err(), "{flag}");
    }
}

fn reserved_current() -> (
    tempfile::TempDir,
    Layout,
    Binding,
    aq_worker::native::journal::Limits,
) {
    use aq_admission::{startup::NativeOffer, transport::WorkerIdentity};
    use aq_worker::native::journal::{Limits, RuntimeIdentity};
    use std::os::unix::fs::DirBuilderExt;
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let layout = Layout {
        node: Some(1),
        config_dir: base.join("config"),
        state_root: base.join("state"),
        runtime_root: base.join("run"),
    };
    let f: serde_json::Value = serde_json::from_slice(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/aq-admission-0.1.13/artifacts/control.fixture.json"
    )))
    .unwrap();
    let offer: NativeOffer = serde_json::from_value(f["native_offer"].clone()).unwrap();
    let launch = &offer.offered.offer.binding;
    let aq_session_protocol::SessionIdentity::Remote {
        node_id, boot_id, ..
    } = launch.session
    else {
        panic!()
    };
    let binding = Binding {
        machine_key: "test-machine".into(),
        node_id,
        boot_id,
        slot: 3,
        generation: launch.assignment_generation,
        attempt_id: launch.attempt_id,
    };
    let limits = Limits {
        slots: 1,
        memory_bytes: 1 << 40,
        cpu_millis: 100_000,
        disk_bytes: 1 << 40,
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(layout.current(3))
        .unwrap();
    let mut journal = Journal::create_identity(
        &layout.current(3).join("journal"),
        WorkerIdentity { node_id, boot_id },
        limits.clone(),
    )
    .unwrap();
    let artifact = offer.offered.offer.manifest.harness.adapter.clone();
    let now = aq_node_service::native_transport::boot_ns().unwrap();
    let deadline = now + offer.offered.reservation_ttl_ms * 1_000_000;
    journal
        .reserve(
            offer,
            RuntimeIdentity {
                runtime: artifact.clone(),
                qualification: artifact,
            },
            deadline,
            1,
        )
        .unwrap();
    drop(journal);
    (temp, layout, binding, limits)
}

fn reserved_archive() -> (
    tempfile::TempDir,
    Layout,
    Binding,
    aq_worker::native::journal::Limits,
    PathBuf,
) {
    let (temp, layout, binding, limits) = reserved_current();
    let archived = layout.archive_current(3, false).unwrap().unwrap();
    (temp, layout, binding, limits, archived)
}

/// P2: recovery posts no handoff notice for an attempt that never launched (its launch
/// failure was declined); a reserved attempt has no host or result.
#[test]
fn a_reserved_attempt_counts_as_never_launched() {
    let (_temp, layout, binding, limits) = reserved_current();
    let journal =
        Journal::open(&layout.current(3).join("journal"), binding.node_id, limits).unwrap();
    let attempt = &journal.state().attempts[&binding.attempt_id];
    assert!(!crate::service::recovery::launched(attempt));
}

#[tokio::test]
async fn archived_lookup_ignores_locked_reused_current_and_preserves_its_hold() {
    use std::os::unix::fs::DirBuilderExt;
    let (_temp, layout, binding, limits, archive) = reserved_archive();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(layout.current(3))
        .unwrap();
    let other_attempt = Uuid::new_v4();
    let current = layout.current(3).join("unrelated-attempt");
    write_private(&current, other_attempt.as_bytes()).unwrap();
    let hold = format!("some_other_hold: attempt {other_attempt}");
    write_private(&layout.slot_held(3), hold.as_bytes()).unwrap();
    let _live = aq_node_service::session::own_state_root(&layout.current(3)).unwrap();
    let original = std::fs::read(archive.join("journal/journal.json")).unwrap();
    let found = history::locate(&layout, &binding, limits, &mut vec![]).unwrap();
    assert!(found.state.attempts.contains_key(&binding.attempt_id));
    found.check().unwrap();
    // The same core action works when a different attempt occupies current.
    let mut plan = plan_fixture(false);
    plan.binding = binding;
    let peer = http::Peer::new(&plan, &[Kind::Result]);
    let server = http::Server::start(&plan, peer, true).await;
    let report = recover(&server.client(), &plan, || found.check())
        .await
        .unwrap();
    assert_eq!(report.replayed, [Kind::Result]);
    assert_eq!(std::fs::read(current).unwrap(), other_attempt.as_bytes());
    assert_eq!(std::fs::read(layout.slot_held(3)).unwrap(), hold.as_bytes());
    assert_eq!(
        std::fs::read(archive.join("journal/journal.json")).unwrap(),
        original
    );
}

#[test]
fn archive_scan_fails_closed_for_missing_ambiguous_corrupt_and_changed_history() {
    use std::os::unix::fs::DirBuilderExt;
    let (_temp, layout, mut binding, limits, archive) = reserved_archive();
    let saved = binding.attempt_id;
    binding.attempt_id = Uuid::new_v4();
    assert_eq!(
        reason(
            &history::locate(&layout, &binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "archived_attempt_missing"
    );
    binding.attempt_id = saved;
    let duplicate = layout.archive_dir(3).join("duplicate");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&duplicate)
        .unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(duplicate.join("journal"))
        .unwrap();
    write_private(
        &duplicate.join("journal/journal.json"),
        &std::fs::read(archive.join("journal/journal.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "ambiguous_attempt_history"
    );
    std::fs::remove_dir_all(&duplicate).unwrap();
    let found = history::locate(&layout, &binding, limits.clone(), &mut vec![]).unwrap();
    assert_eq!(
        reason(&history::plan(&found.state, binding.clone()).err().unwrap()),
        "launch_evidence_missing"
    );
    let mut wrong_boot = binding.clone();
    wrong_boot.boot_id = Uuid::new_v4();
    assert_eq!(
        reason(&history::plan(&found.state, wrong_boot).err().unwrap()),
        "local_boot_mismatch"
    );
    let mut wrong_generation = binding.clone();
    wrong_generation.generation += 1;
    assert_eq!(
        reason(&history::plan(&found.state, wrong_generation).err().unwrap()),
        "local_generation_mismatch"
    );
    write_private(
        &archive.join("journal/journal.json"),
        b"changed sealed evidence",
    )
    .unwrap();
    assert_eq!(reason(&found.check().err().unwrap()), "history_changed");
    drop(found);
    assert_eq!(
        reason(
            &history::locate(&layout, &binding, limits, &mut vec![])
                .err()
                .unwrap()
        ),
        "history_unreadable"
    );
}

mod result_fixture {
    use aq_worker::native::{
        journal::RuntimeIdentity,
        result::{ResultInstallationPins, history},
    };
    mod data {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/result_history.rs"
        ));
    }
    pub(super) fn retired(h: &mut history::ResultHistory) {
        let entries: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/native/result/acknowledged-installations.json"
        )))
        .unwrap();
        let get = |name: &str| serde_json::from_value(entries[0][name].clone()).unwrap();
        let pins = &mut h.scope.installation;
        pins.adapter = get("adapter");
        pins.recipe = get("recipe");
        pins.environment = get("environment");
        pins.client_manifest = get("client_manifest");
        pins.client_executable = get("client_executable");
        h.scope.runtime.runtime = get("runtime");
    }
    pub(super) fn acknowledged(plan: &super::Plan) -> history::ResultHistory {
        use aq_agent_result_local::{Conclusion, Submission, SubmissionInput};
        use aq_session_protocol::Digest;
        use history::{ClaimRecord, ReportIntent, StopAnchor};
        let mut h = data::history();
        let mut request: aq_admission::transport::ResultReport =
            serde_json::from_slice(&plan.outboxes[1].bytes).unwrap();
        let mut receipt: aq_admission::result_record::Receipt =
            serde_json::from_slice(&plan.outboxes[1].receipt).unwrap();
        h.scope.binding.launch = request.binding.clone();
        h.scope.binding.operation_id = request.operation_id;
        h.scope.binding.report_id = request.report_id;
        h.scope.binding.expected_outcome = receipt.expected_outcome.clone();
        h.intake_closed = true;
        let claim = Submission::new(
            h.scope.binding.clone(),
            SubmissionInput {
                schema_version: 1,
                conclusion: Conclusion::new(request.conclusion.as_str()).unwrap(),
            },
        )
        .unwrap();
        let bytes = aq_agent_result_local::encode(&claim).unwrap();
        h.claim = Some(ClaimRecord {
            bytes_digest: Digest::of(&bytes),
            bytes,
            submission_digest: claim.digest().unwrap(),
            recorded_revision: 5,
        });
        h.stop = Some(StopAnchor {
            proof_digest: Digest::of(b"physical stop"),
            native_stopped_revision: 6,
            recorded_revision: 8,
            stopped_receipt: receipt.stopped_receipt.clone(),
            outcome: request.outcome,
        });
        h.source.pushed = Some(aq_node_git::Pushed::Pushed {
            task_ref: "refs/heads/saved-result".into(),
            commit: "c".repeat(40),
        });
        request.source_receipt_ids.clear();
        receipt.report_digest = aq_admission::result_record::report_digest(&request).unwrap();
        h.report = Some(ReportIntent {
            bytes: serde_json::to_vec(&request).unwrap(),
            digest: receipt.report_digest.clone(),
            request,
            recorded_revision: 12,
        });
        h.receipt = Some(receipt);
        h.validate().unwrap();
        h
    }
}

#[test]
fn retired_result_requires_exact_installation_and_complete_acknowledged_history() {
    let mut h = result_fixture::acknowledged(&plan_fixture(true));
    result_fixture::retired(&mut h);
    assert_eq!(
        h.scope.installation.recipe.digest.as_str(),
        "16f60ca10678169804096f15c0c98f0e935f6ba53784d3086fc7bcf55f633524"
    );
    assert_eq!(
        h.scope.installation.adapter.digest.as_str(),
        "b02bb1c8773256f234d5abc1e805f419b9aa78156e8a710b1f6b2790f59d4d2e"
    );
    // Launch validation stays strict. Reading history never upgrades its pins.
    assert!(h.scope.installation.validate().is_err());
    let bytes = serde_json::to_vec(&h).unwrap();
    h.validate().unwrap();
    assert_eq!(serde_json::to_vec(&h).unwrap(), bytes);
    for index in 0..6 {
        let mut changed = h.clone();
        let p = &mut changed.scope.installation;
        let pin = [
            &mut p.adapter,
            &mut p.recipe,
            &mut p.environment,
            &mut p.client_manifest,
            &mut p.client_executable,
            &mut changed.scope.runtime.runtime,
        ]
        .into_iter()
        .nth(index)
        .unwrap();
        pin.digest = Digest::of(b"another revision");
        assert!(changed.validate().is_err());
    }
    for field in ["claim", "stop", "report", "receipt"] {
        let mut changed = serde_json::to_value(&h).unwrap();
        changed[field] = serde_json::Value::Null;
        let result: aq_worker::native::result::history::ResultHistory =
            serde_json::from_value(changed).unwrap();
        assert!(result.validate().is_err(), "{field}");
    }
    h.receipt.as_mut().unwrap().report_digest = Digest::of(b"unverified");
    assert!(h.validate().is_err());
}

fn stopped_state_fixture(
    refresh: bool,
    base: &aq_worker::native::journal::State,
    expected: &Plan,
) -> aq_worker::native::journal::State {
    use aq_worker::native::journal::launch::NativeHostHistory;
    use serde_json::json;
    // Plain synthetic historical data for the planner, never written into
    // a live journal or used to construct execution authority.
    let mut state = base.clone();
    let f = terminal_fixture(refresh);
    let q = &f["started_request"]["original"];
    let stop = &f["stopped_request"]["original"];
    let digest = Digest::of(b"synthetic history");
    let intent = json!({"execution_digest":digest, "binding":q["binding"], "grant_id":q["grant_id"],
        "logical_guardian_id":q["guardian_id"], "launch_id":q["launch_id"], "reservation_id":q["reservation_id"],
        "runtime":{"runtime":q["runtime"], "qualification":q["qualification"]},
        "terminal":{"session":q["binding"]["session"], "terminal_id":Uuid::from_u128(123), "epoch":1},
        "host_root":"/synthetic-only", "root_device":1, "root_inode":1, "pid_namespace":"pid:[1]",
        "profile_digest":digest, "executable":q["runtime"], "helper":q["runtime"], "tmux":q["runtime"],
        "renderer":q["runtime"], "columns":80, "rows":24, "deadline_ns":20, "hard_deadline_ns":30,
        "created_ns":1, "created_revision":1, "started_operation_id":q["operation_id"],
        "stopped_operation_id":stop["evidence"]["stop_operation_id"]});
    let mut host: NativeHostHistory = serde_json::from_value(json!({"intent":intent, "host_intent":null,
        "guardian":null, "start_intended":true, "baseline":null, "running":null, "started_receipt":null,
        "stopped":{"observation":stop["proof"]["observation"], "proof_digest":digest, "recorded_revision":9},
        "uncertain":null, "terminal":null, "refresh_terminal":null})).unwrap();
    let terminal = json!({"started":{"request":f["started_request"], "recorded_revision":7, "receipt":f["started_receipt"]},
        "stopped":{"request":f["stopped_request"], "recorded_revision":9, "receipt":f["stopped_receipt"]}});
    if refresh {
        host.refresh_terminal = Some(serde_json::from_value(terminal).unwrap());
    } else {
        host.terminal = Some(serde_json::from_value(terminal).unwrap());
    }
    let mut a = state.attempts.values().next().unwrap().clone();
    a.reservation.offer.offered.offer.binding =
        serde_json::from_value(q["binding"].clone()).unwrap();
    a.native_host = Some(host);
    a.result = Some(result_fixture::acknowledged(expected));
    state.identity.node_id = expected.binding.node_id;
    state.identity.boot_id = expected.binding.boot_id;
    state.attempts.clear();
    state.attempts.insert(expected.binding.attempt_id, a);
    state
}

#[test]
fn plan_joins_original_started_launch_stop_and_exact_acknowledged_result() {
    for refresh in [false, true] {
        let (_temp, layout, binding, limits, _) = reserved_archive();
        let retained = history::locate(&layout, &binding, limits, &mut vec![]).unwrap();
        let expected = plan_fixture(refresh);
        let state = stopped_state_fixture(refresh, &retained.state, &expected);
        let plan = history::plan(&state, expected.binding.clone()).unwrap();
        assert_eq!(plan.started_request, expected.started_request);
        assert_eq!(plan.started_receipt, expected.started_receipt);
        let result = state.attempts[&expected.binding.attempt_id]
            .result
            .as_ref()
            .unwrap();
        assert_eq!(
            plan.outboxes[1].bytes,
            result.report.as_ref().unwrap().bytes
        );
        assert_eq!(plan.outboxes[1].headers, result.source.pushed_headers());
        let mut archived = state.clone();
        let old = archived
            .attempts
            .get_mut(&expected.binding.attempt_id)
            .unwrap()
            .result
            .as_mut()
            .unwrap();
        result_fixture::retired(old);
        let before = serde_json::to_vec(&archived).unwrap();
        let recovered = history::plan(&archived, expected.binding.clone()).unwrap();
        assert_eq!(recovered.started_request, plan.started_request);
        assert_eq!(recovered.started_receipt, plan.started_receipt);
        for (a, b) in recovered.outboxes.iter().zip(&plan.outboxes) {
            assert_eq!(a.bytes, b.bytes);
            assert_eq!(a.receipt, b.receipt);
            assert_eq!(a.headers, b.headers);
        }
        assert_eq!(recovered.outboxes.len(), 2);
        assert_eq!(serde_json::to_vec(&archived).unwrap(), before);
        for mutation in 0..3 {
            let mut changed = state.clone();
            let a = changed
                .attempts
                .get_mut(&expected.binding.attempt_id)
                .unwrap();
            let code = match mutation {
                0 => {
                    a.native_host.as_mut().unwrap().intent.launch_id = Uuid::new_v4();
                    "local_started_lineage_conflict"
                }
                1 => {
                    a.result
                        .as_mut()
                        .unwrap()
                        .report
                        .as_mut()
                        .unwrap()
                        .bytes
                        .push(b' ');
                    "result_evidence_conflict"
                }
                _ => {
                    a.result.as_mut().unwrap().receipt = None;
                    "result_ack_missing"
                }
            };
            assert_eq!(
                reason(
                    &history::plan(&changed, expected.binding.clone())
                        .err()
                        .unwrap()
                ),
                code
            );
        }
    }
}

#[tokio::test]
async fn result_waits_for_stopped_even_if_central_inventory_changes_during_recovery() {
    let plan = plan_fixture(false);
    let mut fake = Fake::new();
    fake.lose_stop_at = Some(4); // after Stopped verification, before result publication
    let failure = recover(&fake, &plan, || Ok(())).await.err().unwrap();
    assert_eq!(
        reason(&failure),
        "central_stopped_receipt_missing_before_result"
    );
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.0)
            .collect::<Vec<_>>(),
        [Kind::Stopped]
    );
}

#[tokio::test]
async fn unreadable_older_archive_is_reported_and_readable_target_recovers() {
    use std::os::unix::fs::DirBuilderExt;
    let (_temp, layout, binding, limits, archive) = reserved_archive();
    let older = layout
        .archive_dir(binding.slot)
        .join("20000101T000000Z-old");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&older)
        .unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(older.join("journal"))
        .unwrap();
    write_private(
        &older.join("journal/journal.json"),
        br#"{"state":{"format":0}}"#,
    )
    .unwrap();
    let mut skipped = vec![];
    let retained = history::locate(&layout, &binding, limits.clone(), &mut skipped).unwrap();
    assert!(retained.state.attempts.contains_key(&binding.attempt_id));
    assert_eq!(
        skipped,
        [SkippedArchive {
            path: older.clone(),
            reason: "history_unreadable"
        }]
    );
    // Use the exact terminal outbox fixture with the selected journal's seal
    // checks, as in the reused-current recovery test above.
    let mut plan = plan_fixture(false);
    plan.binding = binding.clone();
    let fake = Fake::new();
    let mut report = recover(&fake, &plan, || retained.check()).await.unwrap();
    report.skipped_archives = skipped;
    assert!(report.receipts_verified);
    assert_eq!(report.replayed, [Kind::Stopped, Kind::Result]);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["skipped_archives"][0]["path"], older.to_str().unwrap());
    assert_eq!(json["skipped_archives"][0]["reason"], "history_unreadable");
    drop(retained);
    write_private(&archive.join("journal/journal.json"), b"unreadable target").unwrap();
    let error = history::locate(&layout, &binding, limits, &mut vec![])
        .err()
        .unwrap();
    assert_eq!(
        error.downcast_ref::<Refusal>().unwrap().0,
        "history_unreadable"
    );
}

#[test]
fn unreadable_exact_terminal_custody_refuses_even_with_readable_archive() {
    use std::os::unix::fs::DirBuilderExt;
    let (_temp, layout, binding, limits, _) = reserved_archive();
    let custody = layout.terminal_custody(binding.slot, binding.attempt_id, binding.generation);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&custody)
        .unwrap();
    let error = history::locate(&layout, &binding, limits, &mut vec![])
        .err()
        .unwrap();
    assert_eq!(
        error.downcast_ref::<Refusal>().unwrap().0,
        "history_unreadable"
    );
}

#[test]
fn current_slot_attempt_is_located_and_reports_recovery_in_progress_when_locked() {
    let (_temp, layout, mut binding, limits) = reserved_current();
    let found = history::locate(&layout, &binding, limits.clone(), &mut vec![]).unwrap();
    assert!(found.state.attempts.contains_key(&binding.attempt_id));
    found.check().unwrap();
    drop(found);

    // Locked `current/journal` (live run) still recognizes target attempt as in-progress.
    let live_journal = Journal::open(
        &layout.current(3).join("journal"),
        binding.node_id,
        limits.clone(),
    )
    .unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "recovery_in_progress"
    );
    drop(live_journal);

    // Locked `current` directory (active recovery) also reports recovery_in_progress for target,
    // and still returns archived_attempt_missing for an unrelated absent attempt.
    let live = aq_node_service::session::own_state_root(&layout.current(3)).unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "recovery_in_progress"
    );
    binding.attempt_id = Uuid::new_v4();
    assert_eq!(
        reason(
            &history::locate(&layout, &binding, limits, &mut vec![])
                .err()
                .unwrap()
        ),
        "archived_attempt_missing"
    );
    drop(live);
}

#[tokio::test]
async fn stopped_attempt_held_in_current_reconciles_when_acknowledged_and_blocks_typed_when_fenced()
{
    let (_temp, layout, base_binding, limits) = reserved_current();
    let expected = plan_fixture(false);
    let base = history::locate(&layout, &base_binding, limits.clone(), &mut vec![]).unwrap();
    let state = stopped_state_fixture(false, &base.state, &expected);
    drop(base);

    let held_state = aq_node_service::session::own_state_root(&layout.current(3)).unwrap();
    let retained =
        history::Retained::for_test(layout.current(3), held_state, limits.clone(), state.clone());
    let plan = history::plan_for_slot(&layout, &retained, expected.binding.clone()).unwrap();
    let peer = http::Peer::new(&plan, &[Kind::Result]);
    let server = http::Server::start(&plan, peer, true).await;
    let report = recover(&server.client(), &plan, || Ok(())).await.unwrap();
    assert_eq!(report.replayed, [Kind::Result]);
    assert!(report.receipts_verified && report.compute_released && report.delivery_handoff);
    drop(retained);

    let mut unretained = state;
    let attempt = expected.binding.attempt_id;
    let entry = unretained.attempts.get_mut(&attempt).unwrap();
    let result = entry.result.as_mut().unwrap();
    result.report = None;
    result.receipt = None;
    result.source.pushed = None;
    result.source.receipt = None;
    result.failure = Some(aq_agent_result_local::RecoveryCode::SourceRetentionUnknown);

    let held_state = aq_node_service::session::own_state_root(&layout.current(3)).unwrap();
    let retained = history::Retained::for_test(layout.current(3), held_state, limits, unretained);
    assert_eq!(
        reason(
            &history::plan_for_slot(&layout, &retained, expected.binding.clone())
                .err()
                .unwrap()
        ),
        "source_retention_pending"
    );

    let failures = layout
        .current(3)
        .join(format!("result-source-{attempt}.failures"));
    write_private(
        &failures,
        b"5\nrefused\ngit push failed: retain_ref recovery_blocked",
    )
    .unwrap();
    write_private(
        &layout.slot_held(3),
        format!(
            "result_source_retention_failed: attempt {attempt}: 5 recovery passes used: git push failed: retain_ref recovery_blocked"
        )
        .as_bytes(),
    )
    .unwrap();
    assert_eq!(
        reason(
            &history::plan_for_slot(&layout, &retained, expected.binding.clone())
                .err()
                .unwrap()
        ),
        "source_retention_fenced"
    );

    write_private(
        &failures,
        b"5\ntransient\nsource transfer endpoint returned 503 Service Unavailable",
    )
    .unwrap();
    write_private(
        &layout.slot_held(3),
        format!(
            "result_source_retention_failed: attempt {attempt}: source transfer endpoint returned 503 Service Unavailable"
        )
        .as_bytes(),
    )
    .unwrap();
    assert_eq!(
        reason(
            &history::plan_for_slot(&layout, &retained, expected.binding.clone())
                .err()
                .unwrap()
        ),
        "source_retention_pending"
    );

    std::fs::remove_file(&failures).unwrap();
    write_private(
        &layout.slot_held(3),
        format!("result_source_workspace_missing: attempt {attempt}").as_bytes(),
    )
    .unwrap();
    assert_eq!(
        reason(
            &history::plan_for_slot(&layout, &retained, expected.binding.clone())
                .err()
                .unwrap()
        ),
        "result_source_workspace_missing"
    );

    write_private(
        &layout.slot_held(3),
        format!("copy_back_refused: attempt {attempt}: path /work/x").as_bytes(),
    )
    .unwrap();
    assert_eq!(
        reason(
            &history::plan_for_slot(&layout, &retained, expected.binding.clone())
                .err()
                .unwrap()
        ),
        "local_recovery_held"
    );

    let other_attempt = Uuid::new_v4();
    write_private(
        &layout.slot_held(3),
        format!("copy_back_refused: attempt {other_attempt}: path /work/x").as_bytes(),
    )
    .unwrap();
    assert_eq!(
        reason(
            &history::plan_for_slot(&layout, &retained, expected.binding)
                .err()
                .unwrap()
        ),
        "source_retention_pending"
    );
}

#[tokio::test]
async fn live_slot_stopped_attempt_reconciles_inventory_or_refuses_typed_at_unavailable_boundary() {
    use aq_node_service::session::own_state_root;
    use std::os::unix::fs::DirBuilderExt;

    let (_temp, base_layout, base_binding, limits) = reserved_current();
    // Use multi-slot node layout (node 1, slot 4) matching a live desktop slot.
    let layout = base_layout.for_node(1);
    let slot = 4;

    // Seed an unrelated EMPTY archive (concurrently prunable) and a locked unrelated archive
    // alongside slot 4 `current`.
    let empty_archive = layout.archive_dir(slot).join("20261219T000000Z-empty");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&empty_archive)
        .unwrap();
    write_private(&empty_archive.join("EMPTY"), b"").unwrap();
    let other_archive = layout.archive_dir(slot).join("20261219T000001Z-other");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&other_archive)
        .unwrap();
    let _other_lock = own_state_root(&other_archive).unwrap();

    // Move the valid reserved journal onto slot 4 `current`.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(layout.slot_state(slot))
        .unwrap();
    std::fs::rename(base_layout.current(3), layout.current(slot)).unwrap();
    let mut locate_binding = base_binding.clone();
    locate_binding.slot = slot;

    // 1. Unlocked `current` on slot 4 is located even with a locked unrelated archive.
    let mut skipped = vec![];
    let retained = history::locate(&layout, &locate_binding, limits.clone(), &mut skipped).unwrap();
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].reason, "history_unavailable");
    assert!(
        retained
            .state
            .attempts
            .contains_key(&locate_binding.attempt_id)
    );

    // Reconcile a stopped, acknowledged attempt held in slot 4 `current`.
    let mut expected = plan_fixture(false);
    expected.binding.slot = slot;
    let state = stopped_state_fixture(false, &retained.state, &expected);
    drop(retained);

    let held_state = own_state_root(&layout.current(slot)).unwrap();
    let retained_stopped = history::Retained::for_test(
        layout.current(slot),
        held_state,
        limits.clone(),
        state.clone(),
    );
    let plan =
        history::plan_for_slot(&layout, &retained_stopped, expected.binding.clone()).unwrap();
    let peer = http::Peer::new(&plan, &[Kind::Result]);
    let server = http::Server::start(&plan, peer, true).await;
    let report = recover(&server.client(), &plan, || Ok(())).await.unwrap();
    assert_eq!(report.replayed, [Kind::Result]);
    assert!(report.receipts_verified && report.compute_released && report.delivery_handoff);
    drop(retained_stopped);

    // 2. While `current` is locked by the live slot for this attempt, recovery refuses typed
    // (`recovery_in_progress`) and never falsely asserts quiescent effects, even when
    // `journal.json` is absent while `slot_held` names the attempt.
    let live_lock = own_state_root(&layout.current(slot)).unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &locate_binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "recovery_in_progress"
    );
    let locate_attempt = locate_binding.attempt_id;
    let saved_journal = std::fs::read(layout.current(slot).join("journal/journal.json")).unwrap();
    write_private(
        &layout.slot_held(slot),
        format!("terminal_retention_pending: attempt {locate_attempt}: awaiting confirmation")
            .as_bytes(),
    )
    .unwrap();
    std::fs::remove_file(layout.current(slot).join("journal/journal.json")).unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &locate_binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "recovery_in_progress"
    );

    // 3. Unavailable failure boundary: locked `current` with a locked unrelated archive
    // returns `history_unavailable`, and once the unrelated archive lock clears, locked `current`
    // with no hold naming this attempt returns `archived_attempt_missing` when empty,
    // `history_unreadable` when journal files are corrupt, or `history_unavailable` when the
    // journal directory is inaccessible.
    std::fs::remove_file(layout.slot_held(slot)).unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &locate_binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "history_unavailable"
    );
    drop(_other_lock);
    std::fs::remove_dir_all(&other_archive).unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &locate_binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "archived_attempt_missing"
    );
    write_private(
        &layout.current(slot).join("journal/journal.json"),
        b"corrupt",
    )
    .unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &locate_binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "history_unreadable"
    );
    std::fs::remove_file(layout.current(slot).join("journal/journal.json")).unwrap();
    std::fs::remove_dir(layout.current(slot).join("journal")).unwrap();
    write_private(&layout.current(slot).join("journal"), b"not a directory").unwrap();
    assert_eq!(
        reason(
            &history::locate(&layout, &locate_binding, limits.clone(), &mut vec![])
                .err()
                .unwrap()
        ),
        "history_unavailable"
    );
    drop(live_lock);
    std::fs::remove_file(layout.current(slot).join("journal")).unwrap();

    // 4. Do not falsely assert source retention when `result` has no claim or source progress.
    let mut unclaimed = state;
    let attempt = expected.binding.attempt_id;
    let entry = unclaimed.attempts.get_mut(&attempt).unwrap();
    let res = entry.result.as_mut().unwrap();
    res.claim = None;
    res.stop = None;
    res.report = None;
    res.receipt = None;
    res.source = Default::default();
    res.failure = None;
    let held_state = own_state_root(&layout.current(slot)).unwrap();
    let retained =
        history::Retained::for_test(layout.current(slot), held_state, limits.clone(), unclaimed);
    assert_eq!(
        reason(
            &history::plan_for_slot(&layout, &retained, expected.binding.clone())
                .err()
                .unwrap()
        ),
        "result_evidence_missing"
    );
    drop(retained);

    // 5. Concurrent transition from `current` to `custody` still locates the attempt without
    // returning `history_path_changed` / `unavailable`.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(layout.current(slot).join("journal"))
        .unwrap();
    write_private(
        &layout.current(slot).join("journal/journal.json"),
        &saved_journal,
    )
    .unwrap();
    let custody = layout.terminal_custody(slot, locate_attempt, locate_binding.generation);
    std::fs::rename(layout.current(slot), &custody).unwrap();
    let found = history::locate(&layout, &locate_binding, limits, &mut vec![]).unwrap();
    assert!(found.state.attempts.contains_key(&locate_attempt));
    drop(found);
}

#[test]
fn load_slot_limits_reads_capacity_without_runtime_bundle_allowlist_validation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let allowlist = root.join("allowlist.json");
    let digest = "1111111111111111111111111111111111111111111111111111111111111111";
    write_private(
        &allowlist,
        &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "entries": [{
                "name": "harness-free",
                "version": "1",
                "image_digest": format!("sha256:{digest}"),
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let state_dir = root.join("template-state");
    let git_root = state_dir.join("git");
    std::fs::DirBuilder::new()
        .recursive(true)
        .create(&git_root)
        .unwrap();

    let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/aq-admission-0.1.13/artifacts/control.fixture.json"
    )))
    .unwrap();
    let offer = &fixture["native_offer"]["offered"]["offer"];
    let artifact = &offer["manifest"]["harness"]["adapter"];
    let native_path = root.join("native.json");
    let pinned = |path: &str| serde_json::json!({"artifact": artifact, "path": path});
    let template_digest = format!("sha256:{digest}");
    let executor_json = serde_json::json!({
        "kind": "claude-docker-local-result-local-v1",
        "composite_definition": root.join("composite.json"),
        "settings": {
            "environment": artifact,
            "host": {
                "claude_executable": "/opt/aq/bin/claude",
                "columns": 120,
                "rows": 40,
                "root": root.join("host"),
                "template": template_digest,
                "helper": pinned("/var/lib/aq/aq-session-host"),
                "tmux": pinned("/usr/bin/tmux"),
                "max_workspace_bytes": 268435456,
                "renderer": artifact,
                "docker_local": {
                    "shared_root_fs": true,
                    "socket": root.join("docker.sock"),
                    "templates": [{
                        "digest": template_digest,
                        "image": format!("registry.invalid/aq-template@{template_digest}"),
                    }],
                },
            },
        },
    });
    let negotiation = aq_admission::preparation_v2::Negotiation {
        contract: aq_admission::preparation_v2::contract_artifact().unwrap(),
        features: aq_admission::preparation_v2::required_features(),
    };
    let native_json = serde_json::json!({
        "schema_version": 1,
        "state_dir": state_dir,
        "git_socket": root.join("git.sock"),
        "git_root": git_root,
        "capacity": {
            "slots": 4,
            "memory_bytes": 1024_u64 * 1024 * 1024,
            "cpu_millis": 4000,
            "disk_bytes": 10_u64 * 1024 * 1024 * 1024,
        },
        "runtime": {
            "runtime": artifact,
            "qualification": artifact,
        },
        "adapter": artifact,
        "renderer": artifact,
        "adapter_manifest": root.join("adapter.json"),
        "adapter_manifest_digest": Digest::of(b"adapter"),
        "capabilities": [],
        "features": [],
        "negotiation": negotiation,
        "source_profile": artifact,
        "maximum_preparation_ms": 60000,
        "inventory_definition": root.join("inv.json"),
        "inventory_reference": artifact,
        "inventory_adapter": artifact,
        "inventory_evidence": artifact,
        "harness_qualifications": [artifact],
        "template_allowlist": {
            "path": allowlist,
            "advertise": [{
                "environment": "harness-free@1",
                "estimated_cold_start_ms": 1000,
                "estimated_cold_start_cost": {"currency": "USD", "micros": 10},
            }],
            "opencode": true,
            "antigravity": false,
        },
        "template_harness_qualifications": {
            "opencode": artifact,
        },
        "inventory_ttl_ms": 30000,
        "executor": executor_json,
    });
    write_private(&native_path, &serde_json::to_vec(&native_json).unwrap()).unwrap();

    // Without running-node installed bundle state, full NativeConfig::load refuses harness-free allowlists.
    assert!(NativeConfig::load(&native_path).is_err());
    // Receipt recovery only needs slot capacity bounds and loads them without failing before inventory.
    let limits = load_slot_limits(&native_path).unwrap();
    assert_eq!(limits.slots, 1);
    assert_eq!(limits.memory_bytes, 1024_u64 * 1024 * 1024);
    assert_eq!(limits.cpu_millis, 4000);
    assert_eq!(limits.disk_bytes, 10_u64 * 1024 * 1024 * 1024);
}

/// A subprocess forked by any thread inherits `Retained`'s locked description until it execs;
/// dropping `Retained` must still release the slot state scope (flaky EAGAIN on re-lock).
#[test]
fn dropped_retained_releases_scope_while_a_forked_child_holds_the_description() {
    let (_temp, layout, binding, limits) = reserved_current();
    let retained = history::locate(&layout, &binding, limits, &mut vec![]).unwrap();
    let mut pipe = [0; 2];
    assert_eq!(
        unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        // Only async-signal-safe calls: wait for the parent's verdict, then exit without unlock.
        let mut byte = 0u8;
        unsafe {
            libc::close(pipe[1]);
            libc::read(pipe[0], (&raw mut byte).cast(), 1);
            libc::_exit(0)
        }
    }
    unsafe { libc::close(pipe[0]) };
    drop(retained);
    let relocked = aq_node_service::session::own_state_root(&layout.current(3));
    unsafe { libc::close(pipe[1]) };
    let mut status = 0;
    while unsafe { libc::waitpid(pid, &mut status, 0) } != pid {
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINTR)
        );
    }
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    relocked.expect("dropping Retained must release the inherited state scope lock");
}
