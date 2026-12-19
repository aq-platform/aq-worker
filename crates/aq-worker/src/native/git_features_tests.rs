use super::*;
use aq_node_git::features::{FeatureEvidence, FeatureReport};
use serde_json::Value;

fn cap(id: &str, version: u32) -> Capability {
    Capability {
        id: Text::new(id).unwrap(),
        version,
    }
}

fn report(lfs: bool, submodule: bool) -> FeatureReport {
    let evidence = |id: &str, supported: bool| FeatureEvidence {
        id: id.into(),
        supported,
        refusal: (!supported).then(|| format!("{id} unavailable")),
    };
    FeatureReport {
        schema_version: 1,
        runtime_fingerprint: "0".repeat(64),
        components: vec![],
        features: vec![
            evidence(LFS_FEATURE, lfs),
            evidence(SUBMODULE_FEATURE, submodule),
        ],
    }
}

fn ids(caps: &[Capability]) -> Vec<&str> {
    caps.iter().map(|c| c.id.as_str()).collect()
}

fn peer() -> Value {
    serde_json::from_str(include_str!(
        "../../tests/fixtures/source-feature-registration.json"
    ))
    .unwrap()
}

fn register(value: &Value) -> Register {
    let TransportDocument::Register(r) = serde_json::from_value(value.clone()).unwrap() else {
        panic!("fixture is a registration");
    };
    r
}

#[test]
fn each_feature_is_advertised_alone_together_or_not_at_all() {
    let configured = [cap("aq.profiled-launch", 1), cap("aq.terminal", 1)];
    for (lfs, submodule, expected) in [
        (false, false, vec!["aq.profiled-launch", "aq.terminal"]),
        (
            true,
            false,
            vec!["aq.profiled-launch", "aq.terminal", "lfs_v1"],
        ),
        (
            false,
            true,
            vec!["aq.profiled-launch", "aq.terminal", "submodule_v1"],
        ),
        (
            true,
            true,
            vec![
                "aq.profiled-launch",
                "aq.terminal",
                "lfs_v1",
                "submodule_v1",
            ],
        ),
    ] {
        let caps = advertised(&configured, &report(lfs, submodule)).unwrap();
        assert_eq!(ids(&caps), expected, "lfs={lfs} submodule={submodule}");
        assert!(caps.iter().all(|c| c.version == 1));
    }
}

#[test]
fn node_git_registers_the_leased_branch_feature() {
    let configured = [cap("aq.profiled-launch", 1), cap(LEASED_BRANCH_FEATURE, 1)];
    let mut proven = report(true, false);
    proven.features.push(FeatureEvidence {
        id: LEASED_BRANCH_FEATURE.into(),
        supported: true,
        refusal: None,
    });
    let caps = advertised(&configured, &proven).unwrap();
    assert_eq!(
        ids(&caps),
        ["aq.profiled-launch", "lfs_v1", "leased_branch_v1"]
    );
    let mut request = register(&peer()["accepted"][0]["request"]);
    request.capabilities = caps;
    validate_register(&request).unwrap();
    // Without node Git it is never claimed, configured or not.
    let caps = advertised(&configured, &report(false, false)).unwrap();
    assert_eq!(ids(&caps), ["aq.profiled-launch"]);
}

#[test]
fn a_configured_claim_never_survives_without_runtime_proof() {
    // A stale native.json (or an older probe) claiming both, on a runtime proving neither.
    let configured = [
        cap("lfs_v1", 1),
        cap("aq.profiled-launch", 1),
        cap("submodule_v1", 7),
    ];
    let caps = advertised(&configured, &report(false, false)).unwrap();
    assert_eq!(ids(&caps), ["aq.profiled-launch"]);
    // Proven support is re-added exactly once at version 1.
    let caps = advertised(&configured, &report(true, false)).unwrap();
    assert_eq!(caps, [cap("aq.profiled-launch", 1), cap("lfs_v1", 1)]);
}

#[test]
fn recorded_server_peer_accepts_and_echoes_source_registrations() {
    let peer = peer();
    for case in peer["accepted"].as_array().unwrap() {
        let request = register(&case["request"]);
        validate_register(&request).unwrap_or_else(|e| panic!("{}: {e:#}", case["case"]));
        // The server echoes the accepted document; the worker correlates it byte-for-byte.
        let echoed = serde_json::to_vec(&case["request"]).unwrap();
        let decoded = decode_register(&echoed).unwrap();
        assert_eq!(
            serde_json::to_value(TransportDocument::Register(decoded)).unwrap(),
            case["request"]
        );
    }
    for case in peer["refused"].as_array().unwrap() {
        let request = register(&case["request"]);
        assert!(validate_register(&request).is_err(), "{}", case["case"]);
        let bytes = serde_json::to_vec(&case["request"]).unwrap();
        assert!(decode_register(&bytes).is_err(), "{}", case["case"]);
    }
}

#[test]
fn legacy_validation_alone_refuses_source_records() {
    // Why registration needs the separate check: the frozen allowlist rejects them.
    let request = register(&peer()["accepted"][0]["request"]);
    assert!(
        TransportDocument::Register(request.clone())
            .validate()
            .is_err()
    );
    let mut ordinary = request;
    ordinary.capabilities = core(&ordinary.capabilities);
    TransportDocument::Register(ordinary).validate().unwrap();
}

#[test]
fn only_version_one_source_records_are_sent() {
    let mut request = register(&peer()["accepted"][1]["request"]);
    request.capabilities.retain(|c| c.id.as_str() != "lfs_v1");
    request.capabilities.push(cap("lfs_v1", 2));
    assert!(validate_register(&request).is_err());
}

#[test]
fn a_non_registration_reply_is_refused() {
    let mut value = peer()["accepted"][0]["request"].clone();
    value["kind"] = "poll".into();
    assert!(decode_register(&serde_json::to_vec(&value).unwrap()).is_err());
}

#[test]
fn primary_only_lfs_keeps_its_requirement_and_is_gated_only_by_asset_support() {
    // The supplemental grant of an LFS-only primary: no siblings at all.
    let plan: aq_node_git::workspaces::Workspaces = serde_json::from_value(serde_json::json!({
        "workspaces": [], "services": [],
        "primary_lfs_v1": {
            "repository_id": "00000000-0000-4000-8000-000000000001", "binding_generation": 3,
            "checkout_head": "a".repeat(40), "manifest_sha256": "b".repeat(64), "manifest_size": 14
        }
    }))
    .unwrap();
    assert!(plan.workspaces.is_empty() && plan.has_resources());
    let required = plan.required_features();
    assert_eq!(required.into_iter().collect::<Vec<_>>(), [LFS_FEATURE]);
    let configured = [cap("aq.profiled-launch", 1)];
    let missing = |r: FeatureReport| {
        let caps = advertised(&configured, &r).unwrap();
        plan.required_features()
            .into_iter()
            .filter(|id| !caps.contains(&cap(id, 1)))
            .collect::<Vec<_>>()
    };
    assert!(
        missing(report(true, false)).is_empty(),
        "mounts are irrelevant"
    );
    assert!(missing(report(true, true)).is_empty());
    assert_eq!(missing(report(false, true)), [LFS_FEATURE]);
    assert_eq!(missing(report(false, false)), [LFS_FEATURE]);
}
