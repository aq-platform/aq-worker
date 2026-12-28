use super::test_exchange::{PeerState, peer_router};
use super::*;
use crate::test_support::{Central, config, git, remote};
use crate::workspaces::{
    LfsEntry, LfsManifest, LfsSource, ScopedLfsManifest, SourceIdentity, Workspaces,
};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

#[test]
fn native_source_exchange_hydrates_reauthorizes_and_reserves_before_transfer() {
    let tools = tempfile::tempdir().unwrap();
    let git_bin = super::checkpoint_tests::test_git_with_lfs(tools.path());
    let state = Arc::new(Mutex::new(PeerState::default()));
    let central = Central::start_with(peer_router(state.clone()));
    state.lock().unwrap().repository = Some(central.remote());
    let seed = central.dir.path().join("seed");
    std::fs::create_dir(seed.join("design")).unwrap();
    std::fs::write(
        seed.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let payload: Vec<u8> = (0..=255).cycle().take(1048576).collect();
    let digest = format!("{:x}", Sha256::digest(&payload));
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
        payload.len()
    );
    std::fs::write(seed.join("design/brand logo.bin"), &pointer).unwrap();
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
            sha256: digest.clone(),
            size: payload.len() as u64,
        }],
    };
    assert_eq!(
        git(&seed, &["show", "HEAD:design/brand logo.bin"]),
        pointer.trim()
    );
    let scoped = ScopedLfsManifest::new(&source, &manifest);
    let bytes = serde_json::to_vec(&scoped).unwrap();
    let descriptor = LfsSource {
        repository_id: source.repository_id,
        binding_generation: 1,
        checkout_head: source.checkout_head.clone(),
        manifest_sha256: format!("{:x}", Sha256::digest(&bytes)),
        manifest_size: bytes.len() as u64,
    };
    {
        let mut g = state.lock().unwrap();
        g.manifests
            .insert((source.repository_id, source.checkout_head.clone()), bytes);
        g.stored.insert(digest.clone(), payload.clone());
        g.plans.insert(
            attempt,
            Workspaces {
                primary_lfs_v1: Some(descriptor.clone()),
                ..Default::default()
            },
        );
    }
    // Hashing alone is insufficient: authenticated scope must match exactly.
    for field in ["repository_id", "binding_generation", "checkout_head"] {
        let mut wrong = serde_json::to_value(&scoped).unwrap();
        wrong[field] = match field {
            "repository_id" => serde_json::json!(Uuid::from_u128(999)),
            "binding_generation" => serde_json::json!(2),
            _ => serde_json::json!("f".repeat(40)),
        };
        let bytes = serde_json::to_vec(&wrong).unwrap();
        let mut d = descriptor.clone();
        d.manifest_size = bytes.len() as u64;
        d.manifest_sha256 = format!("{:x}", Sha256::digest(&bytes));
        assert!(d.verify_manifest(&bytes).is_err());
    }
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(root.path());
    cfg.git = git_bin;
    let node = cfg.node(remote(&central));
    let primary = root.path().join("primary");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        node.start(attempt, primary.clone(), grant).await.unwrap();
        let request = || LfsPreparation {
            attempt,
            project_id: Uuid::from_u128(77),
            primary: primary.clone(),
            source: source.clone(),
            remaining: Duration::from_secs(60),
            required: true,
        };
        let err = node
            .prepare_workspace_sources(request(), |_| anyhow::bail!("insufficient reserved disk"))
            .await
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("insufficient reserved disk"));
        assert_eq!(state.lock().unwrap().object_reads, 0);
        state.lock().unwrap().interrupt_object_once = true;
        assert!(
            node.prepare_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
        assert!(
            !objects::object_path(&node.git.repository(source.repository_id), &digest)
                .unwrap()
                .exists()
        );
        let hydrated = node
            .prepare_workspace_sources(request(), |_| Ok(()))
            .await
            .unwrap()
            .unwrap();
        hydrated.revalidate(&primary).unwrap();
        drop(hydrated);
        assert_eq!(
            std::fs::read(primary.join("design/brand logo.bin")).unwrap(),
            payload
        );
        let reads = state.lock().unwrap().object_reads;
        let warm = node
            .prepare_workspace_sources(request(), |_| Ok(()))
            .await
            .unwrap()
            .unwrap();
        drop(warm);
        assert_eq!(state.lock().unwrap().object_reads, reads);
        state.lock().unwrap().bad_manifest = true;
        assert!(
            node.prepare_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
        state.lock().unwrap().bad_manifest = false;
        state.lock().unwrap().revoked = true;
        assert!(
            node.prepare_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
        state.lock().unwrap().revoked = false;
        // A cache hit must still check membership in the newly granted manifest.
        let empty = serde_json::to_vec(&ScopedLfsManifest::new(
            &source,
            &LfsManifest { entries: vec![] },
        ))
        .unwrap();
        let saved = state
            .lock()
            .unwrap()
            .manifests
            .insert(
                (source.repository_id, source.checkout_head.clone()),
                empty.clone(),
            )
            .unwrap();
        let mut d = descriptor.clone();
        d.manifest_size = empty.len() as u64;
        d.manifest_sha256 = format!("{:x}", Sha256::digest(&empty));
        state
            .lock()
            .unwrap()
            .plans
            .get_mut(&attempt)
            .unwrap()
            .primary_lfs_v1 = Some(d);
        assert!(
            node.prepare_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
        state
            .lock()
            .unwrap()
            .manifests
            .insert((source.repository_id, source.checkout_head.clone()), saved);
        state
            .lock()
            .unwrap()
            .plans
            .get_mut(&attempt)
            .unwrap()
            .primary_lfs_v1 = Some(descriptor);
        assert_eq!(state.lock().unwrap().object_reads, reads);
    });
}
