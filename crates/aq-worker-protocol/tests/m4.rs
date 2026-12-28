use aq_worker_protocol::*;
#[test]
fn frozen_bindings_are_strict_and_part_of_spec_digest() {
    let mut spec:ExecutionSpec=serde_json::from_value(serde_json::json!({"project_id":"11111111-1111-4111-8111-111111111111","harness":"deterministic-agent-v1","resolved_spec_digest":"","fixture_output":"","resources":{"slots":1,"cpu_millis":0,"memory_bytes":0,"disk_bytes":0},"required_capabilities":[]})).unwrap();
    let old = spec.clone().seal();
    assert!(
        !serde_json::to_value(&old)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("bindings")
    );
    spec.required_capabilities
        .push(GRAPH_ACCESS_CAPABILITY.into());
    spec.bindings = Some(ExecutionBindings {
        source: None,
        graph: Some(GraphBinding {
            workspace_id: uuid::Uuid::from_u128(1),
            profile_id: "coding".into(),
            profile_revision: "1".into(),
            profile_digest: "a".repeat(64),
            context_digest: "b".repeat(64),
        }),
    });
    let mut frozen = spec.seal();
    frozen.validate().unwrap();
    assert_ne!(old.resolved_spec_digest, frozen.resolved_spec_digest);
    frozen
        .bindings
        .as_mut()
        .unwrap()
        .graph
        .as_mut()
        .unwrap()
        .context_digest = "c".repeat(64);
    assert!(frozen.validate().is_err());
    assert!(serde_json::from_value::<SourceBinding>(serde_json::json!({"repository_id":"11111111-1111-4111-8111-111111111111","binding_generation":1,"logical_identity":"test","base":{"algorithm":"sha1","hex":"a".repeat(40)},"credentials":"secret"})).is_err());
}
#[test]
fn source_and_raw_chunk_bounds_are_validated() {
    let mut oid = ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex: "a".repeat(40),
    };
    oid.validate().unwrap();
    oid.hex = "A".repeat(40);
    assert!(oid.validate().is_err());
    let mut request = TransferChunkRequest {
        identity: NodeIdentity {
            node_id: uuid::Uuid::from_u128(1),
            boot_id: uuid::Uuid::from_u128(2),
        },
        operation_id: uuid::Uuid::from_u128(3),
        transfer_id: uuid::Uuid::from_u128(4),
        file: TransferFile::Bundle,
        offset: 0,
        length: MAX_CHUNK_BYTES as u32,
        digest: "a".repeat(64),
    };
    request.validate().unwrap();
    request.length += 1;
    assert!(request.validate().is_err());
}

#[cfg(feature = "native-git-author")]
#[test]
fn central_claim_binds_both_distinct_transport_and_artifact_and_canonical_manifest() {
    use aq_worker_protocol::retained_git::{GitManifest, validate_retention_claim};
    use uuid::Uuid;
    let binding = SourceBinding {
        repository_id: Uuid::new_v4(),
        binding_generation: 1,
        logical_identity: "synthetic-parking-source".into(),
        base: ObjectId {
            algorithm: ObjectAlgorithm::Sha1,
            hex: "a".repeat(40),
        },
    };
    let native = GitManifest {
        format_version: 1,
        repository_id: binding.repository_id,
        repository_identity: binding.logical_identity.clone(),
        binding_generation: 1,
        transfer_id: Uuid::new_v4(),
        object_format: "sha1".into(),
        base: binding.base.clone(),
        source: ObjectId {
            algorithm: ObjectAlgorithm::Sha1,
            hex: "b".repeat(40),
        },
        prerequisites: vec![],
        bundle_size: 0,
        bundle_sha256: None,
        producer_installation_id: Uuid::new_v4(),
        reference_only: true,
        caller_correlation: serde_json::Value::Null,
    };
    let manifest = TransferManifest {
        transfer_id: Uuid::new_v4(),
        role: SourceRole::Checkpoint,
        checkpoint: native.source.clone(),
        attempt: AttemptRef {
            attempt_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            generation: 1,
        },
        resolved_spec_digest: "c".repeat(64),
        source: binding,
        artifact_id: native.transfer_id,
        manifest_digest: "d".repeat(64),
        bundle_digest: None,
        manifest_bytes: 3,
        bundle_bytes: 0,
    };
    let receipt = CentralRetentionReceipt {
        receipt_id: Uuid::new_v4(),
        transfer_id: manifest.transfer_id,
        repository_id: manifest.source.repository_id,
        binding_generation: 1,
        source: native.source.clone(),
        retention_handle: native.transfer_id,
        manifest_digest: native.canonical_digest().unwrap(),
    };
    assert_ne!(receipt.transfer_id, receipt.retention_handle);
    validate_retention_claim(
        &receipt,
        &manifest,
        &native,
        (&manifest.source, &native.source),
    )
    .unwrap();
    for mismatch in ["transfer", "artifact", "digest", "source"] {
        let mut changed = receipt.clone();
        match mismatch {
            "transfer" => changed.transfer_id = native.transfer_id,
            "artifact" => changed.retention_handle = manifest.transfer_id,
            "digest" => changed.manifest_digest = manifest.manifest_digest.clone(),
            _ => changed.source = manifest.source.base.clone(),
        }
        assert!(
            validate_retention_claim(
                &changed,
                &manifest,
                &native,
                (&manifest.source, &native.source),
            )
            .is_err(),
            "accepted changed {mismatch}"
        );
    }
}
