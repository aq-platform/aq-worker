//! X4 uses the native source transport with a loopback peer and distinct bare
//! repositories. The Docker leg adds physical mounts, builds and archive replay.
use super::*;
use aq_node_git::{
    Grant, Node, Pushed,
    lfs::{HydratedLfsSources, LfsPreparation, objects},
    test_support::{SubmoduleFixture, node_with},
    workspaces::{Access, LfsEntry, LfsManifest, LfsSource, Project, SourceIdentity},
};
use axum::{
    Json, Router,
    extract::{Path as Route, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use std::{collections::BTreeSet, fs, time::Instant};

const ASSET: &str = "design/brand logo.bin";
const CHILD: Uuid = Uuid::from_u128(32);
const CHILD_PROJECT: Uuid = Uuid::from_u128(31);
const ORDINARY: Uuid = Uuid::from_u128(42);
const ORDINARY_PROJECT: Uuid = Uuid::from_u128(41);
const PARENT_PROJECT: Uuid = Uuid::from_u128(6);
const VERSION_ONE_SIZE: u64 = 256 * 4096;

#[derive(Clone)]
struct Asset {
    entry: LfsEntry,
    manifest: Vec<u8>,
    payload: axum::body::Bytes,
}

#[derive(Default)]
struct Exchange {
    plans: HashMap<Uuid, Workspaces>,
    assets: HashMap<String, Asset>,
    reads: Vec<(Uuid, u64)>,
    authorized: Vec<Uuid>,
}

type Peer = Arc<Mutex<Exchange>>;

fn authenticated(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .is_some_and(|v| v == "Bearer node-secret")
}

async fn supplemental(
    State(peer): State<Peer>,
    Route(attempt): Route<Uuid>,
    headers: HeaderMap,
) -> Response {
    if !authenticated(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match peer.lock().unwrap().plans.get(&attempt) {
        Some(plan) => Json(plan.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn source(
    State(peer): State<Peer>,
    Route((attempt, member)): Route<(Uuid, String)>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let refused = StatusCode::FORBIDDEN;
    if !authenticated(&headers)
        || headers
            .get("aq-source-api-version")
            .is_none_or(|v| v != "1")
        || request["attempt"] != json!(attempt)
    {
        return refused.into_response();
    }
    let mut state = peer.lock().unwrap();
    let Some(descriptor) = state.plans.get(&attempt).and_then(|plan| {
        plan.workspaces
            .iter()
            .find_map(|project| project.lfs_v1.clone())
    }) else {
        return refused.into_response();
    };
    let asset = state.assets[&descriptor.checkout_head].clone();
    let source = json!(descriptor.identity());
    let object = json!({"sha256": asset.entry.sha256, "size": asset.entry.size});
    let (kind, bytes) = match member.as_str() {
        "manifest" if request == json!({"attempt": attempt, "source": descriptor}) => {
            ("application/octet-stream", asset.manifest.into())
        }
        "authorize"
            if request
                == json!({"attempt": attempt, "source": source,
                                         "objects": [object], "missing": []}) =>
        {
            state.authorized.push(attempt);
            let reply = json!({"attempt": attempt, "source": source,
                               "sha256": asset.entry.sha256, "size": asset.entry.size});
            (
                "application/json",
                serde_json::to_vec(&reply).unwrap().into(),
            )
        }
        "object"
            if request
                == json!({"attempt": attempt, "source": source,
                                      "missing": [object]}) =>
        {
            state.reads.push((attempt, asset.entry.size));
            ("application/octet-stream", asset.payload)
        }
        _ => return refused.into_response(),
    };
    (
        [
            ("aq-source-api-version", "1"),
            ("cache-control", "no-store"),
            ("content-type", kind),
        ],
        bytes,
    )
        .into_response()
}

fn bare(central: &Central, repository: Uuid) -> PathBuf {
    let root = central.dir.path();
    let name = format!("{repository}.git");
    git(root, &["init", "-q", "--bare", "-b", "main", &name]);
    let path = root.join(name);
    git(&path, &["config", "uploadpack.allowFilter", "true"]);
    git(&path, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    path
}

fn seed_assets(central: &Central, peer: &Peer, runtime: &Path) -> SubmoduleFixture {
    let root = central.dir.path();
    let child = root.join("child");
    let child_bare = bare(central, CHILD);
    git(
        root,
        &["clone", "-q", child_bare.to_str().unwrap(), "child"],
    );
    fs::create_dir(child.join("design")).unwrap();
    fs::write(
        child.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    // Select the real, pinned clean filter through an absolute executable path.
    let clean = format!("{} clean -- %f", runtime.join("bin/git-lfs").display());
    git(&child, &["config", "filter.lfs.clean", &clean]);
    git(&child, &["config", "filter.lfs.required", "true"]);
    let mut payload: Vec<u8> = (0..=255).cycle().take(VERSION_ONE_SIZE as usize).collect();
    let commit = |message: &str, payload: &[u8]| {
        fs::write(child.join(ASSET), payload).unwrap();
        git(&child, &["add", "--all"]);
        git(&child, &["commit", "-qm", message]);
        let head = git(&child, &["rev-parse", "HEAD"]);
        let entry = LfsEntry {
            path: ASSET.into(),
            mode: "100644".into(),
            blob_oid: git(&child, &["rev-parse", &format!("HEAD:{ASSET}")]),
            sha256: sha256(payload),
            size: payload.len() as u64,
        };
        assert_eq!(
            git(&child, &["cat-file", "blob", &entry.blob_oid]),
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}",
                entry.sha256, entry.size
            )
        );
        let manifest = serde_json::to_vec(&LfsManifest {
            entries: vec![entry.clone()],
        })
        .unwrap();
        peer.lock().unwrap().assets.insert(
            head.clone(),
            Asset {
                entry,
                manifest,
                payload: Vec::from(payload).into(),
            },
        );
        head
    };
    let child_a = commit("child A", &payload);
    payload.extend_from_slice(b"revision 2");
    let child_b = commit("child B", &payload);
    payload.truncate(VERSION_ONE_SIZE as usize);
    let child_revert = commit("child reverts asset", &payload);
    // Main has different bytes from the requested A. Retain the descendant
    // revert on a separate branch to test sharing at a different exact commit.
    git(
        &child,
        &[
            "push",
            "-q",
            "origin",
            &format!("{child_b}:refs/heads/main"),
            "HEAD:refs/heads/revert",
        ],
    );

    let ordinary_bare = bare(central, ORDINARY);
    git(
        root,
        &["clone", "-q", ordinary_bare.to_str().unwrap(), "ordinary"],
    );
    let ordinary = root.join("ordinary");
    fs::write(ordinary.join("README"), b"ordinary sibling\n").unwrap();
    git(&ordinary, &["add", "README"]);
    git(&ordinary, &["commit", "-qm", "ordinary"]);
    git(&ordinary, &["push", "-q", "origin", "HEAD:main"]);

    let parent = root.join("seed");
    fs::write(parent.join(".gitmodules"),
              b"[submodule \"shared\"]\n\tpath = deps/shared\n\turl = https://example.invalid/child.git\n").unwrap();
    git(&parent, &["add", ".gitmodules"]);
    let pin = |oid: &str, branch: &str| {
        git(
            &parent,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{oid},deps/shared"),
            ],
        );
        git(&parent, &["commit", "-qm", branch]);
        git(
            &parent,
            &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
        );
        git(&parent, &["rev-parse", "HEAD"])
    };
    let parent_a = pin(&child_a, "main");
    let parent_b = pin(&child_revert, "parent-revert");
    pin(&child_b, "parent-revision-2");
    SubmoduleFixture {
        child_a,
        child_b: child_revert,
        parent_a,
        parent_b,
        modules_blob: git(&parent, &["rev-parse", "HEAD:.gitmodules"]),
    }
}

struct Slot {
    id: Uuid,
    primary: PathBuf,
    grant: Grant,
    plan: Workspaces,
    asset: Asset,
}
impl Slot {
    fn new(
        central: &Central,
        exchange: &Peer,
        fixture: &SubmoduleFixture,
        root: &Path,
        git: (&str, &str),
        task: &str,
    ) -> Self {
        let id = Uuid::new_v4();
        let mut grant = central.grant(task, None);
        grant.base = git.0.into();
        let mut child = fixture.child(CHILD_PROJECT, CHILD, grant.repository_id, git.0, git.1);
        let ordinary_head =
            super::git(&central.dir.path().join("ordinary"), &["rev-parse", "HEAD"]);
        let ordinary = Project {
            project_id: ORDINARY_PROJECT,
            project_revision: 1,
            binding_generation: 1,
            access: Access::Read,
            checkout_head: ordinary_head.clone(),
            lfs_v1: None,
            submodule_v1: None,
            git: Grant {
                endpoint: format!("/v1/git/workspaces/{ORDINARY_PROJECT}/{ORDINARY}"),
                repository_id: ORDINARY,
                base: ordinary_head,
                task_ref: "refs/heads/aq/ordinary".into(),
                lease: None,
                update_from_main: false,
                allow_merge: false,
                optional_history: false,
                branches: Default::default(),
            },
        };
        let mut peer = exchange.lock().unwrap();
        let asset = peer.assets[git.1].clone();
        child.lfs_v1 = Some(LfsSource {
            repository_id: CHILD,
            binding_generation: child.binding_generation,
            checkout_head: git.1.into(),
            manifest_sha256: sha256(&asset.manifest),
            manifest_size: asset.manifest.len() as u64,
        });
        let plan = Workspaces {
            workspaces: vec![child, ordinary],
            ..Workspaces::default()
        };
        peer.plans.insert(id, plan.clone());
        central.grants.lock().unwrap().insert(id, grant.clone());
        Self {
            id,
            primary: at(&root.join(task), id.as_u128()),
            grant,
            plan,
            asset,
        }
    }

    async fn hydrate(&self, node: &Node, reject: bool) -> anyhow::Result<HydratedLfsSources> {
        let size = self.asset.entry.size;
        let budget = if reject { 3 * size - 1 } else { 8 << 20 };
        node.prepare_workspace_sources(
            LfsPreparation {
                attempt: self.id,
                project_id: PARENT_PROJECT,
                primary: self.primary.clone(),
                source: SourceIdentity {
                    repository_id: self.grant.repository_id,
                    binding_generation: 1,
                    checkout_head: self.grant.base.clone(),
                },
                remaining: Duration::from_secs(30),
                required: true,
            },
            move |usage| {
                assert_eq!(usage.unique_cache_bytes, size);
                assert_eq!(usage.working_bytes, size);
                assert_eq!(usage.sandbox_expansion_bytes, size);
                let reserve = usage.required_disk_bytes(0)?;
                anyhow::ensure!(
                    reserve <= budget,
                    "fixture disk budget refused {reserve} bytes"
                );
                Ok(())
            },
        )
        .await
        .map(|result| result.expect("combined plan requires LFS"))
    }

    fn pin(&self) -> &str {
        &self.plan.workspaces[0].checkout_head
    }

    fn assert_bytes(&self) {
        let child = checkout_path(&self.primary, CHILD_PROJECT);
        assert_eq!(git(&child, &["rev-parse", "HEAD"]), self.pin());
        assert!(fs::read(child.join(ASSET)).unwrap() == self.asset.payload);
        let ordinary = checkout_path(&self.primary, ORDINARY_PROJECT);
        assert_eq!(
            fs::read(ordinary.join("README")).unwrap(),
            b"ordinary sibling\n"
        );
        assert_eq!(git(&ordinary, &["status", "--porcelain"]), "");
    }

    fn assert_parent(&self, oid: &str, modules: &str) {
        assert_eq!(
            git(&self.primary, &["ls-tree", oid, "deps/shared"]),
            format!("160000 commit {}\tdeps/shared", self.pin())
        );
        assert_eq!(
            git(&self.primary, &["rev-parse", &format!("{oid}:.gitmodules")]),
            modules
        );
        let objects = git(&self.primary, &["rev-list", "--objects", oid]);
        for blob in [
            self.asset.entry.blob_oid.clone(),
            blob_id(&self.primary, &self.asset.payload),
        ] {
            assert!(
                !objects.contains(&blob),
                "child asset leaked into parent history"
            );
        }
    }
}

fn allocated_bytes(path: &Path) -> u64 {
    let out = Command::new("du")
        .args(["-s", "-B1"])
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn peak_rss_bytes() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let high = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .unwrap();
    high.split_whitespace()
        .next()
        .unwrap()
        .parse::<u64>()
        .unwrap()
        * 1024
}

fn child_peak_rss_bytes() -> u64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) },
        0
    );
    usage.ru_maxrss as u64 * 1024
}

fn phase_evidence(peer: &Peer, slot: &Slot, root: &Path, start: Instant) -> Value {
    let peer = peer.lock().unwrap();
    let counts = peer.reads.iter().filter(|(attempt, _)| *attempt == slot.id);
    json!({
        "restore_ms": start.elapsed().as_millis(),
        "worker_allocated_disk_bytes": allocated_bytes(root),
        "qualification_process_peak_rss_bytes": peak_rss_bytes(),
        "largest_reaped_child_peak_rss_bytes": child_peak_rss_bytes(),
        "object_transfers": counts.clone().count(),
        "object_bytes": counts.map(|(_, size)| size).sum::<u64>(),
        "authorizations": peer.authorized.iter().filter(|attempt| **attempt == slot.id).count(),
        "child_oid": slot.pin(),
        "asset_bytes": slot.asset.entry.size,
        "asset_sha256": slot.asset.entry.sha256,
    })
}

fn run(image: Option<&str>, runtime: &Path) -> Value {
    let peer: Peer = Arc::default();
    let central = Central::start_with_separate_siblings(
        Router::new()
            .route("/v1/git/grants/{attempt}/workspaces", get(supplemental))
            .route(
                "/v1/worker/profiled/source/{attempt}/lfs/{member}",
                post(source),
            )
            .with_state(peer.clone()),
    );
    let fixture = seed_assets(&central, &peer, runtime);
    let state = tempfile::tempdir().unwrap();
    let root = state.path();
    let mut cfg = config(root);
    cfg.git = runtime.join("bin/git");
    let git_owner = node_with(cfg.clone());
    let node = cfg.node(remote(&central));
    let cold = Slot::new(
        &central,
        &peer,
        &fixture,
        root,
        (&fixture.parent_a, &fixture.child_a),
        "x4-cold",
    );
    let warm = Slot::new(
        &central,
        &peer,
        &fixture,
        root,
        (&fixture.parent_b, &fixture.child_b),
        "x4-warm",
    );
    let revision_two = git(&bare_path(&central, CHILD), &["rev-parse", "main"]);
    let parent_revision_two = central.head("refs/heads/parent-revision-2").unwrap();
    let pressure = Slot::new(
        &central,
        &peer,
        &fixture,
        root,
        (&parent_revision_two, &revision_two),
        "x4-pressure",
    );
    let tokio = tokio::runtime::Runtime::new().unwrap();
    tokio.block_on(async {
        let mut evidence = json!({});
        let start = Instant::now();
        node.start(cold.id, cold.primary.clone(), cold.grant.clone())
            .await
            .unwrap();
        let held_cold = cold.hydrate(&node, false).await.unwrap();
        cold.assert_bytes();
        evidence["cold"] = phase_evidence(&peer, &cold, root, start);

        let start = Instant::now();
        let warm_node = cfg.node(remote(&central));
        warm_node.start(warm.id, warm.primary.clone(), warm.grant.clone())
            .await
            .unwrap();
        let held_warm = warm.hydrate(&warm_node, false).await.unwrap();
        warm.assert_bytes();
        evidence["warm"] = phase_evidence(&peer, &warm, root, start);
        assert_ne!(cold.pin(), warm.pin());
        assert_eq!(cold.asset.entry.sha256, warm.asset.entry.sha256);
        assert_eq!(evidence["cold"]["object_transfers"], 1);
        assert_eq!(evidence["warm"]["object_transfers"], 0);
        assert!(evidence["warm"]["authorizations"].as_u64().unwrap() > 0);
        let warm_source = warm.plan.workspaces[0].source_identity();
        let peer_url = format!("{}/v1/worker/profiled/source/{}/lfs/authorize", central.url, warm.id);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (token, source) in [
            ("node-secret", SourceIdentity { checkout_head: cold.pin().into(), ..warm_source.clone() }),
            ("wrong-fixture-node", warm_source.clone()),
        ] {
            let response = client.post(&peer_url).bearer_auth(token)
                .header("aq-source-api-version", "1")
                .json(&json!({"attempt": warm.id, "source": source, "missing": [],
                    "objects": [{"sha256": warm.asset.entry.sha256, "size": warm.asset.entry.size}]}))
                .send().await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
        }
        let repository = git_owner.repository(CHILD);
        let shared = objects::object_path(&repository, &cold.asset.entry.sha256).unwrap();
        assert!(fs::read(&shared).unwrap() == cold.asset.payload);
        use std::os::unix::fs::MetadataExt as _;
        let inode = |path: &Path| {
            let m = fs::metadata(path).unwrap();
            (m.dev(), m.ino(), m.nlink())
        };
        let a = inode(&checkout_path(&cold.primary, CHILD_PROJECT).join(ASSET));
        let c = inode(&checkout_path(&warm.primary, CHILD_PROJECT).join(ASSET));
        assert_ne!(a, c);
        assert_ne!(a, inode(&shared));
        assert_ne!(c, inode(&shared));

        let start = Instant::now();
        node.start(
            pressure.id,
            pressure.primary.clone(),
            pressure.grant.clone(),
        )
        .await
        .unwrap();
        let refused = pressure
            .hydrate(&node, true)
            .await
            .err()
            .expect("disk pressure must refuse");
        assert!(format!("{refused:#}").contains("fixture disk budget refused"));
        evidence["pressure_refused"] = phase_evidence(&peer, &pressure, root, start);
        evidence["pressure_refused"]["fixture_lfs_budget_bytes"] = json!(3 * pressure.asset.entry.size - 1);
        assert_eq!(evidence["pressure_refused"]["object_transfers"], 0);
        assert!(
            !objects::object_path(&repository, &pressure.asset.entry.sha256)
                .unwrap()
                .exists()
        );
        let reconstructible = BTreeSet::from([cold.asset.entry.sha256.clone()]);
        assert_eq!(
            objects::evict(&repository, &reconstructible, &BTreeSet::new()).unwrap(),
            0
        );
        held_cold.revalidate(&cold.primary).unwrap();
        held_warm.revalidate(&warm.primary).unwrap();

        let start = Instant::now();
        let _restored = pressure.hydrate(&node, false).await.unwrap();
        pressure.assert_bytes();
        evidence["pressure_retry"] = phase_evidence(&peer, &pressure, root, start);
        assert_eq!(evidence["pressure_retry"]["object_transfers"], 1);
        if let Some(image) = image {
            evidence["docker"] = docker_lifecycle(
                image,
                root,
                (&central, &peer, &fixture),
                &node,
                [&cold, &warm],
            )
            .await;
        } else {
            let live = fixture_export(root, &cold).1;
            let checkpoint = retain_checkpoint(&node, &central, &cold, &fixture.modules_blob, live).await;
            let (launch, stopped) = fixture_export(root, &warm);
            let commit = retain_cancelled(&node, &central, &warm, &fixture.modules_blob, launch, stopped).await;
            evidence["local_parent_retention"] = json!({"checkpoint": checkpoint, "cancelled_result": commit,
                "restores": restore(root, (&central, &peer, &fixture), &node, [(&checkpoint, &cold), (&commit, &warm)]).await});
        }
        assert!(central.child_pushes().is_empty());
        evidence
    })
}

fn bare_path(central: &Central, repository: Uuid) -> PathBuf {
    central.dir.path().join(format!("{repository}.git"))
}

fn trusted_runtime() -> PathBuf {
    std::env::var_os("AQ_TEST_GIT_RUNTIME")
        .expect("set AQ_TEST_GIT_RUNTIME to a verified Git/LFS prefix")
        .into()
}

#[test]
#[ignore = "requires the pinned Git LFS client; CI runs explicitly"]
fn x4_authenticated_combined_source_cold_warm_pressure() {
    println!("{}", run(None, &trusted_runtime()));
}

/// The deterministic build runs in the packaged runtime on CI. Its output
/// identifies the complete binary without copying it into parent Git.
const AGENT: &str = r#"set -eu
asset='deps/shared/design/brand logo.bin'
test ! -e .git && test ! -e deps/shared/.git
test "$(cat /aq/projects/00000000-0000-0000-0000-000000000029/README)" = 'ordinary sibling'
if printf x > "$asset" 2>/dev/null; then exit 3; fi
if touch /aq/projects/00000000-0000-0000-0000-000000000029/new 2>/dev/null; then exit 4; fi
sha256sum "$asset" | cut -d' ' -f1 > asset.sha256
wc -c < "$asset" > asset.size
du -s -B1 . | cut -f1 > /tmp/work-bytes
printf 'built from the linked asset\n' >> a.txt
trap 'exit 143' TERM
touch /tmp/built
while [ ! -f /tmp/finish ]; do sleep 0.1; done
"#;

fn build_ready(sandbox: &Sandbox) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !Command::new("docker")
        .args(["exec", &sandbox.name, "test", "-f", "/tmp/built"])
        .output()
        .unwrap()
        .status
        .success()
    {
        assert!(Instant::now() < deadline, "fixture agent failed to build");
        std::thread::sleep(Duration::from_millis(50));
    }
}

type Tree = Vec<aq_sandbox_archive::tar::TreeEntry>;

fn parent_tree(returned: Tree, slot: &Slot) -> Tree {
    assert_eq!(
        file(&returned, "asset.sha256").unwrap(),
        format!("{}\n", slot.asset.entry.sha256).as_bytes()
    );
    assert_eq!(
        String::from_utf8(file(&returned, "asset.size").unwrap())
            .unwrap()
            .trim(),
        slot.asset.entry.size.to_string()
    );
    let kept = without_children(&slot.primary, None, returned).unwrap();
    assert!(
        kept.iter()
            .all(|entry| !entry.path().starts_with("deps/shared/"))
    );
    kept
}

fn build_tree(sandbox: &Sandbox, slot: &Slot) -> (Tree, usize) {
    let raw = sandbox.work_archive();
    let returned = aq_sandbox_archive::tar::read_workspace_tree(&raw, 1 << 23, true).unwrap();
    (parent_tree(returned, slot), raw.len())
}

/// Run the archive/copy-back sequence locally with a returned tree that
/// includes the mounted binary. The Docker leg additionally proves placement,
/// read-only enforcement, the actual build and stopping the agent.
fn fixture_export(root: &Path, slot: &Slot) -> (LaunchTrees, Tree) {
    let mut sources = ReadOnlySources::default();
    let mapping = WorkspaceBindPaths {
        worker_root: root.into(),
        daemon_root: root.into(),
    };
    let remaining = sources
        .stage(&slot.primary, 1 << 23, Some(&mapping), None)
        .unwrap();
    let launch = LaunchTrees::collect(&slot.primary, remaining).unwrap();
    let returned = tempfile::tempdir().unwrap();
    let work = returned.path();
    aq_sandbox_archive::workspace::sync_tree(work, &launch.upload_home()).unwrap();
    let asset = work.join("deps/shared").join(ASSET);
    fs::create_dir_all(asset.parent().unwrap()).unwrap();
    fs::copy(
        readonly_path(&slot.primary, CHILD_PROJECT).join(ASSET),
        &asset,
    )
    .unwrap();
    let built = fs::read(asset).unwrap();
    fs::write(work.join("asset.sha256"), format!("{}\n", sha256(&built))).unwrap();
    fs::write(work.join("asset.size"), format!("{}\n", built.len())).unwrap();
    fs::write(work.join("a.txt"), b"parent built from the linked asset\n").unwrap();
    let returned = aq_sandbox_archive::workspace::collect_tree(work, 1 << 23).unwrap();
    (launch, parent_tree(returned, slot))
}

async fn docker_lifecycle(
    image: &str,
    root: &Path,
    (central, peer, fixture): (&Central, &Peer, &SubmoduleFixture),
    node: &Node,
    [cold, warm]: [&Slot; 2],
) -> Value {
    let tag = Uuid::new_v4().simple().to_string();
    let (first, _, first_bytes, _) =
        Sandbox::create_with_image(&format!("aq-x4-{tag}-a"), &cold.primary, root, AGENT, image);
    let (second, _, second_bytes, launch) =
        Sandbox::create_with_image(&format!("aq-x4-{tag}-c"), &warm.primary, root, AGENT, image);
    for sandbox in [&first, &second] {
        docker(&["start", &sandbox.name]);
    }
    let mut runs = Vec::new();
    for (sandbox, slot, snapshots) in [(&first, cold, first_bytes), (&second, warm, second_bytes)] {
        build_ready(sandbox);
        let inspected = sandbox.inspect_mounts();
        let mount = inspected
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["Destination"] == "/aq/work/deps/shared")
            .unwrap();
        assert_eq!(mount["RW"], false);
        assert_eq!(
            Path::new(mount["Source"].as_str().unwrap()),
            readonly_path(&slot.primary, CHILD_PROJECT)
                .canonicalize()
                .unwrap()
        );
        let volume_bytes = docker(&["exec", &sandbox.name, "cat", "/tmp/work-bytes"]);
        let peak = docker(&[
            "exec",
            &sandbox.name,
            "sh",
            "-c",
            "cat /sys/fs/cgroup/memory.peak 2>/dev/null || cat /sys/fs/cgroup/memory/memory.max_usage_in_bytes",
        ]);
        runs.push(json!({"snapshot_payload_bytes": snapshots,
            "sandbox_work_allocated_bytes_including_child_mount": volume_bytes.trim().parse::<u64>().unwrap(),
            "sandbox_cgroup_peak_bytes": peak.trim().parse::<u64>().unwrap()}));
    }

    // The live archive feeds the same trusted checkpoint callback as the
    // worker's worktree-mode agent channel. It publishes only the try ref.
    let (live, live_bytes) = build_tree(&first, cold);
    let checkpoint = retain_checkpoint(node, central, cold, &fixture.modules_blob, live).await;
    docker(&["exec", &first.name, "touch", "/tmp/finish"]);
    assert_eq!(docker(&["wait", &first.name]).trim(), "0");
    drop(first);
    node.end_siblings(&cold.primary).await.unwrap();

    // Stop the second agent mid-run and retain the stopped archive through the
    // same copy-back and terminal source owner used on cancellation.
    docker(&["stop", "--time=3", &second.name]);
    assert_eq!(docker(&["wait", &second.name]).trim(), "143");
    let (stopped, stopped_bytes) = build_tree(&second, warm);
    let commit =
        retain_cancelled(node, central, warm, &fixture.modules_blob, launch, stopped).await;
    drop(second);
    node.end_siblings(&warm.primary).await.unwrap();

    let restores = restore(
        root,
        (central, peer, fixture),
        node,
        [(&checkpoint, cold), (&commit, warm)],
    )
    .await;
    json!({"image_id": image, "builds": runs, "checkpoint": checkpoint,
        "cancelled_result": commit, "checkpoint_archive_bytes": live_bytes,
        "cancelled_archive_bytes": stopped_bytes, "restores": restores})
}

async fn retain_checkpoint(
    node: &Node,
    central: &Central,
    cold: &Slot,
    modules: &str,
    live: Tree,
) -> String {
    let checkpoint = node
        .checkpoint(
            cold.primary.clone(),
            None,
            None,
            move |tree| aq_sandbox_archive::workspace::sync_tree(tree, &live).map(drop),
            (),
        )
        .await
        .unwrap();
    assert_eq!(
        central.head(&aq_node_git::try_ref(cold.id)),
        Some(checkpoint.clone())
    );
    assert!(central.head(&cold.grant.task_ref).is_none());
    cold.assert_parent(&checkpoint, modules);
    checkpoint
}

async fn retain_cancelled(
    node: &Node,
    central: &Central,
    warm: &Slot,
    modules: &str,
    launch: LaunchTrees,
    stopped: Tree,
) -> String {
    let changed = launch.copy_back(&warm.primary, &stopped, &[]).unwrap();
    assert!(changed.contains(&"a.txt".into()) && changed.iter().all(|p| !p.starts_with("deps/")));
    let operation = Uuid::new_v4();
    node.finish_siblings_with_checkpoint(warm.id, &warm.primary, None, Some(operation))
        .await
        .unwrap();
    let result = node
        .finish_result_with_checkpoint(
            warm.primary.clone(),
            warm.id,
            None,
            None,
            Some(aq_node_git::lfs::LfsCheckpoint {
                operation,
                binding_generation: 1,
            }),
            async |_| Ok(()),
        )
        .await
        .unwrap();
    let Pushed::Pushed { commit, task_ref } = result else {
        panic!("cancelled parent was not retained");
    };
    warm.assert_parent(&commit, modules);
    assert_eq!(central.head(&task_ref), Some(commit.clone()));
    warm.assert_bytes();
    commit
}

async fn restore(
    root: &Path,
    (central, peer, fixture): (&Central, &Peer, &SubmoduleFixture),
    node: &Node,
    retained: [(&str, &Slot); 2],
) -> Vec<Value> {
    // Restore each retained parent under a fresh grant while child main still
    // differs. The verified object remains warm across both exact revisions.
    let mut restores = Vec::new();
    for (head, slot) in retained {
        let start = Instant::now();
        let restored = Slot::new(
            central,
            peer,
            fixture,
            root,
            (head, slot.pin()),
            "x4-restored",
        );
        node.start(
            restored.id,
            restored.primary.clone(),
            restored.grant.clone(),
        )
        .await
        .unwrap();
        let proof = restored.hydrate(node, false).await.unwrap();
        proof.revalidate(&restored.primary).unwrap();
        restored.assert_parent(head, &fixture.modules_blob);
        restored.assert_bytes();
        assert_eq!(
            fs::read_to_string(restored.primary.join("asset.sha256"))
                .unwrap()
                .trim(),
            restored.asset.entry.sha256
        );
        let observed = phase_evidence(peer, &restored, root, start);
        assert_eq!(observed["object_transfers"], 0);
        restores.push(observed);
    }
    restores
}

#[test]
#[ignore = "requires Docker and the qualified image; CI runs explicitly"]
fn x4_packaged_combined_build_checkpoint_cancel_and_restore() {
    let image = std::env::var("AQ_X4_NATIVE_IMAGE")
        .expect("set AQ_X4_NATIVE_IMAGE to the qualified image ID");
    assert!(image.starts_with("sha256:"));
    let result = run(Some(&image), &trusted_runtime());
    println!("{result}");
    if let Some(out) = std::env::var_os("AQ_EVIDENCE_DIR") {
        fs::write(
            Path::new(&out).join("x4-workspaces.json"),
            serde_json::to_vec_pretty(&result).unwrap(),
        )
        .unwrap();
    }
}
