//! Compatibility review only: the parent task owns the HTTP/journal integration.
use aq_admission::{ArtifactRef, Digest, LaunchBinding, control::LaunchOwner};
use aq_session_protocol::Validate;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

const FIXTURES: &[u8] =
    include_bytes!("../../../../protocol/pinned/terminal-retention/v1/fixtures.json");

fn roundtrip<T: DeserializeOwned + Serialize>(value: &Value) -> T {
    let typed: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(&typed).unwrap(), *value);
    typed
}

#[test]
fn terminal_retention_published_pin_and_request_types() {
    let pin: Value = serde_json::from_slice(include_bytes!(
        "../../../../protocol/pinned/terminal-retention/source.json"
    ))
    .unwrap();
    assert_eq!(pin["commit"], "83dea05e5bc1c0174b4b01214b7cd457bec0d1b1");
    for (name, bytes) in [
        ("v1/fixtures.json", FIXTURES),
        (
            "v1/README.md",
            include_bytes!("../../../../protocol/pinned/terminal-retention/v1/README.md")
                .as_slice(),
        ),
    ] {
        assert_eq!(pin["sha256"][name], format!("{:x}", Sha256::digest(bytes)));
    }
    let fixtures: Value = serde_json::from_slice(FIXTURES).unwrap();
    for name in [
        "request",
        "request_mismatch",
        "request_quarantined",
        "request_retained",
    ] {
        let request = &fixtures[name];
        assert_eq!(request["schema_version"], 1);
        assert!(serde_json::to_vec(request).unwrap().len() <= 8192);
        let binding: LaunchBinding = roundtrip(&request["binding"]);
        binding.validate().unwrap();
        let owner: LaunchOwner = roundtrip(&request["owner"]);
        assert!(!owner.reservation_id.is_nil());
        assert!(!owner.guardian_id.is_nil());
        assert!(!owner.launch_id.is_nil());
        roundtrip::<Uuid>(&request["operation_id"]);
        roundtrip::<Uuid>(&request["grant_id"]);
        let stop: ArtifactRef = roundtrip(&request["stopped_receipt"]);
        assert_eq!(
            stop.id.as_str(),
            format!("aq.native-stopped/{}", binding.attempt_id)
        );
        assert_eq!(stop.version.as_str(), "1");
        match request["retention"]["kind"].as_str().unwrap() {
            "source_export" => {
                roundtrip::<Uuid>(&request["retention"]["artifact_id"]);
                roundtrip::<Digest>(&request["retention"]["manifest_digest"]);
            }
            "retained" => {
                roundtrip::<ArtifactRef>(&request["retention"]["receipt"]);
            }
            "quarantined_sandbox" => {}
            other => panic!("unexpected retention kind: {other}"),
        }
    }
}

#[test]
fn terminal_retention_receipt_correlates_without_execution_authority() {
    let fixtures: Value = serde_json::from_slice(FIXTURES).unwrap();
    let request = &fixtures["request"];
    let reply = &fixtures["confirmed"];
    assert_eq!(reply["outcome"], "confirmed");
    let receipt = &reply["receipt"];
    let mut canonical = request.clone();
    canonical.sort_all_objects();
    let digest = Digest::of(&serde_json::to_vec(&canonical).unwrap());
    assert_eq!(receipt["request_digest"], json!(digest));
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["disposition"], "terminal_retention_confirmed");
    for field in ["operation_id", "owner", "grant_id", "stopped_receipt"] {
        assert_eq!(receipt[field], request[field]);
    }
    assert_eq!(receipt["attempt_id"], request["binding"]["attempt_id"]);
    assert_eq!(receipt["node_id"], request["binding"]["session"]["node_id"]);
    roundtrip::<Uuid>(&receipt["task_id"]);
    assert_eq!(receipt["retention_identity"], request["retention"]);
    let retention: ArtifactRef = roundtrip(&receipt["retention"]);
    assert_eq!(
        retention.id.as_str(),
        format!(
            "aq.source-export/{}",
            request["retention"]["artifact_id"].as_str().unwrap()
        )
    );
    assert_eq!(retention.version.as_str(), "1");
    assert!(receipt["recorded_at_ms"].as_u64().unwrap() > 0);
    // This is an independent response contract, never a ControlReply/live grant.
    assert!(aq_admission::control::decode_reply(&serde_json::to_vec(reply).unwrap()).is_err());
    let mut changed = request.clone();
    changed["retention"]["checkpoint"] = json!("0".repeat(40));
    changed.sort_all_objects();
    assert_ne!(Digest::of(&serde_json::to_vec(&changed).unwrap()), digest);
}

#[test]
fn terminal_retention_refusal_fixtures_preserve_actionable_identity() {
    let fixtures: Value = serde_json::from_slice(FIXTURES).unwrap();
    for (code, request_name) in [
        ("unknown_attempt", "request"),
        ("stop_not_recorded", "request"),
        ("retention_unknown", "request_retained"),
        ("retention_identity_mismatch", "request_mismatch"),
        ("retention_quarantined", "request_quarantined"),
        ("operation_conflict", "request"),
    ] {
        let reply = &fixtures[code];
        assert_eq!(reply["outcome"], "refused");
        let refusal = &reply["refusal"];
        assert_eq!(refusal["schema_version"], 1);
        assert_eq!(refusal["code"], code);
        assert_eq!(
            refusal["operation_id"],
            fixtures[request_name]["operation_id"]
        );
        assert_eq!(
            refusal["attempt_id"],
            fixtures[request_name]["binding"]["attempt_id"]
        );
        let action = refusal["action"].as_str().unwrap();
        assert!(!action.is_empty());
        if code == "operation_conflict" {
            assert!(action.contains("original request bytes"));
        } else {
            assert!(action.contains("keep"));
        }
    }
}
