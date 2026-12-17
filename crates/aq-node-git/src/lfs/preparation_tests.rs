use super::*;
use crate::test_support::{Central, config, git, remote};
use crate::workspaces::{LfsEntry, LfsManifest, LfsSource, SourceIdentity, Workspaces};
use axum::{
    Json, Router,
    extract::Path as UrlPath,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// Executable peer examples for the native authenticated source extension.
#[test]
fn native_source_exchange_hydrates_reauthorizes_and_reserves_before_transfer() {
    let Ok(runtime_path) = std::env::var("AQ_TEST_GIT_RUNTIME") else {
        return;
    };
    let plan = Arc::new(Mutex::new(Workspaces::default()));
    let inventory = Arc::new(Mutex::new(Vec::<u8>::new()));
    let payload: Vec<u8> = (0..=255).cycle().take(1048576).collect();
    let transfers = Arc::new(AtomicUsize::new(0));
    let revoked = Arc::new(AtomicBool::new(false));
    let bad_manifest = Arc::new(AtomicBool::new(false));
    let write_bytes = Arc::new(Mutex::new(
        std::collections::BTreeMap::<String, Vec<u8>>::new(),
    ));
    let write_receipt_bad = Arc::new(AtomicBool::new(false));
    let write_object = write_bytes.clone();
    let receipt_bad = write_receipt_bad.clone();
    let p = plan.clone();
    let (i, data, n, r, bad) = (
        inventory.clone(),
        payload.clone(),
        transfers.clone(),
        revoked.clone(),
        bad_manifest.clone(),
    );
    let router = Router::new()
        .route("/v1/git/grants/{id}/workspaces", get(move |headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer node-secret");
            Json(p.lock().unwrap().clone())
        }))
        .route("/v1/worker/profiled/source/{id}/lfs/{member}", post(move |UrlPath((_id, member)): UrlPath<(Uuid,String)>, headers:HeaderMap, body: axum::body::Bytes| {
            let (write_object, receipt_bad) = (write_object.clone(),receipt_bad.clone());
            let (i, data, n, r, bad) = (i.clone(), data.clone(), n.clone(), r.clone(), bad.clone());
            async move {
                assert_eq!(headers["authorization"], "Bearer node-secret");
                assert_eq!(headers["aq-source-api-version"], "1");
                if r.load(Ordering::SeqCst) { return StatusCode::FORBIDDEN.into_response(); }
                let value:Value = if member == "write-object" { serde_json::from_str(headers["aq-lfs-write"].to_str().unwrap()).unwrap() } else {serde_json::from_slice(&body).unwrap()};
                let body = match member.as_str() {
                    "write-missing" => serde_json::to_vec(&serde_json::json!({"request":value,"missing":value["objects"]})).unwrap(),
                    "write-object" => {
                        let object = &value["object"];
                        let digest=object["sha256"].as_str().unwrap().to_owned();
                        let mut received=write_object.lock().unwrap();
                        let bytes=received.entry(digest.clone()).or_default();
                        let offset=value["offset"].as_u64().unwrap() as usize;
                        if offset==0 {bytes.clear();}
                        assert_eq!(bytes.len(),offset);
                        bytes.extend_from_slice(&body);
                        if value["complete"]==true {
                            assert_eq!(bytes.len() as u64,object["size"].as_u64().unwrap());
                            assert_eq!(format!("{:x}",Sha256::digest(&*bytes)),digest);
                            serde_json::to_vec(object).unwrap()
                        } else {vec![]}
                    },
                    "write-complete" => {
                        let mut reply=value.clone();
                        assert!(value["checkpoint_operation"].as_str().is_some());
                        assert!(value["candidate_base"].as_str().is_some());
                        assert!(value["candidate_head"].as_str().is_some());
                        for object in value["objects"].as_array().unwrap() {
                            assert!(write_object.lock().unwrap().contains_key(object["sha256"].as_str().unwrap()));
                        }
                        if receipt_bad.load(Ordering::SeqCst) {reply["candidate_head"]=serde_json::json!("0".repeat(40));}
                        serde_json::to_vec(&reply).unwrap()
                    },
                    "manifest" => {
                        let mut bytes = i.lock().unwrap().clone();
                        if bad.load(Ordering::SeqCst) { bytes[0] ^= 1; }
                        bytes
                    },
                    "authorize" => {
                        assert_eq!(value["missing"], serde_json::json!([]));
                        serde_json::to_vec(&serde_json::json!({"attempt":value["attempt"],"source":value["source"],"sha256":value["objects"][0]["sha256"],"size":value["objects"][0]["size"]})).unwrap()
                    },
                    "object" => { assert_eq!(value["missing"].as_array().unwrap().len(),1); n.fetch_add(1,Ordering::SeqCst); data },
                    _ => return StatusCode::NOT_FOUND.into_response(),
                };
                Response::builder().header("aq-source-api-version","1").header("cache-control","no-store")
                    .header("content-type",if member == "authorize" {"application/json"} else {"application/octet-stream"})
                    .body(axum::body::Body::from(body)).unwrap()
            }
        }));
    let central = Central::start_with(router);
    let seed = central.dir.path().join("seed");
    std::fs::create_dir(seed.join("design")).unwrap();
    std::fs::write(
        seed.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let digest = format!("{:x}", Sha256::digest(&payload));
    std::fs::write(
        seed.join("design/brand logo.bin"),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
            payload.len()
        ),
    )
    .unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-qm", "asset"]);
    git(&seed, &["push", "origin", "HEAD:main"]);
    let attempt = Uuid::from_u128(11);
    let grant = central.grant("lfs", None);
    central
        .grants
        .lock()
        .unwrap()
        .insert(attempt, grant.clone());
    let source = SourceIdentity {
        repository_id: grant.repository_id,
        binding_generation: 1,
        checkout_head: grant.base.clone(),
    };
    let manifest = LfsManifest {
        entries: vec![LfsEntry {
            path: "design/brand logo.bin".into(),
            mode: "100644".into(),
            blob_oid: git(&seed, &["rev-parse", "HEAD:design/brand logo.bin"]),
            sha256: digest,
            size: payload.len() as u64,
        }],
    };
    let bytes = serde_json::to_vec(&manifest).unwrap();
    *inventory.lock().unwrap() = bytes.clone();
    *plan.lock().unwrap() = Workspaces {
        primary_lfs_v1: Some(LfsSource {
            repository_id: source.repository_id,
            binding_generation: 1,
            checkout_head: source.checkout_head.clone(),
            manifest_sha256: format!("{:x}", Sha256::digest(&bytes)),
            manifest_size: bytes.len() as u64,
        }),
        ..Workspaces::default()
    };
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(root.path());
    cfg.git = Path::new(&runtime_path).join("bin/git");
    let node = cfg.node(remote(&central));
    let primary = root.path().join("primary");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        node.start(attempt, primary.clone(), grant).await.unwrap();
        let request = || LfsPreparation {
            attempt,
            project_id: Uuid::from_u128(77),
            primary: primary.clone(),
            source: source.clone(),
            remaining: Duration::from_secs(60),
            required: true,
        };
        let error = node
            .prepare_workspace_sources(request(), |_| anyhow::bail!("insufficient reserved disk"))
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("insufficient reserved disk"));
        assert_eq!(transfers.load(Ordering::SeqCst), 0);
        let cold = node
            .prepare_workspace_sources(request(), |usage| {
                assert_eq!(usage.required_disk_bytes(0)?, 3145728);
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        cold.revalidate(&primary).unwrap();
        assert_eq!(
            std::fs::read(primary.join("design/brand logo.bin")).unwrap(),
            payload
        );
        assert_eq!(transfers.load(Ordering::SeqCst), 1);
        drop(cold);
        let warm = node
            .prepare_workspace_sources(request(), |_| Ok(()))
            .await
            .unwrap()
            .unwrap();
        warm.revalidate(&primary).unwrap();
        assert_eq!(transfers.load(Ordering::SeqCst), 1);
        bad_manifest.store(true, Ordering::SeqCst);
        assert!(
            node.prepare_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
        bad_manifest.store(false, Ordering::SeqCst);
        revoked.store(true, Ordering::SeqCst);
        assert!(
            node.prepare_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
        assert_eq!(transfers.load(Ordering::SeqCst), 1);
        std::fs::write(primary.join("design/brand logo.bin"), b"unpublished edit").unwrap();
        assert!(warm.revalidate(&primary).is_err());
        assert_eq!(
            std::fs::read(primary.join("design/brand logo.bin")).unwrap(),
            b"unpublished edit"
        );
        revoked.store(false, Ordering::SeqCst);
        let operation = Uuid::from_u128(31);
        write_receipt_bad.store(true, Ordering::SeqCst);
        let result = node
            .finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                None,
                Some(LfsCheckpoint {
                    operation,
                    binding_generation: 1,
                }),
                async |_| Ok(()),
            )
            .await;
        assert!(
            result.is_err(),
            "a mismatched covering receipt cannot publish source"
        );
        assert!(!primary.with_extension("lfs-result.json").exists());
        let head = git(&primary, &["rev-parse", "HEAD"]);
        let frozen = aq_worker_protocol::ObjectId {
            algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
            hex: head,
        };
        write_receipt_bad.store(false, Ordering::SeqCst);
        node.finish_result_with_checkpoint(
            primary.clone(),
            attempt,
            None,
            Some(frozen),
            Some(LfsCheckpoint {
                operation,
                binding_generation: 1,
            }),
            async |_| Ok(()),
        )
        .await
        .unwrap();
        assert!(primary.with_extension("lfs-result.json").is_file());
        assert_eq!(write_bytes.lock().unwrap().len(), 2);
    });
}
