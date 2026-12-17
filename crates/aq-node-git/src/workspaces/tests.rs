use super::*;
use crate::test_support::{git, node};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

fn primary() -> SourceIdentity {
    SourceIdentity {
        repository_id: Uuid::from_u128(1),
        binding_generation: 3,
        checkout_head: "a".repeat(40),
    }
}
fn lfs(source: &SourceIdentity, bytes: &[u8]) -> LfsSource {
    LfsSource {
        repository_id: source.repository_id,
        binding_generation: source.binding_generation,
        checkout_head: source.checkout_head.clone(),
        manifest_sha256: format!("{:x}", Sha256::digest(bytes)),
        manifest_size: bytes.len() as u64,
    }
}
fn fixture(lfs_enabled: bool, child_enabled: bool) -> Value {
    let mut value = json!({"workspaces":[{
        "project_id": Uuid::from_u128(2), "project_revision": 4, "binding_generation": 7,
        "access":"read", "checkout_head":"b".repeat(40),
        "endpoint":project_endpoint(Uuid::from_u128(2), Uuid::from_u128(22)),
        "repository_id":Uuid::from_u128(22), "base":"b".repeat(40),
        "task_ref":"refs/heads/aq/child", "lease":null, "update_from_main":false
    }, {
        "project_id":Uuid::from_u128(3), "project_revision":1, "binding_generation":2,
        "access":"write", "checkout_head":"c".repeat(40),
        "endpoint":project_endpoint(Uuid::from_u128(3),Uuid::from_u128(33)),
        "repository_id":Uuid::from_u128(33), "base":"c".repeat(40),
        "task_ref":"refs/heads/aq/sibling", "lease":null, "update_from_main":false
    }], "services":[{"service":"postgres"}], "read_only_git":true});
    if lfs_enabled {
        value["primary_lfs_v1"] =
            serde_json::to_value(lfs(&primary(), b"{\"entries\":[]}")).unwrap();
        value["workspaces"][0]["lfs_v1"] = serde_json::to_value(lfs(
            &SourceIdentity {
                repository_id: Uuid::from_u128(22),
                binding_generation: 7,
                checkout_head: "b".repeat(40),
            },
            b"{\"entries\":[]}",
        ))
        .unwrap();
    }
    if child_enabled {
        value["workspaces"][0]["submodule_v1"] = json!({
            "parent_repository_id":primary().repository_id, "parent_commit":primary().checkout_head,
            "modules_blob_oid":"d".repeat(40), "path":"deps/shared", "gitlink_oid":"b".repeat(40)
        });
    }
    value
}
fn parse(value: Value) -> Result<Workspaces> {
    let plan: Workspaces = serde_json::from_value(value)?;
    plan.validate_for_primary(&primary())?;
    Ok(plan)
}

#[test]
fn extended_grants_round_trip_each_feature_and_child_assets_with_legacy_resources() {
    for (lfs, child) in [(false, false), (true, false), (false, true), (true, true)] {
        let value = fixture(lfs, child);
        let plan = parse(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&plan).unwrap(), value);
        assert_eq!(plan.required_features().contains("lfs_v1"), lfs);
        assert_eq!(plan.required_features().contains("submodule_v1"), child);
        assert_eq!(plan.require_supported().is_err(), lfs || child);
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("primary");
        write_record(&plan_path(&primary), &plan).unwrap();
        assert_eq!(load(&primary).unwrap(), plan);
        assert!(!primary.exists()); // Plan is outside the sandbox-visible tree.
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(plan_path(&primary))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}
#[test]
fn extended_grants_reject_wrong_parent_mutability_pins_duplicates_and_unsafe_destinations() {
    let mutations: Vec<(&str, Value)> = vec![
        (
            "/workspaces/0/submodule_v1/parent_repository_id",
            json!(Uuid::from_u128(99)),
        ),
        (
            "/workspaces/0/submodule_v1/parent_commit",
            json!("f".repeat(40)),
        ),
        (
            "/workspaces/0/submodule_v1/gitlink_oid",
            json!("f".repeat(40)),
        ),
        (
            "/workspaces/0/submodule_v1/modules_blob_oid",
            json!("short"),
        ),
        ("/workspaces/0/access", json!("write")),
        ("/workspaces/0/lfs_v1/binding_generation", json!(8)),
        ("/workspaces/0/lfs_v1/checkout_head", json!("f".repeat(40))),
        (
            "/workspaces/0/lfs_v1/repository_id",
            json!(Uuid::from_u128(99)),
        ),
        ("/primary_lfs_v1/binding_generation", json!(4)),
        ("/primary_lfs_v1/checkout_head", json!("f".repeat(40))),
    ];
    for (pointer, bad) in mutations {
        let mut value = fixture(true, true);
        *value.pointer_mut(pointer).unwrap() = bad;
        assert!(parse(value).is_err(), "{pointer}");
    }
    for path in [
        "",
        "/root",
        "../escape",
        "a/../b",
        "a//b",
        "a/",
        ".git/config",
        "x/.GIT/index",
        "a\\b",
        "a\nb",
        "C:/file",
        "./deps",
    ] {
        let mut value = fixture(true, true);
        value["workspaces"][0]["submodule_v1"]["path"] = json!(path);
        assert!(parse(value).is_err(), "unsafe path accepted");
    }
    let mut value = fixture(false, true);
    let mut duplicate = value["workspaces"][0].clone();
    duplicate["project_id"] = json!(Uuid::from_u128(4));
    duplicate["endpoint"] = json!(project_endpoint(Uuid::from_u128(4), Uuid::from_u128(22)));
    value["workspaces"].as_array_mut().unwrap().push(duplicate);
    assert!(parse(value).is_err());
    for path in ["deps/shared", "deps", "deps/shared/nested"] {
        let mut value = fixture(false, true);
        let mut duplicate = value["workspaces"][0].clone();
        duplicate["project_id"] = json!(Uuid::from_u128(4));
        duplicate["repository_id"] = json!(Uuid::from_u128(44));
        duplicate["endpoint"] = json!(project_endpoint(Uuid::from_u128(4), Uuid::from_u128(44)));
        duplicate["submodule_v1"]["path"] = json!(path);
        value["workspaces"].as_array_mut().unwrap().push(duplicate);
        assert!(parse(value).is_err());
    }
}
#[test]
fn primary_only_lfs_is_a_resource_without_siblings_and_plain_wire_is_unchanged() {
    let legacy = json!({"workspaces":[],"services":[]});
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<Workspaces>(legacy.clone()).unwrap())
            .unwrap(),
        legacy
    );
    let plan = Workspaces {
        primary_lfs_v1: Some(lfs(&primary(), b"{\"entries\":[]}")),
        ..Workspaces::default()
    };
    assert!(plan.has_resources());
    assert_eq!(plan.required_features(), BTreeSet::from(["lfs_v1"]));
    assert!(plan.require_supported().is_err());
    plan.validate_for_primary(&primary()).unwrap();
}

struct RecordedPeer {
    expected: ManifestRequest,
    bytes: Vec<u8>,
}
impl ManifestTransport for RecordedPeer {
    fn fetch(&self, request: &ManifestRequest) -> Result<Vec<u8>> {
        ensure!(
            *request == self.expected,
            "authenticated manifest transfer identity differs"
        );
        Ok(self.bytes.clone())
    }
}
#[test]
fn large_immutable_manifest_transfer_binds_attempt_repository_generation_revision_hash_and_size() {
    let entries: Vec<_> = (0..600)
        .map(|i| {
            json!({"path":format!("design/{i}.bin"), "mode":"100644",
        "blob_oid":"b".repeat(40), "sha256":"c".repeat(64), "size":1048576})
        })
        .collect();
    let bytes = serde_json::to_vec(&json!({"entries":entries})).unwrap();
    assert!(bytes.len() > 32768);
    let descriptor = lfs(&primary(), &bytes);
    let request = ManifestRequest {
        attempt: Uuid::from_u128(11),
        source: descriptor.clone(),
    };
    let peer = RecordedPeer {
        expected: request.clone(),
        bytes: bytes.clone(),
    };
    for _renewal in 0..2 {
        let plan = Workspaces {
            primary_lfs_v1: Some(descriptor.clone()),
            ..Workspaces::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("primary");
        write_record(&plan_path(&path), &plan).unwrap();
        assert!(std::fs::metadata(plan_path(&path)).unwrap().len() < 32768);
        let restored = load(&path).unwrap();
        assert_eq!(
            restored
                .primary_lfs_v1
                .unwrap()
                .fetch_manifest(request.attempt, &primary(), &peer)
                .unwrap()
                .entries
                .len(),
            600
        );
    }
    let denial = descriptor
        .fetch_manifest(Uuid::from_u128(12), &primary(), &peer)
        .unwrap_err();
    assert_eq!(
        denial.to_string(),
        "authenticated LFS manifest transfer failed"
    );
    assert!(
        descriptor
            .verify_manifest(&bytes[..bytes.len() - 1])
            .is_err()
    );
    let mut corrupt = bytes.clone();
    corrupt[10] ^= 1;
    assert!(descriptor.verify_manifest(&corrupt).is_err());
    let mut stale = descriptor.clone();
    stale.checkout_head = "e".repeat(40);
    assert!(
        stale
            .fetch_manifest(request.attempt, &primary(), &peer)
            .is_err()
    );
    let mut stale = descriptor.clone();
    stale.binding_generation += 1;
    assert!(
        stale
            .fetch_manifest(request.attempt, &primary(), &peer)
            .is_err()
    );
}
#[test]
fn malformed_or_ambiguous_inventory_is_rejected_after_byte_verification() {
    let entry = json!({"path":"design/a.bin","mode":"100644","blob_oid":"b".repeat(40),"sha256":"c".repeat(64),"size":1});
    let mut cases = vec![
        b"{\"entries\":[],\"entries\":[]}".to_vec(),
        b"{\"entries\":[],\"private_path\":\"hidden\"}".to_vec(),
    ];
    for path in ["design/a.bin", "design/a.bin/child", "design", "../escape"] {
        let mut other = entry.clone();
        other["path"] = json!(path);
        cases.push(serde_json::to_vec(&json!({"entries":[entry,other]})).unwrap());
    }
    for (key, bad) in [
        ("mode", json!("120000")),
        ("blob_oid", json!("short")),
        ("sha256", json!("invalid")),
        ("size", json!(-1)),
    ] {
        let mut bad_entry = entry.clone();
        bad_entry[key] = bad;
        cases.push(serde_json::to_vec(&json!({"entries":[bad_entry]})).unwrap());
    }
    for bytes in cases {
        assert!(lfs(&primary(), &bytes).verify_manifest(&bytes).is_err());
    }
}

fn init(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "--initial-branch=main"]);
}
fn commit(path: &Path) -> String {
    git(path, &["add", "--all"]);
    git(path, &["commit", "-m", "fixture"]);
    git(path, &["rev-parse", "HEAD"])
}
fn trusted_checkout(
    state: &Path,
    original: &Path,
    repository: Uuid,
) -> (NodeGit, PathBuf, SourceIdentity) {
    let git_node = node(state);
    let repo = git_node.repository(repository);
    std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
    git(
        state,
        &[
            "clone",
            "--bare",
            original.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    let checkout = state.join("checkout");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            checkout.to_str().unwrap(),
            "main",
        ],
    );
    let head = git(&checkout, &["rev-parse", "HEAD"]);
    let grant = Grant {
        repository_id: repository,
        endpoint: endpoint(repository),
        base: head.clone(),
        task_ref: "refs/heads/aq/fixture".into(),
        lease: None,
        update_from_main: false,
    };
    let tree = Worktree {
        attempt: Uuid::from_u128(11),
        repository: repo,
        path: checkout.clone(),
        grant,
        start: head.clone(),
        synced: Synced::Cloned,
        conflicts: vec![],
        main: None,
    };
    write_record(&record(&checkout), &tree).unwrap();
    (
        git_node,
        checkout,
        SourceIdentity {
            repository_id: repository,
            binding_generation: 1,
            checkout_head: head,
        },
    )
}
#[test]
fn trusted_lfs_inventory_matches_pointer_length_digest_and_history() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    init(&original);
    std::fs::create_dir(original.join("design")).unwrap();
    std::fs::write(
        original.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let bytes: Vec<u8> = (0..4096).flat_map(|_| 0..=255u8).collect();
    assert_eq!(bytes.len(), 1048576);
    let digest = format!("{:x}", Sha256::digest(&bytes));
    // Independently calculated with Python hashlib for bytes(range(256))*4096.
    assert_eq!(
        digest,
        "fbbab289f7f94b25736c58be46a994c441fd02552cc6022352e3d86d2fab7c83"
    );
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
        bytes.len()
    );
    // No git-lfs executable or smudge filter is needed: committed bytes are pointers.
    std::fs::write(original.join("design/brand logo.bin"), &pointer).unwrap();
    let first = commit(&original);
    let mut revised = bytes;
    revised.extend_from_slice(b"revision 2");
    std::fs::write(
        original.join("design/brand logo.bin"),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{:x}\nsize {}\n",
            Sha256::digest(&revised),
            revised.len()
        ),
    )
    .unwrap();
    commit(&original);
    git(&original, &["revert", "--no-edit", "HEAD"]);
    let (node, checkout, source) = trusted_checkout(dir.path(), &original, Uuid::from_u128(1));
    assert_ne!(source.checkout_head, first);
    assert_eq!(
        git(&checkout, &["show", "HEAD:design/brand logo.bin"]),
        pointer.trim()
    );
    let manifest = LfsManifest {
        entries: vec![LfsEntry {
            path: "design/brand logo.bin".into(),
            mode: "100644".into(),
            blob_oid: git(&checkout, &["rev-parse", "HEAD:design/brand logo.bin"]),
            sha256: digest,
            size: 1048576,
        }],
    };
    let inventory_bytes = serde_json::to_vec(&manifest).unwrap();
    let descriptor = lfs(&source, &inventory_bytes);
    let attempt = Uuid::from_u128(11);
    let peer = RecordedPeer {
        expected: ManifestRequest {
            attempt,
            source: descriptor.clone(),
        },
        bytes: inventory_bytes,
    };
    let verified = descriptor.fetch_manifest(attempt, &source, &peer).unwrap();
    node.verify_lfs_checkout(&checkout, &source, &verified)
        .unwrap();
    assert!(node.require_supported_checkout(&checkout).is_err());
    let missing = checkout.with_extension("private-missing");
    let diagnostic = node
        .verify_lfs_checkout(&missing, &source, &manifest)
        .unwrap_err()
        .to_string();
    assert!(!diagnostic.contains(dir.path().to_str().unwrap()));
    let mut bad = manifest.clone();
    bad.entries[0].size += 1;
    assert!(node.verify_lfs_checkout(&checkout, &source, &bad).is_err());
    assert!(
        node.verify_lfs_checkout(&checkout, &source, &LfsManifest { entries: vec![] })
            .is_err()
    );
    let mut stale = source.clone();
    stale.checkout_head = first;
    assert!(
        node.verify_lfs_checkout(&checkout, &stale, &manifest)
            .is_err()
    );
}
#[test]
fn trusted_child_uses_parent_gitlink_a_after_child_main_advances_to_b() {
    let dir = tempfile::tempdir().unwrap();
    let child = dir.path().join("child");
    init(&child);
    std::fs::write(child.join("asset"), "A bytes").unwrap();
    let a = commit(&child);
    let parent = dir.path().join("parent");
    init(&parent);
    std::fs::write(
        parent.join(".gitmodules"),
        "[submodule \"shared\"]\n path = deps/shared\n url = ./child\n",
    )
    .unwrap();
    git(
        &parent,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{a},deps/shared"),
        ],
    );
    // Commit without add --all, which would remove the unpopulated gitlink.
    git(&parent, &["add", ".gitmodules"]);
    git(&parent, &["commit", "-m", "parent"]);
    std::fs::write(child.join("asset"), "B bytes").unwrap();
    let b = commit(&child);
    assert_ne!(a, b);
    let (node, checkout, source) = trusted_checkout(dir.path(), &parent, Uuid::from_u128(1));
    let pin = SubmoduleSource {
        parent_repository_id: source.repository_id,
        parent_commit: source.checkout_head.clone(),
        modules_blob_oid: git(&checkout, &["rev-parse", "HEAD:.gitmodules"]),
        path: "deps/shared".into(),
        gitlink_oid: a,
    };
    node.verify_submodule_checkout(&checkout, &source, &pin)
        .unwrap();
    assert!(node.require_supported_checkout(&checkout).is_err());
    let mut wrong = pin.clone();
    wrong.modules_blob_oid = "e".repeat(40);
    assert!(
        node.verify_submodule_checkout(&checkout, &source, &wrong)
            .is_err()
    );
    let mut wrong = pin.clone();
    wrong.path = "deps/other".into();
    assert!(
        node.verify_submodule_checkout(&checkout, &source, &wrong)
            .is_err()
    );
    let mut wrong = pin;
    wrong.gitlink_oid = b;
    assert!(
        node.verify_submodule_checkout(&checkout, &source, &wrong)
            .is_err()
    );
}

#[test]
fn supplemental_http_preserves_primary_only_requirements_and_sanitizes_decode_errors() {
    use crate::test_support::{Central, config, remote};
    use axum::{Json, Router, routing::get};
    use std::sync::{Arc, Mutex};
    let payload = Arc::new(Mutex::new(
        json!({"workspaces":[],"primary_lfs_v1":lfs(&primary(), b"{\"entries\":[]}")}),
    ));
    let served = payload.clone();
    let central = Central::start_with(Router::new().route(
        "/v1/git/grants/{attempt}/workspaces",
        get(move || async move { Json(served.lock().unwrap().clone()) }),
    ));
    let dir = tempfile::tempdir().unwrap();
    let node = config(dir.path()).node(remote(&central));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let timeout = Duration::from_secs(10);
            let attempt = Uuid::from_u128(11);
            let plan = node.workspace_grant(attempt, timeout).await.unwrap();
            assert!(plan.has_resources() && plan.workspaces.is_empty());
            let home = dir.path().join("home");
            let error = node
                .start_siblings(attempt, &home, timeout, false)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("workspace_required_mismatch"));
            let error = node
                .start_siblings(attempt, &home, timeout, true)
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("unsupported workspace source hydration")
            );
            assert!(!home.exists() && !plan_path(&home).exists());
            let private = format!("private-storage-{}", "z".repeat(25));
            *payload.lock().unwrap() = json!({"workspaces":[],private.clone():"hidden"});
            let error = node
                .workspace_grant(attempt, timeout)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, "invalid workspace grant");
            assert!(!error.contains(&private));
        });
}
