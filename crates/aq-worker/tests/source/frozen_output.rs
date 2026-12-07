use super::*;
use crate::native::result::wire;
use std::os::unix::fs::PermissionsExt;
fn export() -> (tempfile::TempDir, ResultHistory, serde_json::Value, Vec<u8>) {
    let root = tempfile::tempdir().unwrap();
    let mut h = super::super::tests::history();
    let checkpoint = aq_worker_protocol::ObjectId {
        algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
        hex: "b".repeat(40),
    };
    h.source.checkpoint = Some(crate::source::Checkpoint {
        workspace_id: h.scope.workspace.workspace_id,
        workspace_generation: 2,
        source: checkpoint.clone(),
        retention_handle: Uuid::new_v4(),
    });
    let bundle = b"actual finite bundle bytes for file verifier only".to_vec();
    let id = Uuid::new_v4();
    let native = GitManifest {
        format_version: 1,
        repository_id: h.scope.source.repository_id,
        repository_identity: h.scope.source.logical_identity.clone(),
        binding_generation: h.scope.source.binding_generation,
        transfer_id: id,
        object_format: "sha1".into(),
        base: h.scope.source.base.clone(),
        source: checkpoint,
        prerequisites: vec![h.scope.source.base.clone()],
        bundle_size: bundle.len() as u64,
        bundle_sha256: Some(format!("{:x}", Sha256::digest(&bundle))),
        producer_installation_id: Uuid::new_v4(),
        reference_only: false,
        caller_correlation: serde_json::json!({}),
    };
    let dir = root.path().join("artifacts").join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let bytes = serde_json::to_vec_pretty(&native).unwrap();
    for (name, data) in [
        ("manifest.json", bytes.as_slice()),
        ("objects.bundle", bundle.as_slice()),
    ] {
        let p = dir.join(name);
        std::fs::write(&p, data).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    (
        root,
        h,
        serde_json::json!({"artifact_handle":id,"manifest":native}),
        bytes,
    )
}
#[test]
fn result_export_distinguishes_raw_upload_hash_from_native_receipt_hash() {
    let (root, h, value, bytes) = export();
    let actual = verify_export(root.path(), &value, &h).unwrap();
    assert_eq!(
        actual.manifest_digest,
        format!("{:x}", Sha256::digest(&bytes))
    );
    assert_ne!(
        actual.manifest_digest,
        actual.manifest.canonical_digest().unwrap(),
        "pretty raw upload bytes must not be silently relabeled canonical"
    );
    assert_eq!(actual.manifest_bytes, bytes.len() as u64);
}
#[test]
fn result_export_rejects_changed_bundle_before_retention() {
    let (root, h, value, _) = export();
    let first = verify_export(root.path(), &value, &h).unwrap();
    std::fs::write(
        root.path()
            .join("artifacts")
            .join(first.artifact.to_string())
            .join("objects.bundle"),
        vec![b'x'; first.manifest.bundle_size as usize],
    )
    .unwrap();
    assert!(verify_export(root.path(), &value, &h).is_err());
}
#[test]
fn result_export_refuses_symlink_manifest_and_out_of_scope_reply() {
    let (root, h, mut value, _) = export();
    let actual = verify_export(root.path(), &value, &h).unwrap();
    let dir = root
        .path()
        .join("artifacts")
        .join(actual.artifact.to_string());
    let manifest = dir.join("manifest.json");
    std::fs::rename(&manifest, dir.join("retained.json")).unwrap();
    std::os::unix::fs::symlink(dir.join("retained.json"), &manifest).unwrap();
    assert!(verify_export(root.path(), &value, &h).is_err());
    value["manifest"]["repository_id"] = Uuid::new_v4().to_string().into();
    assert!(verify_export(root.path(), &value, &h).is_err());
}

use crate::{config::WorkerConfig, source_transfer::UploadAction};
use aq_worker_protocol::CentralRetentionReceipt;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{post, put},
};
use std::{collections::HashMap, sync::Arc};

struct Peer {
    disk: PathBuf,
    manifest: TransferManifest,
    identity: NodeIdentity,
    begin_operation: Uuid,
    finalize_operation: Uuid,
    receipt: CentralRetentionReceipt,
    unknown: bool,
}

impl Peer {
    fn load(&self) -> TransferStatus {
        serde_json::from_slice(&std::fs::read(self.disk.join("status")).unwrap()).unwrap()
    }

    fn save(&self, status: &TransferStatus) {
        aq_node_service::write_private(
            &self.disk.join("status"),
            &serde_json::to_vec(status).unwrap(),
        )
        .unwrap();
    }

    async fn status(
        State(peer): State<Arc<Self>>,
        headers: HeaderMap,
        Json(request): Json<TransferStatusRequest>,
    ) -> Response {
        assert_eq!(headers["authorization"], "Bearer local-fixture");
        assert_eq!(request.identity, peer.identity);
        assert_eq!(request.transfer_id, peer.manifest.transfer_id);
        if !peer.disk.join("status").exists() {
            return StatusCode::NOT_FOUND.into_response();
        }
        Json(peer.load()).into_response()
    }

    async fn begin(
        State(peer): State<Arc<Self>>,
        headers: HeaderMap,
        Json(request): Json<serde_json::Value>,
    ) -> Response {
        assert_eq!(headers["authorization"], "Bearer local-fixture");
        assert_eq!(request["identity"], serde_json::json!(peer.identity));
        assert_eq!(
            request["operation_id"],
            serde_json::json!(peer.begin_operation)
        );
        assert_eq!(request["manifest"], serde_json::json!(peer.manifest));
        if peer.disk.join("status").exists() {
            return Json(peer.load()).into_response();
        }
        peer.save(&TransferStatus {
            transfer_id: peer.manifest.transfer_id,
            manifest_offset: 0,
            bundle_offset: 0,
            receipt: None,
        });
        StatusCode::BAD_GATEWAY.into_response()
    }

    async fn chunk(
        State(peer): State<Arc<Self>>,
        axum::extract::Path((transfer, file)): axum::extract::Path<(Uuid, String)>,
        Query(fields): Query<HashMap<String, String>>,
        headers: HeaderMap,
        bytes: Bytes,
    ) -> Response {
        assert_eq!(headers["authorization"], "Bearer local-fixture");
        assert_eq!(transfer, peer.manifest.transfer_id);
        let mut status = peer.load();
        let pending = peer.disk.join("first-chunk");
        let digest = format!("{:x}", Sha256::digest(&bytes));
        assert_eq!(
            file,
            if digest == peer.manifest.manifest_digest {
                "manifest"
            } else {
                "bundle"
            }
        );
        assert_eq!(fields["digest"], digest);
        assert_eq!(fields["offset"], "0");
        if status.manifest_offset < peer.manifest.manifest_bytes {
            assert_eq!(digest, peer.manifest.manifest_digest);
            status.manifest_offset = bytes.len() as u64;
            peer.save(&status);
            let operation = &fields["operation_id"];
            aq_node_service::write_private(&pending, operation.as_bytes()).unwrap();
            return StatusCode::BAD_GATEWAY.into_response();
        }
        if digest == peer.manifest.manifest_digest {
            assert_eq!(
                std::fs::read_to_string(&pending).unwrap(),
                fields["operation_id"]
            );
        } else {
            assert_eq!(Some(digest), peer.manifest.bundle_digest);
            status.bundle_offset = bytes.len() as u64;
            peer.save(&status);
        }
        Json(status).into_response()
    }

    async fn finalize(
        State(peer): State<Arc<Self>>,
        headers: HeaderMap,
        Json(request): Json<TransferStatusRequest>,
    ) -> Response {
        if headers["authorization"] != "Bearer local-fixture" {
            return (StatusCode::FORBIDDEN, "source transfer attempt mismatch").into_response();
        }
        let mut status = peer.load();
        assert_eq!(request.identity, peer.identity);
        assert_eq!(request.transfer_id, peer.manifest.transfer_id);
        assert_eq!(status.manifest_offset, peer.manifest.manifest_bytes);
        assert_eq!(status.bundle_offset, peer.manifest.bundle_bytes);
        assert_eq!(request.operation_id, peer.finalize_operation);
        if peer.unknown {
            return Json(status).into_response();
        }
        if status.receipt.is_some() {
            return Json(status).into_response();
        }
        let operation = peer.disk.join("finalize");
        aq_node_service::write_private(&operation, request.operation_id.to_string().as_bytes())
            .unwrap();
        status.receipt = Some(peer.receipt.clone());
        peer.save(&status);
        StatusCode::BAD_GATEWAY.into_response()
    }

    async fn serve(&self, credential: &str) -> (TransferClient, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/v1/execution/sources/begin", post(Self::begin))
            .route("/v1/execution/sources/status", post(Self::status))
            .route("/v1/execution/sources/finalize", post(Self::finalize))
            .route("/v1/execution/sources/{transfer}/{file}", put(Self::chunk))
            .with_state(Arc::new(Self {
                disk: self.disk.clone(),
                manifest: self.manifest.clone(),
                identity: self.identity.clone(),
                begin_operation: self.begin_operation,
                finalize_operation: self.finalize_operation,
                receipt: self.receipt.clone(),
                unknown: self.unknown,
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TransferClient::from_config(
            &WorkerConfig {
                node_id: self.identity.node_id,
                server_url: format!("http://{}", listener.local_addr().unwrap()),
                credential: credential.into(),
                cf_client_id: None,
                cf_client_secret: None,
            },
            1,
        )
        .unwrap();
        (
            client,
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        )
    }
}

fn frozen_history() -> (tempfile::TempDir, ResultHistory, Vec<u8>) {
    let (root, mut h, raw, bytes) = export();
    h.scope.managed_root = root.path().to_owned();
    let export = verify_export(root.path(), &raw, &h).unwrap();
    freeze_operation(&mut h, "export", None, None).unwrap();
    h.source.operations.get_mut("export").unwrap().result = Some(raw);
    h.source.export = Some(export);
    start_upload(&mut h).unwrap();
    (root, h, bytes)
}

fn peer(h: &ResultHistory, disk: PathBuf) -> Peer {
    let manifest = h.source.transfer.as_ref().unwrap();
    let receipt = CentralRetentionReceipt {
        receipt_id: Uuid::new_v4(),
        transfer_id: manifest.transfer_id,
        repository_id: manifest.source.repository_id,
        binding_generation: manifest.source.binding_generation,
        source: manifest.checkpoint.clone(),
        retention_handle: manifest.artifact_id,
        manifest_digest: h
            .source
            .export
            .as_ref()
            .unwrap()
            .manifest
            .canonical_digest()
            .unwrap(),
    };
    assert_ne!(receipt.source, manifest.source.base);
    Peer {
        disk,
        manifest: manifest.clone(),
        identity: h.source.upload.as_ref().unwrap().identity.clone(),
        begin_operation: h.scope.operations.upload_begin,
        finalize_operation: h.scope.operations.upload_finalize,
        receipt,
        unknown: false,
    }
}

#[tokio::test]
async fn frozen_output_replays_lost_chunk_and_finalization_across_peer_restart() {
    let (root, mut h, bytes) = frozen_history();
    let manifest = h.source.transfer.clone().unwrap();
    let disk = tempfile::tempdir().unwrap();
    let mut peer = peer(&h, disk.path().to_owned());
    let upload = h.source.upload.as_mut().unwrap();
    upload.begun = true;
    let node = upload.identity.node_id;
    peer.save(&TransferStatus {
        transfer_id: manifest.transfer_id,
        manifest_offset: 0,
        bundle_offset: 0,
        receipt: None,
    });
    let (client, server) = peer.serve("local-fixture").await;
    let proposed = steps::propose_upload(upload, &manifest, Some(root.path()), node).unwrap();
    assert!(upload.pending.is_none());
    *upload = serde_json::from_slice(&serde_json::to_vec(&proposed.state).unwrap()).unwrap();
    assert!(proposed.action.execute(&client).await.is_err());
    assert_eq!(peer.load().manifest_offset, manifest.manifest_bytes);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    // Restart from the same staged state. Inspecting durable progress alone
    // leaves the pending request in place until its exact acknowledgment.
    let (client, server) = peer.serve("local-fixture").await;
    assert!(inspect_frozen_upload(&client, &h).await.unwrap().is_none());
    assert!(h.source.upload.as_ref().unwrap().pending.is_some());
    let staged = peer.load();
    let mut unexpected = staged.clone();
    unexpected.manifest_offset -= 1;
    peer.save(&unexpected);
    assert!(
        format!(
            "{:#}",
            inspect_frozen_upload(&client, &h).await.unwrap_err()
        )
        .contains("offsets conflict")
    );
    peer.save(&staged);
    for _ in 0..2 {
        let upload = h.source.upload.as_ref().unwrap();
        let plan = steps::propose_upload(upload, &manifest, Some(root.path()), node).unwrap();
        let status = plan.action.execute(&client).await.unwrap();
        let UploadAcknowledgment::Progress(next) =
            steps::acknowledge_upload(&plan.state, &manifest, (&plan.action, status), node)
                .unwrap()
        else {
            panic!("progress only")
        };
        h.source.upload = Some(next);
    }
    let upload = h.source.upload.as_ref().unwrap();
    let plan = steps::propose_upload(upload, &manifest, Some(root.path()), node).unwrap();
    let UploadAction::Finalize(request) = &plan.action else {
        panic!("frozen finalize")
    };
    assert_eq!(request.operation_id, h.scope.operations.upload_finalize);
    assert!(plan.action.execute(&client).await.is_err());
    assert_eq!(
        std::fs::read_to_string(disk.path().join("finalize")).unwrap(),
        request.operation_id.to_string()
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let (client, server) = peer.serve("local-fixture").await;
    let result = inspect_frozen_upload(&client, &h).await.unwrap().unwrap();
    let UploadAcknowledgment::RetentionClaim(confirmed) =
        steps::acknowledge_upload(upload, &manifest, (&plan.action, result), node).unwrap()
    else {
        panic!("durable receipt")
    };
    assert_eq!(confirmed, peer.receipt);
    let mut conflicting = peer.load();
    conflicting.receipt.as_mut().unwrap().binding_generation += 1;
    peer.save(&conflicting);
    assert!(inspect_frozen_upload(&client, &h).await.is_err());
    conflicting.receipt = Some(peer.receipt.clone());
    conflicting.receipt.as_mut().unwrap().source = manifest.source.base.clone();
    peer.save(&conflicting);
    assert!(
        format!(
            "{:#}",
            inspect_frozen_upload(&client, &h).await.unwrap_err()
        )
        .contains("binding mismatch")
    );
    conflicting.transfer_id = Uuid::new_v4();
    conflicting.receipt = None;
    peer.save(&conflicting);
    assert!(inspect_frozen_upload(&client, &h).await.is_err());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    conflicting.transfer_id = manifest.transfer_id;
    peer.save(&conflicting);
    peer.unknown = true;
    let (client, server) = peer.serve("local-fixture").await;
    assert!(inspect_frozen_upload(&client, &h).await.unwrap().is_none());
    assert!(
        format!("{:#}", plan.action.execute(&client).await.unwrap_err())
            .contains("retention remains unconfirmed")
    );
    assert!(h.source.receipt.is_none());
    assert_eq!(
        std::fs::read(
            root.path()
                .join("artifacts")
                .join(manifest.artifact_id.to_string())
                .join("manifest.json")
        )
        .unwrap(),
        bytes
    );
    server.abort();
}

#[tokio::test]
async fn missing_server_transfer_begins_exact_output_under_original_stopped_binding() {
    let (root, mut h, _) = frozen_history();
    let disk = tempfile::tempdir().unwrap();
    let manifest = h.source.transfer.clone().unwrap();
    let launch = &h.scope.binding.launch;
    let aq_session_protocol::SessionIdentity::Remote { session_id, .. } = launch.session else {
        panic!("original remote binding")
    };
    assert_eq!(manifest.transfer_id, h.scope.operations.transfer);
    assert_eq!(manifest.role, SourceRole::Checkpoint);
    assert_eq!(manifest.attempt.attempt_id, launch.attempt_id);
    assert_eq!(manifest.attempt.session_id, session_id);
    assert_eq!(manifest.attempt.generation, launch.assignment_generation);
    assert_eq!(
        manifest.resolved_spec_digest,
        launch.execution_spec_digest.as_str()
    );
    assert_eq!(manifest.source, h.scope.source);
    assert_eq!(
        manifest.checkpoint,
        h.source.checkpoint.as_ref().unwrap().source
    );
    assert_ne!(manifest.checkpoint, manifest.source.base);

    let original = wire::Submission::new(
        h.scope.binding.clone(),
        wire::SubmissionInput {
            schema_version: 1,
            conclusion: wire::Conclusion::new("Original stopped result").unwrap(),
        },
    )
    .unwrap();
    let bytes = wire::encode(&original).unwrap();
    h.claim = Some(ClaimRecord {
        bytes: bytes.clone(),
        bytes_digest: Digest::of(&bytes),
        submission_digest: original.digest().unwrap(),
        recorded_revision: 4,
    });
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("output"), b"stopped output").unwrap();

    let peer = peer(&h, disk.path().to_owned());
    let (client, server) = peer.serve("local-fixture").await;
    verify_upload_replay(&client, &h).await.unwrap();
    let upload = h.source.upload.as_ref().unwrap();
    let node = upload.identity.node_id;
    let plan = steps::propose_upload(upload, &manifest, Some(root.path()), node).unwrap();
    let journal = root.path().join("retained-history");
    aq_node_service::write_private(&journal, &serde_json::to_vec(&h).unwrap()).unwrap();
    assert!(plan.action.execute(&client).await.is_err());
    assert_eq!(peer.load().transfer_id, manifest.transfer_id);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let mut h: ResultHistory = serde_json::from_slice(&std::fs::read(journal).unwrap()).unwrap();
    let (client, server) = peer.serve("local-fixture").await;
    verify_upload_replay(&client, &h).await.unwrap();
    for expected_loss in [false, true, false, false] {
        let plan = steps::propose_upload(
            h.source.upload.as_ref().unwrap(),
            &manifest,
            Some(root.path()),
            node,
        )
        .unwrap();
        h.source.upload = Some(plan.state.clone());
        match plan.action.execute(&client).await {
            Err(error) if expected_loss => {
                assert_eq!(
                    error.downcast_ref::<TransferHttpError>().unwrap().status,
                    StatusCode::BAD_GATEWAY
                );
            }
            response => {
                assert!(!expected_loss);
                let UploadAcknowledgment::Progress(next) = steps::acknowledge_upload(
                    &plan.state,
                    &manifest,
                    (&plan.action, response.unwrap()),
                    node,
                )
                .unwrap() else {
                    panic!("upload progress only")
                };
                h.source.upload = Some(next);
            }
        }
    }
    let upload = h.source.upload.as_ref().unwrap();
    assert!(upload.is_complete(&manifest));
    let plan = steps::propose_upload(upload, &manifest, None, node).unwrap();
    assert!(plan.action.execute(&client).await.is_err());
    let status = inspect_frozen_upload(&client, &h).await.unwrap().unwrap();
    assert_eq!(status.receipt.unwrap(), peer.receipt);
    assert_eq!(h.source.transfer.unwrap(), manifest);
    assert_eq!(h.claim.unwrap().bytes, bytes);
    assert_eq!(
        std::fs::read(workspace.join("output")).unwrap(),
        b"stopped output"
    );
    server.abort();
}

#[tokio::test]
async fn import_pending_finalizes_original_transfer_without_resending_output() {
    let (root, mut h, _) = frozen_history();
    let disk = tempfile::tempdir().unwrap();
    let peer = peer(&h, disk.path().to_owned());
    let manifest = &peer.manifest;
    let upload = h.source.upload.as_mut().unwrap();
    upload.begun = true;
    upload.manifest_offset = manifest.manifest_bytes;
    upload.bundle_offset = manifest.bundle_bytes;
    peer.save(&TransferStatus {
        transfer_id: manifest.transfer_id,
        manifest_offset: manifest.manifest_bytes,
        bundle_offset: manifest.bundle_bytes,
        receipt: None,
    });
    // Central finalize can finish from the fully staged bytes even if the local
    // export files are unavailable. The stopped checkout itself stays pinned.
    std::fs::remove_dir_all(root.path().join("artifacts")).unwrap();
    let upload = h.source.upload.as_ref().unwrap();
    let node = upload.identity.node_id;
    let plan = steps::propose_upload(upload, manifest, Some(root.path()), node).unwrap();
    assert!(matches!(plan.action, UploadAction::Finalize(_)));

    let (client, server) = peer.serve("replacement-attempt-fixture").await;
    let error = plan.action.execute(&client).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<TransferHttpError>().unwrap().status,
        StatusCode::FORBIDDEN
    );
    assert!(peer.load().receipt.is_none());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let (client, server) = peer.serve("local-fixture").await;
    verify_upload_replay(&client, &h).await.unwrap();
    assert!(plan.action.execute(&client).await.is_err());
    assert_eq!(peer.load().receipt.as_ref(), Some(&peer.receipt));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let (client, server) = peer.serve("local-fixture").await;
    let status = plan.action.execute(&client).await.unwrap();
    let UploadAcknowledgment::RetentionClaim(receipt) =
        steps::acknowledge_upload(upload, manifest, (&plan.action, status), node).unwrap()
    else {
        panic!("exact output receipt")
    };
    steps::validate_retention_claim(
        &receipt,
        manifest,
        &h.source.export.as_ref().unwrap().manifest,
        (&h.scope.source, &manifest.checkpoint),
    )
    .unwrap();
    assert_eq!(receipt, peer.receipt);
    assert!(!disk.path().join("first-chunk").exists());
    server.abort();
}
