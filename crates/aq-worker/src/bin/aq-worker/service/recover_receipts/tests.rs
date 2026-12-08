use super::*;
use client::{CentralReceipt, ServerRefusal};
use std::sync::Mutex;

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
fn recorded(outbox: &Outbox) -> CentralReceipt {
    CentralReceipt {
        sequence: outbox.sequence,
        digest: outbox.digest.clone(),
        receipt: outbox.receipt.clone(),
    }
}
type RecordedCall = (Kind, Vec<u8>, Vec<(&'static str, String)>);

struct Fake {
    state: Mutex<ServerReceipts>,
    calls: Mutex<Vec<RecordedCall>>,
    fail_result_once: Mutex<bool>,
    inventory_reads: Mutex<usize>,
    lose_stop_at: Option<usize>,
    refusal: Option<ServerRefusal>,
    corrupt_reply: bool,
    release: bool,
    handoff: bool,
}
impl Fake {
    fn new(plan: &Plan) -> Self {
        Self {
            state: Mutex::new(ServerReceipts {
                binding: plan.binding.clone(),
                started_sequence: plan.started_sequence,
                started_request: plan.started_request.clone(),
                started_receipt: plan.started_receipt.clone(),
                receipts: BTreeMap::new(),
                compute_released: false,
                delivery_handoff: false,
            }),
            calls: Mutex::new(vec![]),
            fail_result_once: Mutex::new(false),
            inventory_reads: Mutex::new(0),
            lose_stop_at: None,
            refusal: None,
            corrupt_reply: false,
            release: true,
            handoff: true,
        }
    }
}
#[async_trait::async_trait]
impl ReceiptClient for Fake {
    async fn inventory(&self, _: &Plan) -> Result<ServerReceipts> {
        if let Some(refusal) = self.refusal {
            return Err(refusal.into());
        }
        let mut reads = self.inventory_reads.lock().unwrap();
        *reads += 1;
        let mut state = self.state.lock().unwrap();
        if self.lose_stop_at == Some(*reads) {
            state.receipts.remove(&Kind::Stopped);
        }
        Ok(state.clone())
    }
    async fn replay(&self, _: &Plan, outbox: &Outbox) -> Result<Vec<u8>> {
        self.calls.lock().unwrap().push((
            outbox.kind,
            outbox.bytes.clone(),
            outbox.headers.clone(),
        ));
        let mut fail = self.fail_result_once.lock().unwrap();
        if outbox.kind == Kind::Result && std::mem::take(&mut *fail) {
            return Err(refuse("injected_response_loss"));
        }
        let mut state = self.state.lock().unwrap();
        state.receipts.insert(outbox.kind, recorded(outbox));
        state.compute_released = self.release;
        state.delivery_handoff = outbox.kind == Kind::Result && self.handoff;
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
        let fake = Fake::new(&plan);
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
    let fake = Fake::new(&plan);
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
async fn identities_started_lineage_sequences_and_receipts_fail_closed() {
    let plan = plan_fixture(false);
    for case in 0..11 {
        let fake = Fake::new(&plan);
        let expected = {
            let mut state = fake.state.lock().unwrap();
            match case {
                0 => {
                    state.binding.machine_key.push('x');
                    "central_identity_conflict"
                }
                1 => {
                    state.binding.node_id = Uuid::new_v4();
                    "central_identity_conflict"
                }
                2 => {
                    state.binding.boot_id = Uuid::new_v4();
                    "central_identity_conflict"
                }
                3 => {
                    state.binding.slot += 1;
                    "central_identity_conflict"
                }
                4 => {
                    state.binding.generation += 1;
                    "central_identity_conflict"
                }
                5 => {
                    state.binding.attempt_id = Uuid::new_v4();
                    "central_identity_conflict"
                }
                6 => {
                    state.started_request.push(b' ');
                    "central_started_lineage_conflict"
                }
                7 => {
                    state.started_receipt.push(b' ');
                    "central_started_lineage_conflict"
                }
                8 => {
                    state.started_sequence += 1;
                    "central_started_lineage_conflict"
                }
                9 => {
                    let mut receipt = recorded(&plan.outboxes[0]);
                    receipt.receipt.push(b' ');
                    state.receipts.insert(Kind::Stopped, receipt);
                    "central_receipt_conflict"
                }
                _ => {
                    state
                        .receipts
                        .insert(Kind::Result, recorded(&plan.outboxes[1]));
                    "central_terminal_lineage_conflict"
                }
            }
        };
        assert_eq!(
            reason(&recover(&fake, &plan, || Ok(())).await.err().unwrap()),
            expected
        );
        assert!(fake.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn refuses_changed_local_evidence_changed_replay_receipts_and_unverified_settlement() {
    let plan = plan_fixture(false);
    let fake = Fake::new(&plan);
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
        let mut fake = Fake::new(&plan);
        fake.release = release;
        fake.handoff = handoff;
        fake.corrupt_reply = corrupt;
        assert_eq!(
            reason(&recover(&fake, &plan, || Ok(())).await.err().unwrap()),
            expected
        );
    }
}

#[tokio::test]
async fn server_refusals_have_specific_safe_reasons() {
    let plan = plan_fixture(false);
    for refusal in [
        ServerRefusal::EvidenceMissing,
        ServerRefusal::EvidenceChanged,
        ServerRefusal::EvidenceAmbiguous,
        ServerRefusal::IdentityConflict,
        ServerRefusal::StartedLineageConflict,
        ServerRefusal::ReceiptConflict,
        ServerRefusal::SealMismatch,
        ServerRefusal::OwnerGate,
    ] {
        let mut fake = Fake::new(&plan);
        fake.refusal = Some(refusal);
        assert_eq!(
            reason(&recover(&fake, &plan, || Ok(())).await.err().unwrap()),
            refusal.reason()
        );
        assert!(fake.calls.lock().unwrap().is_empty());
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

fn reserved_archive() -> (
    tempfile::TempDir,
    Layout,
    Binding,
    aq_worker::native::journal::Limits,
    PathBuf,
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
    let archived = layout.archive_current(3, false).unwrap().unwrap();
    (temp, layout, binding, limits, archived)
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
    let _live = aq_node_service::session::lock_state_root(&layout.current(3)).unwrap();
    let original = std::fs::read(archive.join("journal/journal.json")).unwrap();
    let found = history::locate(&layout, &binding, limits).unwrap();
    assert!(found.state.attempts.contains_key(&binding.attempt_id));
    found.check().unwrap();
    // The same core action works when a different attempt occupies current.
    let mut plan = plan_fixture(false);
    plan.binding = binding;
    let fake = Fake::new(&plan);
    recover(&fake, &plan, || found.check()).await.unwrap();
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
            &history::locate(&layout, &binding, limits.clone())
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
            &history::locate(&layout, &binding, limits.clone())
                .err()
                .unwrap()
        ),
        "ambiguous_attempt_history"
    );
    std::fs::remove_dir_all(&duplicate).unwrap();
    let found = history::locate(&layout, &binding, limits.clone()).unwrap();
    assert_eq!(
        reason(&history::plan(&found.state, binding.clone()).err().unwrap()),
        "launch_evidence_missing"
    );
    let mut wrong_boot = binding.clone();
    wrong_boot.boot_id = Uuid::new_v4();
    assert_eq!(
        reason(&history::plan(&found.state, wrong_boot).err().unwrap()),
        "local_identity_conflict"
    );
    write_private(
        &archive.join("journal/journal.json"),
        b"changed sealed evidence",
    )
    .unwrap();
    assert_eq!(reason(&found.check().err().unwrap()), "history_changed");
    drop(found);
    assert_eq!(
        reason(&history::locate(&layout, &binding, limits).err().unwrap()),
        "history_unreadable"
    );
}

#[tokio::test]
async fn enrolled_client_replays_exact_stopped_and_result_bytes_with_saved_git_headers() {
    use axum::{Router, body::Bytes, extract::State, http::HeaderMap, routing::post};
    use std::sync::Arc;
    struct Peer {
        outboxes: Vec<Outbox>,
        received: Mutex<Vec<Kind>>,
    }
    async fn stopped(
        State(peer): State<Arc<Peer>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> impl axum::response::IntoResponse {
        assert_eq!(headers["aq-phase-terminal-api-version"], "1");
        assert_eq!(&body[..], peer.outboxes[0].bytes);
        peer.received.lock().unwrap().push(Kind::Stopped);
        (
            [
                ("aq-phase-terminal-api-version", "1"),
                ("content-type", "application/json"),
            ],
            peer.outboxes[0].receipt.clone(),
        )
    }
    async fn result(State(peer): State<Arc<Peer>>, headers: HeaderMap, body: Bytes) -> Vec<u8> {
        assert_eq!(&body[..], peer.outboxes[1].bytes);
        for (name, value) in &peer.outboxes[1].headers {
            assert_eq!(&headers[*name], value);
        }
        peer.received.lock().unwrap().push(Kind::Result);
        peer.outboxes[1].receipt.clone()
    }
    for refresh in [false, true] {
        let plan = plan_fixture(refresh);
        let peer = Arc::new(Peer {
            outboxes: plan.outboxes.clone(),
            received: Mutex::new(vec![]),
        });
        let app = Router::new()
            .route("/v1/worker/profiled-v2/stopped", post(stopped))
            .route("/v1/worker/profiled/results", post(result))
            .with_state(peer.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let worker = WorkerConfig {
            server_url: format!("http://{}", listener.local_addr().unwrap()),
            node_id: plan.binding.node_id,
            credential: Uuid::new_v4().to_string(),
            cf_client_id: None,
            cf_client_secret: None,
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = client::EnrolledClient(
            aq_worker::native::http::NativeClient::from_config(&worker).unwrap(),
        );
        // Until the inventory contract lands, production refuses without effects.
        assert_eq!(
            reason(&client.inventory(&plan).await.err().unwrap()),
            "server_receipt_inventory_contract_pending"
        );
        assert!(peer.received.lock().unwrap().is_empty());
        for outbox in &plan.outboxes {
            assert_eq!(client.replay(&plan, outbox).await.unwrap(), outbox.receipt);
        }
        assert_eq!(
            *peer.received.lock().unwrap(),
            [Kind::Stopped, Kind::Result]
        );
        server.abort();
    }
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
fn plan_joins_original_started_launch_stop_and_exact_acknowledged_result() {
    use aq_worker::native::journal::launch::NativeHostHistory;
    use serde_json::json;
    for refresh in [false, true] {
        let (_temp, layout, binding, limits, _) = reserved_archive();
        let retained = history::locate(&layout, &binding, limits).unwrap();
        // Plain synthetic historical data for the planner, never written into
        // a live journal or used to construct execution authority.
        let mut state = retained.state.clone();
        let expected = plan_fixture(refresh);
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
        a.result = Some(result_fixture::acknowledged(&expected));
        state.identity.node_id = expected.binding.node_id;
        state.identity.boot_id = expected.binding.boot_id;
        state.attempts.clear();
        state.attempts.insert(expected.binding.attempt_id, a);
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
    let mut fake = Fake::new(&plan);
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
