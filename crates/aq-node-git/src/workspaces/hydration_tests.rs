use super::*;
use crate::lfs::objects::{self, ObjectRequest, ObjectTransport};
use std::{
    io::Read,
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Assets {
    source: SourceIdentity,
    bytes: Vec<u8>,
    requests: AtomicUsize,
}
impl ObjectTransport for Assets {
    fn authorize(&self, request: &ObjectRequest) -> Result<()> {
        ensure!(
            request.source == self.source && request.attempt == Uuid::from_u128(11),
            "refused"
        );
        Ok(())
    }
    fn open(&self, request: &ObjectRequest) -> Result<Box<dyn Read + '_>> {
        self.authorize(request)?;
        self.requests.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(std::io::Cursor::new(&self.bytes)))
    }
}

struct Inventory {
    descriptor: LfsSource,
    bytes: Vec<u8>,
}
impl ManifestTransport for Inventory {
    fn fetch(&self, request: &ManifestRequest) -> Result<Vec<u8>> {
        ensure!(request.source == self.descriptor, "refused");
        Ok(self.bytes.clone())
    }
}
struct Authority;
impl SourceAuthorization for Authority {
    fn check_current(&self, request: &WorkspaceSourceRequest<'_>) -> Result<()> {
        ensure!(request.attempt == Uuid::from_u128(11), "refused");
        request.plan.validate_for_primary(request.source)
    }
}

#[test]
fn real_client_cold_warm_isolated_copies_and_eviction_preserve_edits() {
    let Ok(runtime) = std::env::var("AQ_TEST_GIT_RUNTIME") else {
        eprintln!("real LFS hydration fixture runs in CI with AQ_TEST_GIT_RUNTIME");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    init(&original);
    std::fs::create_dir(original.join("design")).unwrap();
    std::fs::write(
        original.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let payload: Vec<_> = (0..=255u8).cycle().take(1048576).collect();
    let digest = format!("{:x}", Sha256::digest(&payload));
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
        payload.len()
    );
    std::fs::write(original.join("design/brand logo.bin"), &pointer).unwrap();
    commit(&original);
    let (mut node, path, source) = trusted_checkout(dir.path(), &original, primary().repository_id);
    node.git = Path::new(&runtime).join("bin/git");
    let repo = node.repository(source.repository_id);
    node.prepare_offline_lfs(&repo).unwrap();
    let manifest = LfsManifest {
        entries: vec![LfsEntry {
            path: "design/brand logo.bin".into(),
            mode: "100644".into(),
            blob_oid: git(&path, &["rev-parse", "HEAD:design/brand logo.bin"]),
            sha256: digest.clone(),
            size: payload.len() as u64,
        }],
    };
    let bytes = serde_json::to_vec(&ScopedLfsManifest::new(&source, &manifest)).unwrap();
    let descriptor = lfs(&source, &bytes);
    let cold_manifest = descriptor.verify_manifest(&bytes).unwrap();
    let peer = Assets {
        source: source.clone(),
        bytes: payload.clone(),
        requests: AtomicUsize::new(0),
    };
    let lease =
        objects::acquire(&repo, Uuid::from_u128(11), &source, &cold_manifest, &peer).unwrap();
    let usage = node
        .hydrate_lfs_checkout(&path, &source, &cold_manifest, &lease)
        .unwrap();
    assert_eq!(usage.unique_cache_bytes, 1048576);
    assert_eq!(usage.working_bytes, 1048576);
    assert_eq!(usage.required_disk_bytes(100).unwrap(), 3145828);
    let asset = path.join("design/brand logo.bin");
    let independent = std::process::Command::new("sha256sum")
        .arg(&asset)
        .output()
        .unwrap();
    assert!(independent.status.success());
    assert!(
        String::from_utf8(independent.stdout)
            .unwrap()
            .starts_with(&digest)
    );
    assert_eq!(std::fs::read(&asset).unwrap(), payload);
    assert_eq!(
        git(&path, &["show", "HEAD:design/brand logo.bin"]),
        pointer.trim()
    );
    // Simulate reopening source preparation after hydration. Fresh inventory
    // authentication must accept verified assets, while later edits still fail.
    let plan = Workspaces {
        primary_lfs_v1: Some(descriptor.clone()),
        ..Workspaces::default()
    };
    assert!(plan.has_resources());
    let inventory = Inventory {
        descriptor: descriptor.clone(),
        bytes: bytes.clone(),
    };
    let reopened = node
        .hydrate_authorized_workspace_sources(
            WorkspaceSourceRequest {
                attempt: Uuid::from_u128(11),
                project_id: Uuid::from_u128(77),
                primary: &path,
                source: &source,
                plan: &plan,
            },
            &inventory,
            &peer,
            &Authority,
        )
        .unwrap();
    assert_eq!(reopened.usage, usage);
    let second = dir.path().join("read-only-assets");
    node.ok(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            second.to_str().unwrap(),
            "HEAD",
        ],
        None,
    )
    .unwrap();
    let mut tree = NodeGit::open(&path).unwrap();
    tree.path = second.clone();
    write_record(&record(&second), &tree).unwrap();
    // Re-read and verify the manifest on the warm path too.
    let warm_manifest = descriptor.verify_manifest(&bytes).unwrap();
    let warm =
        objects::acquire(&repo, Uuid::from_u128(11), &source, &warm_manifest, &peer).unwrap();
    assert_eq!(warm.transferred_bytes, 0);
    node.hydrate_lfs_checkout(&second, &source, &warm_manifest, &warm)
        .unwrap();
    assert_eq!(peer.requests.load(Ordering::SeqCst), 1);
    let second_asset = second.join("design/brand logo.bin");
    let first_meta = std::fs::metadata(&asset).unwrap();
    let second_meta = std::fs::metadata(&second_asset).unwrap();
    assert_ne!(
        (first_meta.dev(), first_meta.ino()),
        (second_meta.dev(), second_meta.ino())
    );
    std::fs::set_permissions(&second_asset, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::write(&asset, b"unpublished edit").unwrap();
    let candidates = BTreeSet::from([digest.clone()]);
    assert_eq!(
        objects::evict(&repo, &candidates, &BTreeSet::new()).unwrap(),
        0
    );
    assert!(
        node.hydrate_lfs_checkout(&path, &source, &manifest, &lease)
            .is_err()
    );
    assert_eq!(std::fs::read(&asset).unwrap(), b"unpublished edit");
    assert_eq!(std::fs::read(&second_asset).unwrap(), payload);
    let cache = objects::object_path(&repo, &digest).unwrap();
    assert_eq!(std::fs::read(&cache).unwrap(), payload);
    drop(lease);
    drop(warm);
    drop(reopened);
    assert_eq!(objects::evict(&repo, &candidates, &candidates).unwrap(), 0);
    assert_eq!(
        objects::evict(&repo, &candidates, &BTreeSet::new()).unwrap(),
        1048576
    );
    assert_eq!(std::fs::read(&asset).unwrap(), b"unpublished edit");
    assert_eq!(std::fs::read(&second_asset).unwrap(), payload);
    let memory = std::fs::read_to_string("/proc/self/status").unwrap();
    eprintln!(
        "LFS bytes: unique_cache={} working={} sandbox_expansion={} allocated_working={} {}; {}",
        usage.unique_cache_bytes,
        usage.working_bytes,
        usage.sandbox_expansion_bytes,
        first_meta.blocks() * 512,
        memory.lines().find(|s| s.starts_with("VmRSS:")).unwrap(),
        memory.lines().find(|s| s.starts_with("VmHWM:")).unwrap()
    );
}

#[test]
fn successful_client_exit_with_pointer_remaining_cannot_hydrate() {
    // A fake client returns success for fsck/checkout without touching the file.
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    init(&original);
    let digest = format!("{:x}", Sha256::digest(b"asset"));
    std::fs::write(
        original.join("asset.bin"),
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize 5\n"),
    )
    .unwrap();
    commit(&original);
    let (mut node, path, source) = trusted_checkout(dir.path(), &original, primary().repository_id);
    let fake = dir.path().join("git");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\ncase \" $* \" in *' lfs '*) exit 0;; esac\nexec '{}' \"$@\"\n",
            crate::test_support::git_executable()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    node.git = fake;
    let manifest = LfsManifest {
        entries: vec![LfsEntry {
            path: "asset.bin".into(),
            mode: "100644".into(),
            blob_oid: git(&path, &["rev-parse", "HEAD:asset.bin"]),
            sha256: digest,
            size: 5,
        }],
    };
    let peer = Assets {
        source: source.clone(),
        bytes: b"asset".to_vec(),
        requests: AtomicUsize::new(0),
    };
    let lease = objects::acquire(
        &node.repository(source.repository_id),
        Uuid::from_u128(11),
        &source,
        &manifest,
        &peer,
    )
    .unwrap();
    let error = node
        .hydrate_lfs_checkout(&path, &source, &manifest, &lease)
        .unwrap_err();
    assert!(format!("{error:#}").contains("LFS checkout left missing, corrupt or pointer data"));
    let target = path.join("asset.bin");
    std::fs::remove_file(&target).unwrap();
    std::os::unix::fs::symlink(original.join("asset.bin"), &target).unwrap();
    assert!(
        format!(
            "{:#}",
            node.hydrate_lfs_checkout(&path, &source, &manifest, &lease)
                .unwrap_err()
        )
        .contains("symlink")
    );
    std::fs::remove_file(&target).unwrap();
    assert!(
        node.hydrate_lfs_checkout(&path, &source, &manifest, &lease)
            .is_err()
    );
}

#[test]
fn real_client_primary_and_read_only_sibling_use_independent_repository_stores() {
    let Ok(runtime) = std::env::var("AQ_TEST_GIT_RUNTIME") else {
        eprintln!("real LFS sibling hydration runs in CI with AQ_TEST_GIT_RUNTIME");
        return;
    };
    struct Peer {
        inventories: std::collections::BTreeMap<Uuid, Inventory>,
        assets: std::collections::BTreeMap<Uuid, Assets>,
    }
    impl ManifestTransport for Peer {
        fn fetch(&self, request: &ManifestRequest) -> Result<Vec<u8>> {
            self.inventories
                .get(&request.source.repository_id)
                .context("refused")?
                .fetch(request)
        }
    }
    impl ObjectTransport for Peer {
        fn authorize(&self, request: &ObjectRequest) -> Result<()> {
            self.assets
                .get(&request.source.repository_id)
                .context("refused")?
                .authorize(request)
        }
        fn open(&self, request: &ObjectRequest) -> Result<Box<dyn Read + '_>> {
            self.assets
                .get(&request.source.repository_id)
                .context("refused")?
                .open(request)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    init(&original);
    let bytes: Vec<_> = (0..=255u8).cycle().take(1048576).collect();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    std::fs::create_dir(original.join("design")).unwrap();
    std::fs::write(
        original.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(
        original.join("design/brand logo.bin"),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
            bytes.len()
        ),
    )
    .unwrap();
    let revision = commit(&original);
    let (mut node, path, source) = trusted_checkout(dir.path(), &original, Uuid::from_u128(1));
    node.git = Path::new(&runtime).join("bin/git");
    let mut sibling = sibling_checkout(
        &node,
        &path,
        &original,
        Uuid::from_u128(2),
        Uuid::from_u128(22),
        &revision,
    );
    let manifest = LfsManifest {
        entries: vec![LfsEntry {
            path: "design/brand logo.bin".into(),
            mode: "100644".into(),
            blob_oid: git(&path, &["rev-parse", "HEAD:design/brand logo.bin"]),
            sha256: digest.clone(),
            size: bytes.len() as u64,
        }],
    };
    let inventory = serde_json::to_vec(&ScopedLfsManifest::new(&source, &manifest)).unwrap();
    let mut peer = Peer {
        inventories: Default::default(),
        assets: Default::default(),
    };
    for source in [source.clone(), sibling.source_identity()] {
        let inventory = serde_json::to_vec(&ScopedLfsManifest::new(&source, &manifest)).unwrap();
        node.prepare_offline_lfs(&node.repository(source.repository_id))
            .unwrap();
        peer.inventories.insert(
            source.repository_id,
            Inventory {
                descriptor: lfs(&source, &inventory),
                bytes: inventory.clone(),
            },
        );
        peer.assets.insert(
            source.repository_id,
            Assets {
                source,
                bytes: bytes.clone(),
                requests: AtomicUsize::new(0),
            },
        );
    }
    let sibling_inventory = serde_json::to_vec(&ScopedLfsManifest::new(
        &sibling.source_identity(),
        &manifest,
    ))
    .unwrap();
    sibling.lfs_v1 = Some(lfs(&sibling.source_identity(), &sibling_inventory));
    let plan = Workspaces {
        primary_lfs_v1: Some(lfs(&source, &inventory)),
        workspaces: vec![sibling],
        ..Workspaces::default()
    };
    let prepare = || {
        node.hydrate_authorized_workspace_sources(
            WorkspaceSourceRequest {
                attempt: Uuid::from_u128(11),
                project_id: Uuid::from_u128(77),
                primary: &path,
                source: &source,
                plan: &plan,
            },
            &peer,
            &peer,
            &Authority,
        )
        .unwrap()
    };
    let cold = prepare();
    assert_eq!(cold.sources.inventories.len(), 2);
    assert_eq!(cold.usage.unique_cache_bytes, 2097152);
    assert_eq!(cold.usage.working_bytes, 2097152);
    let warm = prepare();
    assert_eq!(warm.usage, cold.usage);
    assert!(
        peer.assets
            .values()
            .all(|assets| assets.requests.load(Ordering::SeqCst) == 1)
    );
    let sibling_path = checkout_path(&path, Uuid::from_u128(2)).join("design/brand logo.bin");
    std::fs::write(path.join("design/brand logo.bin"), b"retained changes").unwrap();
    assert_eq!(std::fs::read(sibling_path).unwrap(), bytes);
    for repository in [source.repository_id, Uuid::from_u128(22)] {
        assert_eq!(
            std::fs::read(objects::object_path(&node.repository(repository), &digest).unwrap())
                .unwrap(),
            bytes
        );
    }
}
