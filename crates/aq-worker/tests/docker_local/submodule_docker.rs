//! M4 against a real, disposable Docker daemon (CI's `tests` job pulls the
//! pinned image). Runs when the `docker` CLI reaches a daemon; on CI (`CI` set)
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
        panic!("CI must provide a Docker daemon with {IMAGE} for the M4 mount test");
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
        _ => None,
    })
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

struct Sandbox {
    name: String,
    volume: String,
}

impl Sandbox {
    /// Create (not start) a container the way docker-local does: the work
    /// volume at /aq/work, the staged read-only mounts, the home uploaded
    /// into the created container before start.
    fn create(name: &str, primary: &Path, root: &Path) -> (Self, Value, u64, LaunchTrees) {
        let budget = 1 << 20;
        let mut sources = ReadOnlySources::default();
        let mapping = WorkspaceBindPaths {
            worker_root: root.to_owned(),
            daemon_root: root.canonicalize().unwrap(),
        };
        let left = sources
            .stage(primary, budget, Some(&mapping), None)
            .unwrap();
        let mounts: Vec<Value> = sources.mounts().collect();
        let launch = LaunchTrees::collect(primary, left).unwrap();
        let volume = format!("{name}-work");
        docker(&["volume", "create", &volume]);
        let mut args = vec![
            "create".to_owned(),
            "--pull=never".into(),
            format!("--name={name}"),
            "--network=none".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            "--workdir=/aq/work".into(),
            "--mount".into(),
            format!("type=volume,src={volume},dst=/aq/work"),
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
        args.extend([IMAGE.into(), "/bin/sh".into(), "-c".into(), BUILD.into()]);
        docker(&args.iter().map(String::as_str).collect::<Vec<_>>());
        let archive =
            aq_sandbox_archive::tar::tree_archive("aq/work", &launch.upload_home()).unwrap();
        docker_stdin(&["cp", "-", &format!("{name}:/")], &archive);
        let sandbox = Self {
            name: name.into(),
            volume,
        };
        (sandbox, json!(mounts), budget - left, launch)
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
