use super::super::super::restored as validation;
use super::*;
use aq_admission::result_record;
use aq_phase_terminal_protocol::{self as frozen, refresh_v1 as refresh};

fn evidence(plan: &Plan, receipt: &[u8]) -> Value {
    json!({
        "request_digest": plan.outboxes[0].digest,
        "ack_digest": Digest::of(receipt),
        "ack_body_b64": STANDARD.encode(receipt),
    })
}

#[tokio::test]
async fn inventory_matches_the_servers_terminal_profile_fixtures() {
    // Sorted compact JSON {"stopped": ...} from aq-server's receipt inventory
    // comparison using the frozen and refresh-v1 fixture request/receipt pairs.
    for (refresh, digest) in [
        (
            false,
            "f62a52e0afc582cd937a93053933b6c9b5150d8315b9c62376e882bc97cb9465",
        ),
        (
            true,
            "7545b2e10bbe3ad975c1c26d5856b88cd73c384fa62da8fc0bfaebd159f4f512",
        ),
    ] {
        let plan = plan_fixture(refresh);
        let peer = Peer::new(&plan, &[Kind::Result]);
        let proof = evidence(&plan, &plan.outboxes[0].receipt);
        let mut fixture = json!({"stopped": proof});
        fixture.sort_all_objects();
        assert_eq!(server_digest(&fixture), digest);
        peer.reply.lock().unwrap()["items"][0]["stopped"] = proof;
        let server = Server::start(&plan, peer, true).await;
        let report = recover(&server.client(), &plan, || Ok(())).await.unwrap();
        assert_eq!(report.replayed, [Kind::Result]);
    }
}

fn regenerated(plan: &Plan, missing: &[Kind], refresh: bool) -> Peer {
    let mut peer = Peer::new(plan, missing);
    let stop = &mut peer.outboxes[0];
    macro_rules! record {
        ($profile:ident) => {{
            let mut receipt: $profile::StoppedReceipt =
                serde_json::from_slice(&stop.receipt).unwrap();
            receipt.original.recorded_at_ms += 30000;
            receipt.original.authority_revision_at_record += 1;
            stop.receipt = serde_json::to_vec(&receipt).unwrap();
            receipt.original.artifact().unwrap()
        }};
    }
    let reference = if refresh {
        record!(refresh)
    } else {
        record!(frozen)
    };
    let proof = evidence(plan, &stop.receipt);
    if !missing.contains(&Kind::Stopped) {
        peer.reply.lock().unwrap()["items"][0]["stopped"] = proof.clone();
    }
    peer.stopped_evidence = Some(proof);
    let result = &mut peer.outboxes[1];
    let mut receipt: result_record::Receipt = serde_json::from_slice(&result.receipt).unwrap();
    receipt.recorded_at_ms += 30001;
    receipt.stopped_receipt = reference;
    result.receipt = serde_json::to_vec(&receipt).unwrap();
    peer
}

#[tokio::test]
async fn regenerated_record_metadata_requires_exact_requests_and_verified_stopped_reference() {
    for refresh in [false, true] {
        for missing in [&[Kind::Result][..], &[Kind::Stopped, Kind::Result]] {
            let plan = plan_fixture(refresh);
            let peer = regenerated(&plan, missing, refresh);
            let server = Server::start(&plan, peer, true).await;
            let report = recover(&server.client(), &plan, || Ok(())).await.unwrap();
            assert_eq!(report.replayed, missing);
            assert!(report.receipts_verified && report.compute_released && report.delivery_handoff);
            let retry = recover(&server.client(), &plan, || Ok(())).await.unwrap();
            assert!(retry.replayed.is_empty());
            assert_eq!(*server.peer.replayed.lock().unwrap(), missing);
        }
    }
}

#[tokio::test]
async fn retry_after_prior_worker_detected_different_recording_sends_only_the_result() {
    let plan = plan_fixture(true);
    let mut peer = regenerated(&plan, &[Kind::Stopped, Kind::Result], true);
    let evidence = peer.stopped_evidence.take().unwrap();
    let server = Server::start(&plan, peer, true).await;
    let error = recover(&server.client(), &plan, || Ok(()))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "replayed_receipt_conflict");
    assert_eq!(*server.peer.replayed.lock().unwrap(), [Kind::Stopped]);
    server.peer.reply.lock().unwrap()["items"][0]["stopped"] = evidence;
    let report = recover(&server.client(), &plan, || Ok(())).await.unwrap();
    assert_eq!(report.replayed, [Kind::Result]);
    assert!(report.receipts_verified && report.delivery_handoff);
    assert_eq!(
        *server.peer.replayed.lock().unwrap(),
        [Kind::Stopped, Kind::Result]
    );
}

#[tokio::test]
async fn missing_or_unrelated_proof_cannot_authorize_rebinding() {
    let plan = plan_fixture(false);
    for case in [
        "missing",
        "ack",
        "request",
        "invalid",
        "wrong_operation",
        "reordered",
    ] {
        let peer = regenerated(&plan, &[Kind::Result], false);
        let mut proof = peer.stopped_evidence.clone().unwrap();
        match case {
            "missing" => proof["ack_body_b64"] = Value::Null,
            "ack" => proof["ack_digest"] = json!(Digest::of(b"another")),
            "request" => proof["request_digest"] = json!(Digest::of(b"another")),
            "invalid" => proof = evidence(&plan, b"unrelated"),
            "wrong_operation" | "reordered" => {
                let mut receipt: frozen::StoppedReceipt =
                    serde_json::from_slice(&peer.outboxes[0].receipt).unwrap();
                if case == "wrong_operation" {
                    receipt.original.operation_id = Uuid::new_v4();
                }
                let bytes = if case == "reordered" {
                    serde_json::to_vec_pretty(&receipt).unwrap()
                } else {
                    serde_json::to_vec(&receipt).unwrap()
                };
                proof = evidence(&plan, &bytes);
            }
            _ => unreachable!(),
        }
        peer.reply.lock().unwrap()["items"][0]["stopped"] = proof;
        let server = Server::start(&plan, peer, true).await;
        let error = recover(&server.client(), &plan, || Ok(()))
            .await
            .unwrap_err();
        assert_eq!(reason(&error), "central_terminal_lineage_conflict");
        assert!(server.peer.replayed.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn conflicting_stop_readback_prevents_report_publication() {
    let plan = plan_fixture(false);
    let mut peer = regenerated(&plan, &[Kind::Stopped, Kind::Result], false);
    peer.stopped_evidence = Some(evidence(&plan, &plan.outboxes[0].receipt));
    let server = Server::start(&plan, peer, true).await;
    let error = recover(&server.client(), &plan, || Ok(()))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "replayed_receipt_conflict");
    assert_eq!(*server.peer.replayed.lock().unwrap(), [Kind::Stopped]);
}

#[test]
fn generated_fields_do_not_authorize_new_outcomes_foreign_stop_or_other_operations() {
    let plan = plan_fixture(true);
    let peer = regenerated(&plan, &[Kind::Result], true);
    let verified = VerifiedStop::new(&plan, peer.outboxes[0].receipt.clone()).unwrap();
    let outbox = &plan.outboxes[1];
    for case in ["outcome", "stop", "operation", "report", "zero"] {
        let mut receipt: result_record::Receipt =
            serde_json::from_slice(&peer.outboxes[1].receipt).unwrap();
        match case {
            "outcome" => receipt.expected_outcome.digest = Digest::of(b"false outcome"),
            "stop" => receipt.stopped_receipt.digest = Digest::of(b"other stop"),
            "operation" => receipt.operation_id = Uuid::new_v4(),
            "report" => receipt.report_id = Uuid::new_v4(),
            "zero" => receipt.recorded_at_ms = 0,
            _ => unreachable!(),
        }
        let bytes = serde_json::to_vec(&receipt).unwrap();
        assert!(validation::verify(outbox, &bytes, Some(&verified)).is_err());
    }
}

#[test]
fn central_stop_cannot_disappear_or_change_during_recovery() {
    let plan = plan_fixture(true);
    let peer = regenerated(&plan, &[Kind::Result], true);
    let mut pinned = Some(VerifiedStop::new(&plan, peer.outboxes[0].receipt.clone()).unwrap());
    let other = Some(VerifiedStop::new(&plan, plan.outboxes[0].receipt.clone()).unwrap());
    assert!(validation::observe(&mut pinned, None).is_err());
    assert!(validation::observe(&mut pinned, other).is_err());
}
