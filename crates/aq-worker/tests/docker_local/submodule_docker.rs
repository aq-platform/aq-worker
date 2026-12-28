//! M4 and M5 against a real, disposable Docker daemon (CI's `tests` job pulls
//! the pinned image): the exact child mounted read-only, then the export
//! replayed into the parent and committed without any child file. Runs when the `docker` CLI reaches a daemon; on CI (`CI` set)
//! an unavailable daemon fails the test instead of skipping it.
use aq_node_git::{
    test_support::{CHILD_A_BYTES, CHILD_B_BYTES, Central, at, config, git, remote},
    workspaces::{Workspaces, checkout_path, readonly_path},
};
use aq_sandbox_archive::{
    docker_engine::WorkspaceBindPaths,
    projects::{LaunchTrees, ReadOnlySources, without_children},
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

#[cfg(feature = "project_environments")]
#[path = "workspace_sources.rs"]
mod workspace_sources;

const IMAGE: &str =
    "ubuntu@sha256:008173c23f95b170204355c12626cb5a965d779a7e1283b09e9cffbb1bf33ca3";

fn daemon_available() -> bool {
    let ok = Command::new("docker")
        .args(["image", "inspect", IMAGE])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok && std::env::var_os("CI").is_some() {
        panic!("CI must provide a Docker daemon with {IMAGE} for the M4/M5 submodule test");
    }
    ok
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn docker_stdin(args: &[&str], input: &[u8]) {
    use std::io::Write as _;
    let mut child = Command::new("docker")
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    assert!(child.wait().unwrap().success(), "docker {args:?}");
}

fn docker_bytes(args: &[&str]) -> Vec<u8> {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(out.status.success(), "docker {args:?}");
    out.stdout
}

/// A returned file's bytes.
fn file(entries: &[aq_sandbox_archive::tar::TreeEntry], path: &str) -> Option<Vec<u8>> {
    entries.iter().find_map(|e| match e {
        aq_sandbox_archive::tar::TreeEntry::File { path: p, data, .. } if p == path => {
            Some(data.clone())
        }
        aq_sandbox_archive::tar::TreeEntry::SpoolFile { path: p, data, .. } if p == path => {
            use std::io::Read;
            let mut bytes = Vec::new();
            data.reader().unwrap().read_to_end(&mut bytes).unwrap();
            Some(bytes)
        }
        _ => None,
    })
}

/// The blob id `bytes` would have, without writing it anywhere.
fn blob_id(dir: &Path, bytes: &[u8]) -> String {
    let scratch = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(scratch.path(), bytes).unwrap();
    git(dir, &["hash-object", scratch.path().to_str().unwrap()])
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A parent "build": reads the child at its normal path, edits the parent,
/// writes output elsewhere, and proves it cannot modify the child.
const BUILD: &str = r#"set -eu
cd /aq/work
test -d deps/shared && test ! -e deps/shared/.git && test ! -e .git
mkdir -p out
cat a.txt deps/shared/shared.txt > out/build.txt
sha256sum deps/shared/shared.txt | cut -d' ' -f1 > out/child.sha256
printf 'parent edit\n' >> a.txt
if printf x > deps/shared/shared.txt 2>/dev/null; then echo child-writable; exit 3; fi
if touch deps/shared/new 2>/dev/null; then echo child-writable; exit 4; fi
if rm -f deps/shared/shared.txt 2>/dev/null && test ! -e deps/shared/shared.txt; then exit 5; fi
echo built
"#;

// Staging reports the remainder of the streaming allowance, independently of
// the legacy configured ceiling. Keep the same accounting in daemon-free tests.
fn stage_launch(primary: &Path, root: &Path, legacy_limit: u64) -> (Vec<Value>, u64, LaunchTrees) {
    let mut sources = ReadOnlySources::default();
    let mapping = WorkspaceBindPaths {
        worker_root: root.to_owned(),
        daemon_root: root.canonicalize().unwrap(),
    };
    let left = sources
        .stage(primary, legacy_limit, Some(&mapping), None)
        .unwrap();
    let mounts: Vec<Value> = sources.mounts().collect();
    let launch = LaunchTrees::collect(primary, left).unwrap();
    (mounts, u64::MAX - left, launch)
}

#[test]
fn staged_snapshot_bytes_use_streaming_allowance_with_spooled_files() {
    let dir = tempfile::tempdir().unwrap();
    let primary = dir.path().join("work");
    std::fs::create_dir(&primary).unwrap();
    std::fs::write(primary.join("home"), b"home").unwrap();
    let (_, bytes, _) = stage_launch(&primary, dir.path(), 1);
    assert_eq!(bytes, 0);

    let project = Uuid::from_u128(42);
    let repository = Uuid::from_u128(43);
    let head = "a".repeat(40);
    let plan = json!({"workspaces": [{
        "project_id": project, "project_revision": 1, "binding_generation": 1,
        "access": "read", "checkout_head": head,
        "endpoint": format!("/v1/git/workspaces/{project}/{repository}"),
        "repository_id": repository, "base": head,
        "task_ref": "refs/heads/aq/staging", "lease": null,
        "update_from_main": false
    }]});
    std::fs::write(
        primary.with_extension("workspaces.json"),
        serde_json::to_vec(&plan).unwrap(),
    )
    .unwrap();
    let checkout = checkout_path(&primary, project);
    std::fs::create_dir_all(&checkout).unwrap();
    let payload = vec![7; 32 * 1024];
    std::fs::write(checkout.join("dependency"), &payload).unwrap();
    let (mounts, bytes, launch) = stage_launch(&primary, dir.path(), 1);
    assert_eq!(bytes, payload.len() as u64);
    assert_eq!(mounts.len(), 1);
    assert_eq!(mounts[0]["ReadOnly"], true);
    assert!(
        launch.siblings.is_empty(),
        "read-only projects are input-only"
    );
    assert_eq!(
        std::fs::read(readonly_path(&primary, project).join("dependency")).unwrap(),
        payload
    );
    assert!(
        launch
            .home
            .iter()
            .any(|entry| matches!(entry, aq_sandbox_archive::tar::TreeEntry::SpoolFile { .. }))
    );
}

struct Sandbox {
    name: String,
    volume: String,
}

impl Sandbox {
    /// Create (not start) a container the way docker-local does: the work
    /// volume at /aq/work, the staged read-only mounts, the home uploaded
    /// into the created container before start.
    fn create(name: &str, primary: &Path, root: &Path) -> (Self, Value, u64, LaunchTrees) {
        Self::create_running(name, primary, root, BUILD)
    }
    fn create_running(
        name: &str,
        primary: &Path,
        root: &Path,
        script: &str,
    ) -> (Self, Value, u64, LaunchTrees) {
        Self::create_with_image(name, primary, root, script, IMAGE)
    }
    fn create_with_image(
        name: &str,
        primary: &Path,
        root: &Path,
        script: &str,
        image: &str,
    ) -> (Self, Value, u64, LaunchTrees) {
        let budget = 1 << 23;
        let (mounts, snapshot_bytes, launch) = stage_launch(primary, root, budget);
        let volume = format!("{name}-work");
        let sandbox = Self {
            name: name.into(),
            volume,
        };
        docker(&["volume", "create", &sandbox.volume]);
        let mut args = vec![
            "create".to_owned(),
            "--pull=never".into(),
            format!("--name={name}"),
            "--network=none".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            "--workdir=/aq/work".into(),
            "--mount".into(),
            format!("type=volume,src={},dst=/aq/work", sandbox.volume),
        ];
        for mount in &mounts {
            assert_eq!(mount["Type"], "bind");
            assert_eq!(mount["ReadOnly"], true);
            args.push("--mount".into());
            args.push(format!(
                "type=bind,src={},dst={},readonly",
                mount["Source"].as_str().unwrap(),
                mount["Target"].as_str().unwrap()
            ));
        }
        args.extend([
            "--user=0:0".into(),
            "--entrypoint=/bin/sh".into(),
            image.into(),
            "-c".into(),
            script.into(),
        ]);
        docker(&args.iter().map(String::as_str).collect::<Vec<_>>());
        let archive =
            aq_sandbox_archive::tar::tree_archive("aq/work", &launch.upload_home()).unwrap();
        docker_stdin(&["cp", "-", &format!("{name}:/")], &archive);
        (sandbox, json!(mounts), snapshot_bytes, launch)
    }
    fn run(&self) -> String {
        docker(&["start", "--attach", &self.name])
    }
    fn inspect_mounts(&self) -> Value {
        serde_json::from_str(&docker(&[
            "inspect",
            "--format",
            "{{json .Mounts}}",
            &self.name,
        ]))
        .unwrap()
    }
    fn work_archive(&self) -> Vec<u8> {
        docker_bytes(&["cp", &format!("{}:/aq/work", self.name), "-"])
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.name])
            .output();
        let _ = Command::new("docker")
            .args(["volume", "rm", "-f", &self.volume])
            .output();
    }
}

#[test]
fn real_docker_mounts_exact_child_read_only_under_parent_and_attempts_tear_down_independently() {
    if !daemon_available() {
        eprintln!("skipped: no Docker daemon with {IMAGE} (CI runs this test)");
        return;
    }
    let plans: Arc<Mutex<HashMap<Uuid, Workspaces>>> = Arc::default();
    let served = plans.clone();
    let central = Central::start_with(axum::Router::new().route(
        "/v1/git/grants/{attempt}/workspaces",
        axum::routing::get(
            move |axum::extract::Path(attempt): axum::extract::Path<Uuid>| async move {
                axum::Json(
                    served
                        .lock()
                        .unwrap()
                        .get(&attempt)
                        .cloned()
                        .unwrap_or_default(),
                )
            },
        ),
    ));
    let fixture = central.submodule_fixture();
    let state = tempfile::tempdir().unwrap();
    let root = state.path().to_path_buf();
    let node = config(&root).node(remote(&central));
    let (parent, child_project, child_repository) =
        (Uuid::from_u128(7), Uuid::from_u128(31), Uuid::from_u128(32));
    let attempts = [
        (
            Uuid::from_u128(401),
            fixture.parent_a.clone(),
            fixture.child_a.clone(),
        ),
        (
            Uuid::from_u128(402),
            fixture.parent_b.clone(),
            fixture.child_b.clone(),
        ),
    ];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut primaries: Vec<PathBuf> = Vec::new();
    for (i, (attempt, parent_commit, gitlink)) in attempts.iter().enumerate() {
        let primary = at(&root, attempt.as_u128());
        let mut grant = central.grant(&format!("m4-parent-{i}"), None);
        grant.base = parent_commit.clone();
        let plan = Workspaces {
            workspaces: vec![fixture.child(
                child_project,
                child_repository,
                parent,
                parent_commit,
                gitlink,
            )],
            ..Workspaces::default()
        };
        plans.lock().unwrap().insert(*attempt, plan);
        runtime.block_on(async {
            node.start(*attempt, primary.clone(), grant).await.unwrap();
            node.start_siblings(*attempt, &primary, Duration::from_secs(30), true)
                .await
                .unwrap();
        });
        primaries.push(primary);
    }
    let tag = Uuid::new_v4().simple().to_string();
    let runtime_name = docker(&["info", "--format", "{{.DefaultRuntime}}"])
        .trim()
        .to_owned();
    let server_version = docker(&["version", "--format", "{{.Server.Version}}"])
        .trim()
        .to_owned();
    // Both attempts' sandboxes exist at once, on different child revisions.
    let (first, first_mounts, first_bytes, first_launch) =
        Sandbox::create(&format!("aq-m4-{tag}-a"), &primaries[0], &root);
    let (second, second_mounts, second_bytes, _) =
        Sandbox::create(&format!("aq-m4-{tag}-b"), &primaries[1], &root);
    assert!(first.run().contains("built"));
    assert!(second.run().contains("built"));

    // Docker's own view of the mount.
    let inspected = first.inspect_mounts();
    let child = inspected
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["Destination"] == "/aq/work/deps/shared")
        .expect("child mounted at the parent's gitlink path");
    assert_eq!(child["Type"], "bind");
    assert_eq!(child["RW"], false);
    let snapshot = readonly_path(&primaries[0], child_project);
    assert_eq!(
        Path::new(child["Source"].as_str().unwrap()),
        snapshot.canonicalize().unwrap()
    );
    assert!(inspected.as_array().unwrap().iter().all(|m| {
        let source = m["Source"].as_str().unwrap_or_default();
        !source.contains("/repositories") && !source.ends_with(".git")
    }));

    // Copy-back: Docker returns the child's files with /aq/work; they never
    // reach the parent, whose edits and output do.
    let raw = first.work_archive();
    let returned = aq_sandbox_archive::tar::read_workspace_tree(&raw, 1 << 22, true).unwrap();
    let mounted_file = file(&returned, "deps/shared/shared.txt");
    let built = file(&returned, "out/build.txt").unwrap();
    assert!(built.ends_with(CHILD_A_BYTES), "the build read child A");
    let hash = String::from_utf8(file(&returned, "out/child.sha256").unwrap()).unwrap();
    assert_eq!(hash.trim(), sha256(CHILD_A_BYTES));
    let returned_m5 = returned.clone();
    let kept = without_children(&primaries[0], None, returned).unwrap();
    let changed = first_launch.copy_back(&primaries[0], &kept, &[]).unwrap();
    assert!(
        changed.iter().all(|p| !p.starts_with("deps/")),
        "{changed:?}"
    );
    assert!(changed.contains(&"a.txt".to_owned()));
    let status = git(
        &primaries[0],
        &["status", "--porcelain", "--ignore-submodules=none"],
    );
    assert!(
        !status.contains("deps/shared"),
        "gitlink unchanged: {status}"
    );
    assert!(
        status.contains("a.txt") && status.contains("out/"),
        "{status}"
    );

    // M5 replay: the same export without the mounted content gives the same
    // parent-only diff, and the committed parent keeps exactly gitlink A.
    let omitted: Vec<_> = (returned_m5.iter())
        .filter(|e| !e.path().starts_with("deps/shared/"))
        .cloned()
        .collect();
    let kept = without_children(&primaries[0], None, omitted).unwrap();
    assert_eq!(
        first_launch.copy_back(&primaries[0], &kept, &[]).unwrap(),
        changed
    );
    let (_, pushed) = runtime
        .block_on(node.finish(primaries[0].clone(), "AQ attempt m5".into()))
        .unwrap();
    let aq_node_git::Pushed::Pushed { commit, .. } = pushed else {
        panic!("parent result not pushed")
    };
    assert_eq!(
        git(&primaries[0], &["ls-tree", &commit, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", fixture.child_a)
    );
    assert_eq!(
        git(
            &primaries[0],
            &["rev-parse", &format!("{commit}:.gitmodules")]
        ),
        fixture.modules_blob
    );
    let reached = git(&primaries[0], &["rev-list", "--objects", &commit]);
    for bytes in [CHILD_A_BYTES, CHILD_B_BYTES] {
        let blob = blob_id(&primaries[0], bytes);
        assert!(
            !reached.contains(&blob),
            "a child file entered the parent's objects"
        );
    }
    assert!(
        git(&primaries[0], &["ls-tree", "-r", "--name-only", &commit]).contains("out/build.txt")
    );

    // The live checkpoint reads a running sandbox: record what that export
    // returns for the mount, and that it filters to the same parent tree.
    let (live, _, _, _) = Sandbox::create_running(
        &format!("aq-m4-{tag}-live"),
        &primaries[0],
        &root,
        "exec sleep 300",
    );
    docker(&["start", &live.name]);
    let raw = live.work_archive();
    let running = aq_sandbox_archive::tar::read_workspace_tree(&raw, 1 << 22, true).unwrap();
    let running_mounted_file = file(&running, "deps/shared/shared.txt");
    if let Some(bytes) = &running_mounted_file {
        assert_eq!(bytes, CHILD_A_BYTES);
    }
    let kept = without_children(&primaries[0], None, running).unwrap();
    assert!(kept.iter().all(|e| !e.path().starts_with("deps/shared/")));
    drop(live);

    // Teardown of the first attempt leaves the second usable.
    drop(first);
    runtime.block_on(node.end_siblings(&primaries[0])).unwrap();
    assert!(!checkout_path(&primaries[0], child_project).exists());
    let rerun = second.run();
    assert!(rerun.contains("built"), "{rerun}");
    let raw = second.work_archive();
    let returned = aq_sandbox_archive::tar::read_workspace_tree(&raw, 1 << 22, true).unwrap();
    let hash = String::from_utf8(file(&returned, "out/child.sha256").unwrap()).unwrap();
    assert_eq!(hash.trim(), sha256(CHILD_B_BYTES));
    let second_child = checkout_path(&primaries[1], child_project);
    assert_eq!(git(&second_child, &["rev-parse", "HEAD"]), fixture.child_b);
    drop(second);
    runtime.block_on(node.end_siblings(&primaries[1])).unwrap();

    let evidence = json!({
        "evidence": "m4-real-docker",
        "image": IMAGE,
        "inspect_mounts_first": inspected,
        "staged_mounts": {"first": first_mounts, "second": second_mounts},
        "expanded_snapshot_bytes": {"first": first_bytes, "second": second_bytes},
        "child_sha256": {"A": sha256(CHILD_A_BYTES), "B": sha256(CHILD_B_BYTES)},
        "child_oids": {"A": fixture.child_a, "B": fixture.child_b},
        "docker_returned_mounted_child_file": mounted_file.is_some(),
        "parent_changes": changed,
        "m5": {
            "runtime": runtime_name,
            "server_version": server_version,
            "stopped_export_included_mounted_child_file": mounted_file.is_some(),
            "running_export_included_mounted_child_file": running_mounted_file.is_some(),
            "parent_commit": commit,
            "gitlink": fixture.child_a,
            "child_blobs_in_parent_objects": 0,
        },
    });
    println!("{evidence}");
    if let Some(dir) = std::env::var_os("AQ_EVIDENCE_DIR") {
        std::fs::write(
            Path::new(&dir).join("m4-real-docker.json"),
            serde_json::to_vec_pretty(&evidence).unwrap(),
        )
        .unwrap();
    }
}

/// M6 against a real, disposable Docker daemon (runs on CI where Docker with
/// the pinned Ubuntu image is available; skips locally without a daemon):
/// applies one authorized A -> C pin update (delivered squash C, with B on
/// child main and T on an unverified task branch), mounts C read-only alongside
/// a byte-identical second pin, runs a parent build observing C, copies back,
/// commits and pushes only the parent, and proves zero child blobs or pushes.
#[test]
fn real_docker_m6_pin_update_mounts_delivered_squash_c_and_preserves_second_pin_and_gitmodules() {
    use aq_node_git::test_support::{
        CHILD_C_BYTES, CHILD_D_BYTES, CHILD_TASK_TIP_BYTES, SECOND_PIN_BYTES,
    };

    if !daemon_available() {
        eprintln!("skipped: no Docker daemon with {IMAGE} (CI runs this test)");
        return;
    }
    let plans: Arc<Mutex<HashMap<Uuid, Workspaces>>> = Arc::default();
    let served = plans.clone();
    let central = Central::start_with(axum::Router::new().route(
        "/v1/git/grants/{attempt}/workspaces",
        axum::routing::get(
            move |axum::extract::Path(attempt): axum::extract::Path<Uuid>| async move {
                axum::Json(
                    served
                        .lock()
                        .unwrap()
                        .get(&attempt)
                        .cloned()
                        .unwrap_or_default(),
                )
            },
        ),
    ));
    let fixture = central.submodule_pin_update_fixture();
    central.reject_gitlink_and_modules_changes();
    let state = tempfile::tempdir().unwrap();
    let root = state.path().to_path_buf();
    let node = config(&root).node(remote(&central));
    let (parent_repo, child_project, child_repo, second_project, second_repo) = (
        Uuid::from_u128(7),
        Uuid::from_u128(31),
        Uuid::from_u128(32),
        Uuid::from_u128(41),
        Uuid::from_u128(42),
    );
    let attempt = Uuid::from_u128(601);
    let primary = at(&root, attempt.as_u128());
    let grant = central.grant("m6-docker-parent", None);
    let envelope = fixture.envelope(
        (Uuid::from_u128(7601), attempt),
        (parent_repo, 1),
        (child_repo, 2),
        Uuid::from_u128(9601),
    );
    let plan = Workspaces {
        workspaces: vec![
            fixture.updated_child(
                (child_project, child_repo, 2),
                (parent_repo, &fixture.parent_a),
                (&fixture.child_a, &fixture.child_c),
            ),
            fixture.second_child(second_project, second_repo, parent_repo, &fixture.parent_a),
        ],
        submodule_pin_update_v1: Some(envelope),
        ..Workspaces::default()
    };
    plans.lock().unwrap().insert(attempt, plan);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        node.start(attempt, primary.clone(), grant).await.unwrap();
        node.start_siblings(attempt, &primary, Duration::from_secs(30), true)
            .await
            .unwrap();
    });

    let script = r#"set -eu
cd /aq/work
test -d deps/shared && test ! -e deps/shared/.git && test ! -e .git
test -d deps/other && test ! -e deps/other/.git
mkdir -p out
cat a.txt deps/shared/shared.txt deps/other/other.txt > out/build.txt
sha256sum deps/shared/shared.txt | cut -d' ' -f1 > out/child.sha256
sha256sum deps/other/other.txt | cut -d' ' -f1 > out/second.sha256
printf 'parent rebuilt for C\n' >> a.txt
if printf x > deps/shared/shared.txt 2>/dev/null; then echo child-writable; exit 3; fi
if printf x > deps/other/other.txt 2>/dev/null; then echo second-writable; exit 4; fi
echo built-m6
"#;
    let tag = Uuid::new_v4().simple().to_string();
    let (sandbox, _, _, launch) =
        Sandbox::create_running(&format!("aq-m6-{tag}"), &primary, &root, script);
    assert!(sandbox.run().contains("built-m6"));

    let raw = sandbox.work_archive();
    let returned = aq_sandbox_archive::tar::read_workspace_tree(&raw, 1 << 22, true).unwrap();
    let child_hash = String::from_utf8(file(&returned, "out/child.sha256").unwrap()).unwrap();
    assert_eq!(child_hash.trim(), sha256(CHILD_C_BYTES));
    let second_hash = String::from_utf8(file(&returned, "out/second.sha256").unwrap()).unwrap();
    assert_eq!(second_hash.trim(), sha256(SECOND_PIN_BYTES));
    let kept = without_children(&primary, None, returned).unwrap();
    launch.copy_back(&primary, &kept, &[]).unwrap();

    let (_, pushed) = runtime
        .block_on(node.finish(primary.clone(), "AQ attempt m9a".into()))
        .unwrap();
    let aq_node_git::Pushed::Pushed { commit, .. } = pushed else {
        panic!("parent result not pushed");
    };
    assert_eq!(
        git(&primary, &["ls-tree", &commit, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", fixture.child_a)
    );
    assert_eq!(
        git(
            &primary,
            &["ls-files", "--stage", "--", ":(literal)deps/shared"]
        ),
        format!("160000 {} 0\tdeps/shared", fixture.child_c)
    );
    assert!(git(&primary, &["show", &format!("{commit}:a.txt")]).contains("parent rebuilt for C"));
    assert_eq!(
        git(&primary, &["ls-tree", &commit, "deps/other"]),
        format!("160000 commit {}\tdeps/other", fixture.second_pin)
    );
    assert_eq!(
        git(&primary, &["rev-parse", &format!("{commit}:.gitmodules")]),
        fixture.modules_blob
    );
    let reached = git(&primary, &["rev-list", "--objects", &commit]);
    for bytes in [
        CHILD_A_BYTES,
        CHILD_B_BYTES,
        CHILD_TASK_TIP_BYTES,
        CHILD_C_BYTES,
        CHILD_D_BYTES,
        SECOND_PIN_BYTES,
    ] {
        assert!(
            !reached.contains(&blob_id(&primary, bytes)),
            "child blob entered parent Git objects"
        );
    }
    assert!(central.child_pushes().is_empty());
    drop(sandbox);
    runtime.block_on(node.end_siblings(&primary)).unwrap();
    let evidence = json!({
        "evidence": "m6-real-docker",
        "image": IMAGE,
        "parent_commit": commit,
        "old_pin_a": fixture.child_a,
        "delivered_pin_c": fixture.child_c,
        "second_pin": fixture.second_pin,
        "modules_blob": fixture.modules_blob,
        "child_sha256_observed": child_hash.trim(),
        "child_pushes": 0,
    });
    println!("{evidence}");
}

/// P50 against a real daemon: under the sandbox's memory limit, a child of the harness that
/// allocates past it is killed, and the harness lives on to read its failure.
#[test]
fn real_docker_oom_kills_the_harness_child_not_the_harness() {
    if !daemon_available() {
        return;
    }
    // The harness (the runner's direct child) starts a build that waits until the guard
    // raised its score, then allocates without bound; the harness reports how it ended.
    let runner = r#"bash -c '
bash -c "for i in \$(seq 600); do read a < /proc/self/oom_score_adj; [ \"\$a\" = 1000 ] && break; sleep 0.1; done; tail /dev/zero"
echo "harness alive, build exit $?"'
rc=$?
exit "$rc""#;
    let script = aq_sandbox_archive::oom::protect(runner);
    let out = docker(&[
        "run",
        "--rm",
        "--pull=never",
        "--memory=64m",
        "--memory-swap=64m",
        "--user=1000:1000",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        IMAGE,
        "/bin/bash",
        "-c",
        &script,
    ]);
    assert!(out.contains("harness alive, build exit 137"), "{out}");
}
