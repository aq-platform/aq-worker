use super::*;
use crate::test_support::{git, node};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

#[path = "hydration_tests.rs"]
mod hydration;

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
    plan.validate_for_project(Uuid::from_u128(101), &primary())?;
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
        assert_eq!(plan.require_supported().is_err(), lfs);
        assert_eq!(plan.has_children(), child);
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
    let mut value = fixture(false, false);
    value["workspaces"][0]["project_id"] = json!(Uuid::from_u128(101));
    value["workspaces"][0]["endpoint"] =
        json!(project_endpoint(Uuid::from_u128(101), Uuid::from_u128(22)));
    assert!(parse(value).is_err());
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
    let bytes = serde_json::to_vec(&json!({"repository_id":primary().repository_id,"binding_generation":primary().binding_generation,"checkout_head":primary().checkout_head,"entries":entries})).unwrap();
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
        // Add scope without reparsing: duplicate JSON members must stay duplicated.
        let scope = serde_json::to_string(&primary()).unwrap();
        let mut scoped = scope.as_bytes()[..scope.len() - 1].to_vec();
        scoped.push(b',');
        scoped.extend_from_slice(&bytes[1..]);
        let bytes = scoped;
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
        allow_merge: false,
        optional_history: false,
        branches: Default::default(),
    };
    let tree = Worktree {
        attempt: Uuid::from_u128(11),
        repository: repo,
        path: checkout.clone(),
        grant,
        start: head.clone(),
        synced: Synced::Cloned,
        conflicts: vec![],
        prepared: None,
        main: None,
        fetched: Default::default(),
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
    let inventory_bytes = serde_json::to_vec(&ScopedLfsManifest::new(&source, &manifest)).unwrap();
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

fn sibling_checkout(
    node: &NodeGit,
    primary: &Path,
    original: &Path,
    project_id: Uuid,
    repository_id: Uuid,
    revision: &str,
) -> Project {
    let repo = node.repository(repository_id);
    git(
        original,
        &[
            "clone",
            "--bare",
            original.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    let path = checkout_path(primary, project_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            path.to_str().unwrap(),
            revision,
        ],
    );
    let head = git(&path, &["rev-parse", "HEAD"]);
    let grant = Grant {
        repository_id,
        endpoint: project_endpoint(project_id, repository_id),
        base: head.clone(),
        task_ref: "refs/heads/aq/fixture".into(),
        lease: None,
        update_from_main: false,
        allow_merge: false,
        optional_history: false,
        branches: Default::default(),
    };
    write_record(
        &record(&path),
        &Worktree {
            attempt: Uuid::from_u128(11),
            repository: repo,
            path,
            grant: grant.clone(),
            start: head.clone(),
            synced: Synced::Cloned,
            conflicts: vec![],
            prepared: None,
            main: None,
            fetched: Default::default(),
        },
    )
    .unwrap();
    Project {
        project_id,
        project_revision: 1,
        binding_generation: 1,
        access: Access::Read,
        checkout_head: head,
        lfs_v1: None,
        submodule_v1: None,
        git: grant,
    }
}

#[test]
fn primary_only_large_inventory_is_reverified_on_replay_and_restart_against_real_pointers() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    init(&original);
    std::fs::create_dir(original.join("design")).unwrap();
    std::fs::write(
        original.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let digest = format!("{:x}", Sha256::digest(b"asset"));
    for i in 0..200 {
        std::fs::write(
            original.join(format!("design/{i}.bin")),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize 5\n"),
        )
        .unwrap();
    }
    commit(&original);
    let (node, path, source) = trusted_checkout(dir.path(), &original, primary().repository_id);
    let blob = git(&path, &["rev-parse", "HEAD:design/0.bin"]);
    let manifest = LfsManifest {
        entries: (0..200)
            .map(|i| LfsEntry {
                path: format!("design/{i}.bin"),
                mode: "100644".into(),
                blob_oid: blob.clone(),
                sha256: digest.clone(),
                size: 5,
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&ScopedLfsManifest::new(&source, &manifest)).unwrap();
    assert!(bytes.len() > 32768);
    let descriptor = lfs(&source, &bytes);
    let attempt = Uuid::from_u128(11);
    let mut peer = RecordedPeer {
        expected: ManifestRequest {
            attempt,
            source: descriptor.clone(),
        },
        bytes,
    };
    let plan = Workspaces {
        primary_lfs_v1: Some(descriptor),
        ..Workspaces::default()
    };
    write_record(&plan_path(&path), &plan).unwrap();
    assert!(std::fs::metadata(plan_path(&path)).unwrap().len() < 32768);
    let record_before = std::fs::read(record(&path)).unwrap();
    let operation = Uuid::from_u128(88);
    let mut owner = RecordedAuthority {
        current: Some(RecordedAuthority::assignment(&source, &plan)),
        supported: BTreeSet::from(["lfs_v1"]),
        ..RecordedAuthority::default()
    };
    assert!(
        owner
            .prepare_once(
                operation,
                &node,
                RecordedAuthority::request(&path, &source, &plan),
                &peer
            )
            .unwrap()
    );
    // Deadline expiry cannot be repaired by replaying the descriptor or local
    // inventory. The current execution owner must explicitly renew authority.
    owner.now.set(20);
    assert!(
        owner
            .prepare_once(
                operation,
                &node,
                RecordedAuthority::request(&path, &source, &plan),
                &peer
            )
            .is_err()
    );
    owner.current.as_mut().unwrap().deadline = 30;
    assert!(
        !owner
            .prepare_once(
                operation,
                &node,
                RecordedAuthority::request(&path, &source, &plan),
                &peer
            )
            .unwrap()
    );
    assert_eq!(
        node.verify_workspace_sources(attempt, &path, &source, &plan, &peer)
            .unwrap()[&source.repository_id],
        manifest
    );
    drop(node);
    let node = crate::test_support::node(dir.path());
    let restored = load(&path).unwrap();
    // Worker recovery restores identities only. Obtain a current assignment
    // from the recorded authority before using the retained manifest again.
    let renewal = owner.current.take().unwrap();
    assert!(
        owner
            .prepare_once(
                operation,
                &node,
                RecordedAuthority::request(&path, &source, &restored),
                &peer
            )
            .is_err()
    );
    owner.current = Some(renewal);
    assert!(
        !owner
            .prepare_once(
                operation,
                &node,
                RecordedAuthority::request(&path, &source, &restored),
                &peer
            )
            .unwrap()
    );
    assert_eq!(owner.starts, 1);
    assert_eq!(
        node.verify_workspace_sources(attempt, &path, &source, &restored, &peer)
            .unwrap()[&source.repository_id],
        manifest
    );
    assert!(
        node.verify_workspace_sources(Uuid::from_u128(12), &path, &source, &restored, &peer)
            .is_err()
    );
    peer.bytes[10] ^= 1;
    assert!(
        owner
            .prepare_once(
                Uuid::from_u128(89),
                &node,
                RecordedAuthority::request(&path, &source, &restored),
                &peer
            )
            .is_err()
    );
    peer.bytes[10] ^= 1;
    peer.bytes.pop();
    assert!(
        owner
            .prepare_once(
                Uuid::from_u128(89),
                &node,
                RecordedAuthority::request(&path, &source, &restored),
                &peer
            )
            .is_err()
    );
    assert!(
        node.verify_workspace_sources(attempt, &path, &source, &restored, &peer)
            .is_err()
    );
    let mut stale = restored.clone();
    stale.primary_lfs_v1.as_mut().unwrap().binding_generation += 1;
    assert!(
        owner
            .prepare_once(
                Uuid::from_u128(89),
                &node,
                RecordedAuthority::request(&path, &source, &stale),
                &peer
            )
            .is_err()
    );
    assert!(
        node.verify_workspace_sources(attempt, &path, &source, &stale, &peer)
            .is_err()
    );
    assert!(
        node.verify_workspace_sources(attempt, &path, &source, &Workspaces::default(), &peer)
            .is_err()
    );
    assert_eq!(std::fs::read(record(&path)).unwrap(), record_before);
    assert!(restored.require_supported().is_err());
    assert_eq!(owner.starts, 1);
}

struct RecordedSources(Vec<RecordedPeer>);
impl ManifestTransport for RecordedSources {
    fn fetch(&self, request: &ManifestRequest) -> Result<Vec<u8>> {
        self.0
            .iter()
            .find(|peer| peer.expected == *request)
            .context("authenticated source identity differs")?
            .fetch(request)
    }
}

// Local recorded execution owner. Its operation receipts outlive a worker
// restart; its current assignment does not come from the worker's journal.
// The callback records a launch boundary, never a real container or hydration.
#[derive(Clone)]
struct RecordedAssignment {
    attempt: Uuid,
    project_id: Uuid,
    source: SourceIdentity,
    plan: Workspaces,
    deadline: u64,
}
#[derive(Default)]
struct RecordedAuthority {
    current: Option<RecordedAssignment>,
    now: std::cell::Cell<u64>,
    supported: BTreeSet<&'static str>,
    receipts: std::collections::BTreeMap<Uuid, (SourceIdentity, Workspaces)>,
    starts: usize,
}
impl SourceAuthorization for RecordedAuthority {
    fn check_current(&self, request: &WorkspaceSourceRequest<'_>) -> Result<()> {
        let current = self.current.as_ref().context("no current assignment")?;
        ensure!(
            current.attempt == request.attempt
                && current.project_id == request.project_id
                && current.source == *request.source
                && current.plan == *request.plan
                && self.now.get() < current.deadline
                && request.plan.required_features().is_subset(&self.supported),
            "assignment unavailable or changed"
        );
        Ok(())
    }
}
impl RecordedAuthority {
    fn assignment(source: &SourceIdentity, plan: &Workspaces) -> RecordedAssignment {
        RecordedAssignment {
            attempt: Uuid::from_u128(11),
            project_id: Uuid::from_u128(101),
            source: source.clone(),
            plan: plan.clone(),
            deadline: 20,
        }
    }
    fn request<'a>(
        path: &'a Path,
        source: &'a SourceIdentity,
        plan: &'a Workspaces,
    ) -> WorkspaceSourceRequest<'a> {
        WorkspaceSourceRequest {
            attempt: Uuid::from_u128(11),
            project_id: Uuid::from_u128(101),
            primary: path,
            source,
            plan,
        }
    }
    fn prepare_once(
        &mut self,
        operation: Uuid,
        node: &NodeGit,
        request: WorkspaceSourceRequest<'_>,
        peer: &impl ManifestTransport,
    ) -> Result<bool> {
        let verified = node.verify_authorized_workspace_sources(request, peer, self)?;
        ensure!(verified.attempt == Uuid::from_u128(11), "attempt differs");
        // The fixture consumes the same typed source/placement inputs as the
        // integration owner. A receipt replays the existing operation identity.
        for descriptor in verified.plan.primary_lfs_v1.iter().chain(
            verified
                .plan
                .workspaces
                .iter()
                .filter_map(|p| p.lfs_v1.as_ref()),
        ) {
            ensure!(
                verified.inventories.contains_key(&descriptor.repository_id),
                "hydration inventory absent"
            );
        }
        let inputs = (verified.primary, verified.plan);
        if let Some(receipt) = self.receipts.get(&operation) {
            ensure!(*receipt == inputs, "operation inputs changed");
            return Ok(false);
        }
        self.receipts.insert(operation, inputs);
        self.starts += 1;
        Ok(true)
    }
}

#[test]
fn returned_candidate_requires_fresh_exact_plan_and_keeps_original_grant_and_work() {
    for (assets, child_enabled) in [(true, false), (false, true), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        init(&child);
        std::fs::write(child.join("asset"), "child A").unwrap();
        if assets {
            std::fs::write(child.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
            std::fs::write(
                child.join("own.bin"),
                format!(
                    "version https://git-lfs.github.com/spec/v1\noid sha256:{:x}\nsize 7\n",
                    Sha256::digest(b"child A")
                ),
            )
            .unwrap();
        }
        let a = commit(&child);
        let original = dir.path().join("original");
        init(&original);
        std::fs::write(original.join("base"), "base").unwrap();
        let base = commit(&original);
        git(&original, &["checkout", "-b", "returned"]);
        std::fs::write(original.join("returned-work"), "keep these edits").unwrap();
        let returned = commit(&original);
        git(&original, &["checkout", "main"]);
        if assets {
            std::fs::write(original.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        }
        if child_enabled {
            std::fs::write(
                original.join(".gitmodules"),
                "[submodule \"shared\"]\n path = deps/shared\n url = ./child\n",
            )
            .unwrap();
            git(&original, &["add", ".gitmodules"]);
            git(
                &original,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{a},deps/shared"),
                ],
            );
        }
        if assets {
            git(&original, &["add", ".gitattributes"]);
        }
        git(
            &original,
            &["commit", "-m", "main adds source requirements"],
        );
        git(
            &original,
            &["merge", "--no-ff", "returned", "-m", "merge returned work"],
        );
        // Parent preparation happens after child main moves to B.
        std::fs::write(child.join("asset"), "child B").unwrap();
        assert_ne!(commit(&child), a);
        let (node, path, source) = trusted_checkout(dir.path(), &original, primary().repository_id);
        let mut record_value = NodeGit::open(&path).unwrap();
        record_value.grant.base = base;
        record_value.grant.lease = Some(returned.clone());
        record_value.grant.update_from_main = true;
        record_value.start = returned.clone();
        write_record(&record(&path), &record_value).unwrap();
        let record_before = std::fs::read(record(&path)).unwrap();
        let attempt = record_value.attempt;
        let inventory_bytes = serde_json::to_vec(&ScopedLfsManifest::new(
            &source,
            &LfsManifest { entries: vec![] },
        ))
        .unwrap();
        let bytes = inventory_bytes.as_slice();
        let mut peer = RecordedSources(vec![RecordedPeer {
            expected: ManifestRequest {
                attempt,
                source: lfs(&source, bytes),
            },
            bytes: bytes.to_vec(),
        }]);
        let mut plan = Workspaces {
            primary_lfs_v1: assets.then(|| lfs(&source, bytes)),
            ..Workspaces::default()
        };
        if child_enabled {
            let mut project = sibling_checkout(
                &node,
                &path,
                &child,
                Uuid::from_u128(2),
                Uuid::from_u128(22),
                &a,
            );
            project.submodule_v1 = Some(SubmoduleSource {
                parent_repository_id: source.repository_id,
                parent_commit: source.checkout_head.clone(),
                modules_blob_oid: git(&path, &["rev-parse", "HEAD:.gitmodules"]),
                path: "deps/shared".into(),
                gitlink_oid: a.clone(),
            });
            if assets {
                let child_path = checkout_path(&path, project.project_id);
                let inventory = LfsManifest {
                    entries: vec![LfsEntry {
                        path: "own.bin".into(),
                        mode: "100644".into(),
                        blob_oid: git(&child_path, &["rev-parse", "HEAD:own.bin"]),
                        sha256: format!("{:x}", Sha256::digest(b"child A")),
                        size: 7,
                    }],
                };
                let bytes = serde_json::to_vec(&ScopedLfsManifest::new(
                    &project.source_identity(),
                    &inventory,
                ))
                .unwrap();
                let descriptor = lfs(&project.source_identity(), &bytes);
                peer.0.push(RecordedPeer {
                    expected: ManifestRequest {
                        attempt,
                        source: descriptor.clone(),
                    },
                    bytes,
                });
                project.lfs_v1 = Some(descriptor);
            }
            plan.workspaces.push(project);
        }
        let ordinary = dir.path().join("ordinary");
        init(&ordinary);
        std::fs::write(ordinary.join("README"), "ordinary sibling").unwrap();
        commit(&ordinary);
        plan.workspaces.push(sibling_checkout(
            &node,
            &path,
            &ordinary,
            Uuid::from_u128(3),
            Uuid::from_u128(33),
            "main",
        ));
        plan.services.push(Service::Postgres);
        plan.read_only_git = true;
        let stale_source = SourceIdentity {
            checkout_head: returned,
            ..source.clone()
        };
        let operation = Uuid::from_u128(88);
        let stale_plan = Workspaces::default();
        let mut owner = RecordedAuthority {
            current: Some(RecordedAuthority::assignment(&stale_source, &stale_plan)),
            supported: BTreeSet::from(["lfs_v1", "submodule_v1"]),
            ..RecordedAuthority::default()
        };
        // A returned worktree is not authority for its newly merged revision.
        assert!(
            owner
                .prepare_once(
                    operation,
                    &node,
                    RecordedAuthority::request(&path, &stale_source, &stale_plan),
                    &peer
                )
                .is_err()
        );
        assert!(
            owner
                .prepare_once(
                    operation,
                    &node,
                    RecordedAuthority::request(&path, &source, &plan),
                    &peer
                )
                .is_err()
        );
        assert_eq!(owner.starts, 0);
        let stale = node.verify_workspace_sources(attempt, &path, &stale_source, &plan, &peer);
        // With a stale matching supplemental plan, the preparation owner gets
        // typed evidence of the actual merge; that evidence is not a grant.
        let changed = node
            .verify_workspace_sources(attempt, &path, &stale_source, &stale_plan, &peer)
            .unwrap_err();
        assert_eq!(
            changed.downcast_ref::<SourceRevisionChanged>().unwrap(),
            &SourceRevisionChanged {
                approved: stale_source.clone(),
                checkout_head: source.checkout_head.clone(),
            }
        );
        assert!(stale.is_err());
        assert!(
            node.verify_workspace_sources(attempt, &path, &source, &Workspaces::default(), &peer)
                .is_err()
        );
        std::fs::write(path.join("unapproved"), "preserve this candidate too").unwrap();
        assert!(
            node.verify_workspace_sources(attempt, &path, &source, &plan, &peer)
                .is_err()
        );
        assert_eq!(
            std::fs::read(path.join("unapproved")).unwrap(),
            b"preserve this candidate too"
        );
        std::fs::remove_file(path.join("unapproved")).unwrap();
        // Explicit refreshed fixture grant binds the exact merged revision,
        // metadata, child pins, placement and permissions as one assignment.
        owner.current = Some(RecordedAuthority::assignment(&source, &plan));
        for feature in plan.required_features() {
            owner.supported.remove(feature);
            assert!(
                owner
                    .prepare_once(
                        operation,
                        &node,
                        RecordedAuthority::request(&path, &source, &plan),
                        &peer
                    )
                    .is_err()
            );
            owner.supported.insert(feature);
        }
        assert!(
            owner
                .prepare_once(
                    operation,
                    &node,
                    RecordedAuthority::request(&path, &source, &plan),
                    &peer
                )
                .unwrap()
        );
        assert!(
            !owner
                .prepare_once(
                    operation,
                    &node,
                    RecordedAuthority::request(&path, &source, &plan),
                    &peer
                )
                .unwrap()
        );
        drop(node);
        let node = crate::test_support::node(dir.path());
        assert!(
            !owner
                .prepare_once(
                    operation,
                    &node,
                    RecordedAuthority::request(&path, &source, &plan),
                    &peer
                )
                .unwrap()
        );
        assert_eq!(owner.starts, 1);
        // A formerly valid assignment must not become current again because a
        // receipt exists; changed placement/access still requires revalidation.
        let mut changed_plan = plan.clone();
        changed_plan.workspaces.last_mut().unwrap().access = Access::Write;
        assert!(
            owner
                .prepare_once(
                    operation,
                    &node,
                    RecordedAuthority::request(&path, &source, &changed_plan),
                    &peer
                )
                .is_err()
        );
        // Source preparation can accept the fresh exact revision without
        // replacing the candidate, replaying its merge or renewing its lease.
        let prepared = node
            .verify_workspace_sources(attempt, &path, &source, &plan, &peer)
            .unwrap();
        assert_eq!(
            prepared.len(),
            usize::from(assets) * (1 + usize::from(child_enabled))
        );
        assert_eq!(
            std::fs::read(path.join("returned-work")).unwrap(),
            b"keep these edits"
        );
        assert_eq!(git(&path, &["rev-parse", "HEAD"]), source.checkout_head);
        assert_eq!(std::fs::read(record(&path)).unwrap(), record_before);
        assert_eq!(plan.require_supported().is_err(), assets);
    }
}

#[test]
fn current_assignment_is_checked_before_and_after_manifest_transfer() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    init(&original);
    std::fs::write(original.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
    commit(&original);
    let (node, path, source) = trusted_checkout(dir.path(), &original, primary().repository_id);
    let inventory_bytes = serde_json::to_vec(&ScopedLfsManifest::new(
        &source,
        &LfsManifest { entries: vec![] },
    ))
    .unwrap();
    let bytes = inventory_bytes.as_slice();
    let descriptor = lfs(&source, bytes);
    let plan = Workspaces {
        primary_lfs_v1: Some(descriptor.clone()),
        ..Workspaces::default()
    };
    let owner = RecordedAuthority {
        current: Some(RecordedAuthority::assignment(&source, &plan)),
        supported: BTreeSet::from(["lfs_v1"]),
        ..RecordedAuthority::default()
    };
    let peer = RecordedPeer {
        expected: ManifestRequest {
            attempt: Uuid::from_u128(11),
            source: descriptor,
        },
        bytes: bytes.to_vec(),
    };
    struct DuringTransfer<'a> {
        peer: &'a RecordedPeer,
        action: &'a dyn Fn(),
        calls: std::cell::Cell<usize>,
    }
    impl ManifestTransport for DuringTransfer<'_> {
        fn fetch(&self, request: &ManifestRequest) -> Result<Vec<u8>> {
            self.calls.set(self.calls.get() + 1);
            let bytes = self.peer.fetch(request)?;
            (self.action)();
            Ok(bytes)
        }
    }
    let expire = || owner.now.set(20);
    let transfer = DuringTransfer {
        peer: &peer,
        action: &expire,
        calls: std::cell::Cell::new(0),
    };
    // Expiry during download cannot yield typed hydration inputs.
    let error = node
        .verify_authorized_workspace_sources(
            RecordedAuthority::request(&path, &source, &plan),
            &transfer,
            &owner,
        )
        .err()
        .unwrap();
    assert_eq!(
        error.to_string(),
        "workspace source authorization is not current"
    );
    assert_eq!(transfer.calls.get(), 1);
    // An expired or restored assignment is rejected before transfer as well.
    assert!(
        node.verify_authorized_workspace_sources(
            RecordedAuthority::request(&path, &source, &plan),
            &transfer,
            &owner
        )
        .is_err()
    );
    assert_eq!(transfer.calls.get(), 1);
    // Current authority does not excuse a checkout changed during transfer.
    owner.now.set(0);
    let change = || {
        std::fs::write(path.join("unapproved"), "retain candidate").unwrap();
    };
    let transfer = DuringTransfer {
        peer: &peer,
        action: &change,
        calls: std::cell::Cell::new(0),
    };
    assert!(
        node.verify_authorized_workspace_sources(
            RecordedAuthority::request(&path, &source, &plan),
            &transfer,
            &owner
        )
        .is_err()
    );
    assert_eq!(
        std::fs::read(path.join("unapproved")).unwrap(),
        b"retain candidate"
    );
    std::fs::remove_file(path.join("unapproved")).unwrap();
    // A clean new commit in flight also invalidates the old revision, even
    // though the assignment and manifest still agree with each other.
    let advance = || {
        std::fs::write(path.join("returned-work"), "new candidate").unwrap();
        commit(&path);
    };
    let transfer = DuringTransfer {
        peer: &peer,
        action: &advance,
        calls: std::cell::Cell::new(0),
    };
    let error = node
        .verify_authorized_workspace_sources(
            RecordedAuthority::request(&path, &source, &plan),
            &transfer,
            &owner,
        )
        .err()
        .unwrap();
    assert!(error.downcast_ref::<SourceRevisionChanged>().is_some());
    assert_eq!(
        std::fs::read(path.join("returned-work")).unwrap(),
        b"new candidate"
    );
}

#[test]
fn authority_diagnostics_are_sanitized_and_plain_assignments_need_no_extended_support() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    init(&original);
    std::fs::write(original.join("plain"), "ordinary Git").unwrap();
    commit(&original);
    let (node, path, source) = trusted_checkout(dir.path(), &original, primary().repository_id);
    let plan = Workspaces::default();
    let peer = RecordedSources(vec![]); // Plain tasks never request a manifest.
    let mut owner = RecordedAuthority {
        current: Some(RecordedAuthority::assignment(&source, &plan)),
        ..RecordedAuthority::default()
    };
    assert!(
        owner
            .prepare_once(
                Uuid::from_u128(88),
                &node,
                RecordedAuthority::request(&path, &source, &plan),
                &peer
            )
            .unwrap()
    );
    struct Denial;
    impl SourceAuthorization for Denial {
        fn check_current(&self, request: &WorkspaceSourceRequest<'_>) -> Result<()> {
            bail!(
                "private {} {}",
                request.primary.display(),
                ["grant", "secret"].concat()
            )
        }
    }
    let error = node
        .verify_authorized_workspace_sources(
            RecordedAuthority::request(&path, &source, &plan),
            &peer,
            &Denial,
        )
        .err()
        .unwrap();
    assert_eq!(
        format!("{error:#}"),
        "workspace source authorization is not current"
    );
}
