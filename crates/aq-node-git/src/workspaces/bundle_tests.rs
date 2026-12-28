//! A primary restored from an authenticated retained bundle (no node Git
//! grant) joins its direct read-only submodule children on an empty store.
use super::*;
use crate::test_support::{Central, config, git, remote};
use axum::{
    Json, Router,
    extract::Path as UrlPath,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, AtomicUsize, Ordering},
};

const SERVE: u8 = 0;
const MISSING: u8 = 1;
const REVOKED: u8 = 2;

const COMMIT: [&str; 4] = [
    "-c",
    "user.name=test",
    "-c",
    "user.email=test@example.invalid",
];

fn commit(dir: &Path, message: &str) -> String {
    let mut args = COMMIT.to_vec();
    args.extend(["commit", "-qm", message]);
    git(dir, &args);
    git(dir, &["rev-parse", "HEAD"])
}

/// Child `A` (the pin, exported as the only head of a real Git bundle) and
/// child main advanced to `B`; parent `P` records `deps/shared` at `A`.
struct Fixture {
    dir: tempfile::TempDir,
    a: String,
    b: String,
    parent: String,
    modules: String,
    bundle: Vec<u8>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        git(&child, &["init", "-q", "-b", "main"]);
        std::fs::write(child.join("shared.txt"), "child A bytes\n").unwrap();
        git(&child, &["add", "shared.txt"]);
        let a = commit(&child, "A");
        git(&child, &["branch", "exact", &a]);
        std::fs::write(child.join("shared.txt"), "child B bytes\n").unwrap();
        git(&child, &["add", "shared.txt"]);
        let b = commit(&child, "B");
        let file = dir.path().join("exact.bundle");
        git(
            &child,
            &["bundle", "create", "-q", file.to_str().unwrap(), "exact"],
        );
        let bundle = std::fs::read(&file).unwrap();

        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        git(&parent, &["init", "-q", "-b", "main"]);
        std::fs::write(parent.join("README"), "parent\n").unwrap();
        std::fs::write(
            parent.join(".gitmodules"),
            "[submodule \"deps/shared\"]\n\tpath = deps/shared\n\turl = ../child\n",
        )
        .unwrap();
        git(&parent, &["add", "README", ".gitmodules"]);
        let cacheinfo = format!("160000,{a},deps/shared");
        git(
            &parent,
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
        );
        let parent_commit = commit(&parent, "P");
        let modules = git(&parent, &["rev-parse", "HEAD:.gitmodules"]);
        Self {
            dir,
            a,
            b,
            parent: parent_commit,
            modules,
            bundle,
        }
    }

    /// The bundle-restored primary: a plain checkout of `P`, no node record.
    fn primary(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        git(
            self.dir.path(),
            &[
                "clone",
                "-q",
                self.dir.path().join("parent").to_str().unwrap(),
                name,
            ],
        );
        assert_eq!(git(&path, &["rev-parse", "HEAD"]), self.parent);
        path
    }
}

struct Server {
    central: Central,
    plan: Arc<Mutex<Workspaces>>,
    bundle_mode: Arc<AtomicU8>,
    bundle_requests: Arc<AtomicUsize>,
}

fn server(bundle: Vec<u8>) -> Server {
    server_with(bundle, Router::new())
}

/// The doubles on one origin with `extra` (other server routes) merged in.
fn server_with(bundle: Vec<u8>, extra: Router) -> Server {
    let plan = Arc::new(Mutex::new(Workspaces::default()));
    let mode = Arc::new(AtomicU8::new(SERVE));
    let requests = Arc::new(AtomicUsize::new(0));
    let (served, m, n) = (plan.clone(), mode.clone(), requests.clone());
    let router = Router::new()
        .route(
            "/v1/git/grants/{attempt}/workspaces",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer node-secret");
                Json(served.lock().unwrap().clone())
            }),
        )
        .route(
            "/v1/git/workspaces/{project}/{repo}/aq-source-bundle",
            get(
                move |UrlPath((_project, _repo)): UrlPath<(Uuid, Uuid)>, headers: HeaderMap| {
                    let (bundle, m, n) = (bundle.clone(), m.clone(), n.clone());
                    async move {
                        assert_eq!(headers["authorization"], "Bearer node-secret");
                        assert!(headers.contains_key("aq-attempt"));
                        n.fetch_add(1, Ordering::SeqCst);
                        match m.load(Ordering::SeqCst) {
                            MISSING => return StatusCode::NOT_FOUND.into_response(),
                            REVOKED => return StatusCode::FORBIDDEN.into_response(),
                            _ => {}
                        }
                        use sha2::{Digest, Sha256};
                        let digest = format!("{:x}", Sha256::digest(&bundle));
                        (
                            [
                                ("content-type", "application/x-git-bundle".to_owned()),
                                ("aq-workspace-bundle-sha256", digest),
                                ("aq-workspace-bundle-size", bundle.len().to_string()),
                            ],
                            bundle,
                        )
                            .into_response()
                    }
                },
            ),
        );
    Server {
        // Siblings without their own bare repository have no upstream at all.
        central: Central::start_with_separate_siblings(router.merge(extra)),
        plan,
        bundle_mode: mode,
        bundle_requests: requests,
    }
}

const PARENT_REPOSITORY: Uuid = Uuid::from_u128(0x5a);
const CHILD_PROJECT: Uuid = Uuid::from_u128(0xc0);
const CHILD_REPOSITORY: Uuid = Uuid::from_u128(0xc1);

fn primary_source(f: &Fixture) -> SourceIdentity {
    SourceIdentity {
        repository_id: PARENT_REPOSITORY,
        binding_generation: 3,
        checkout_head: f.parent.clone(),
    }
}

fn child_plan(f: &Fixture) -> Workspaces {
    Workspaces {
        workspaces: vec![Project {
            project_id: CHILD_PROJECT,
            project_revision: 1,
            binding_generation: 2,
            access: Access::Read,
            checkout_head: f.a.clone(),
            lfs_v1: None,
            submodule_v1: Some(SubmoduleSource {
                parent_repository_id: PARENT_REPOSITORY,
                parent_commit: f.parent.clone(),
                modules_blob_oid: f.modules.clone(),
                path: "deps/shared".into(),
                gitlink_oid: f.a.clone(),
            }),
            git: Grant {
                endpoint: project_endpoint(CHILD_PROJECT, CHILD_REPOSITORY),
                repository_id: CHILD_REPOSITORY,
                base: f.a.clone(),
                task_ref: "refs/heads/aq/child".into(),
                lease: None,
                update_from_main: false,
                allow_merge: false,
                optional_history: false,
                branches: Default::default(),
            },
        }],
        ..Workspaces::default()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn tree_snapshot(path: &Path) -> String {
    git(path, &["ls-tree", "-r", "HEAD"])
}

#[test]
fn bundle_primary_restores_exact_child_on_empty_stores_without_upstream() {
    let f = Fixture::new();
    assert_ne!(f.a, f.b);
    let s = server(f.bundle.clone());
    *s.plan.lock().unwrap() = child_plan(&f);
    let attempt = Uuid::from_u128(0xa1);
    let timeout = Duration::from_secs(30);
    let rt = runtime();

    // First empty store.
    let first = tempfile::tempdir().unwrap();
    let node = config(first.path()).node(remote(&s.central));
    let primary = f.primary("primary-one");
    let before = tree_snapshot(&primary);
    rt.block_on(async {
        assert!(node.grant(attempt, timeout).await.unwrap().is_none());
        node.start_bundle_siblings(attempt, &primary, primary_source(&f), timeout, true)
            .await
            .unwrap();
    });
    let child = checkout_path(&primary, CHILD_PROJECT);
    assert_eq!(git(&child, &["rev-parse", "HEAD"]), f.a);
    assert_eq!(
        std::fs::read(child.join("shared.txt")).unwrap(),
        b"child A bytes\n"
    );
    // The child's store holds only the bundle's exact commit, never child main B.
    let store = first
        .path()
        .join("repositories")
        .join(format!("{CHILD_REPOSITORY}.git"));
    assert!(git_fails(
        &store,
        &["cat-file", "-e", &format!("{}^{{commit}}", f.b)]
    ));
    assert_eq!(
        s.central.requests("git-upload-pack"),
        0,
        "no upstream fetch"
    );
    assert_eq!(s.bundle_requests.load(Ordering::SeqCst), 1);
    // The record names the verified identity only; no grant, no write authority.
    let record = load_bundle_primary(&primary).unwrap().unwrap();
    assert_eq!(record.source, primary_source(&f));
    assert!(NodeGit::open(&primary).is_err());
    assert_eq!(primary_repository(&primary), Some(PARENT_REPOSITORY));
    // Child mount: a read-only checkout, its parent the bundle primary.
    let tree = NodeGit::open(&child).unwrap();
    assert_eq!(tree.start, f.a);
    assert_eq!(tree.grant.lease, None);
    assert_eq!(load(&primary).unwrap(), child_plan(&f));

    // Resume on the same store after a restart: the record must match, the
    // grant is fetched again and the bundle is requested again (reauthorized).
    let node = config(first.path()).node(remote(&s.central));
    rt.block_on(async {
        node.start_bundle_siblings(attempt, &primary, primary_source(&f), timeout, true)
            .await
            .unwrap();
    });
    assert_eq!(git(&child, &["rev-parse", "HEAD"]), f.a);
    assert_eq!(s.bundle_requests.load(Ordering::SeqCst), 2);

    // A parent edit leaves the committed gitlink, .gitmodules and child bytes
    // intact; a read-only child has nothing to upload or finish.
    std::fs::write(primary.join("README"), "edited parent\n").unwrap();
    assert_eq!(tree_snapshot(&primary), before);
    let finish = rt.block_on(node.finish_siblings(attempt, &primary, None));
    finish.unwrap();
    assert_eq!(
        std::fs::read(child.join("shared.txt")).unwrap(),
        b"child A bytes\n"
    );
    rt.block_on(node.end_siblings(&primary)).unwrap();
    assert!(load_bundle_primary(&primary).unwrap().is_none());
    assert_eq!(
        std::fs::read(primary.join("README")).unwrap(),
        b"edited parent\n"
    );

    // A second fresh store, a fresh node (restart) and no access to the first.
    drop(first);
    let second = tempfile::tempdir().unwrap();
    let node = config(second.path()).node(remote(&s.central));
    let primary = f.primary("primary-two");
    let successor = Uuid::from_u128(0xa2);
    rt.block_on(async {
        node.start_bundle_siblings(successor, &primary, primary_source(&f), timeout, true)
            .await
            .unwrap();
    });
    let child = checkout_path(&primary, CHILD_PROJECT);
    assert_eq!(git(&child, &["rev-parse", "HEAD"]), f.a);
    assert_eq!(
        std::fs::read(child.join("shared.txt")).unwrap(),
        b"child A bytes\n"
    );
    assert_eq!(
        s.central.requests("git-upload-pack"),
        0,
        "no upstream fetch"
    );

    // Warm reuse after revocation: the cached child is not reused silently.
    s.bundle_mode.store(REVOKED, Ordering::SeqCst);
    let error = rt
        .block_on(node.start_bundle_siblings(
            successor,
            &primary,
            primary_source(&f),
            timeout,
            true,
        ))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("workspace bundle refused (403"),
        "{error:#}"
    );
}

fn git_fails(dir: &Path, args: &[&str]) -> bool {
    !std::process::Command::new(crate::test_support::git_executable())
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn bundle_primary_refuses_wrong_identity_and_missing_bundle_without_looping() {
    let f = Fixture::new();
    let s = server(f.bundle.clone());
    let timeout = Duration::from_secs(30);
    let rt = runtime();
    let state = tempfile::tempdir().unwrap();
    let node = config(state.path()).node(remote(&s.central));
    let mut case = 0u128;
    let mut refused = |plan: Workspaces, source: SourceIdentity| -> String {
        case += 1;
        *s.plan.lock().unwrap() = plan;
        let primary = f.primary(&format!("primary-{case}"));
        let attempt = Uuid::from_u128(0xb00 + case);
        let error = rt
            .block_on(node.start_bundle_siblings(attempt, &primary, source, timeout, true))
            .unwrap_err();
        assert!(
            !checkout_path(&primary, CHILD_PROJECT)
                .join("shared.txt")
                .exists(),
            "nothing placed for a refused child"
        );
        format!("{error:#}")
    };

    // Wrong parent identity: the child's declared parent is not this primary.
    let mut source = primary_source(&f);
    source.repository_id = Uuid::from_u128(0xbad);
    assert!(refused(child_plan(&f), source).contains("submodule parent not authorized"));
    // Wrong primary commit: the actual checkout is at P.
    let mut source = primary_source(&f);
    source.checkout_head = f.a.clone();
    assert!(refused(child_plan(&f), source).contains("source revision"));
    // Wrong gitlink commit (child main B instead of the pinned A).
    let mut plan = child_plan(&f);
    let child = &mut plan.workspaces[0];
    child.checkout_head = f.b.clone();
    child.git.base = f.b.clone();
    child.submodule_v1.as_mut().unwrap().gitlink_oid = f.b.clone();
    assert!(refused(plan, primary_source(&f)).contains("submodule gitlinks differ"));
    // Wrong literal path.
    let mut plan = child_plan(&f);
    plan.workspaces[0].submodule_v1.as_mut().unwrap().path = "deps/other".into();
    assert!(refused(plan, primary_source(&f)).contains("submodule gitlinks differ"));
    // A writable child is never permitted, bundle or not.
    let mut plan = child_plan(&f);
    plan.workspaces[0].access = Access::Write;
    assert!(refused(plan, primary_source(&f)).contains("read-only pinned grant"));
    // Binding generation changed for a recorded primary (resume after a rebind).
    *s.plan.lock().unwrap() = child_plan(&f);
    let primary = f.primary("primary-generation");
    let attempt = Uuid::from_u128(0xc00);
    rt.block_on(node.start_bundle_siblings(attempt, &primary, primary_source(&f), timeout, true))
        .unwrap();
    let mut rebound = primary_source(&f);
    rebound.binding_generation += 1;
    let error = rt
        .block_on(node.start_bundle_siblings(attempt, &primary, rebound, timeout, true))
        .unwrap_err();
    assert!(format!("{error:#}").contains("bundle primary identity differs"));

    // Missing exact bundle, no upstream: an actionable source error at once.
    s.bundle_mode.store(MISSING, Ordering::SeqCst);
    let fresh = tempfile::tempdir().unwrap();
    let cold = config(fresh.path()).node(remote(&s.central));
    let primary = f.primary("primary-missing");
    let error = rt
        .block_on(cold.start_bundle_siblings(
            Uuid::from_u128(0xd00),
            &primary,
            primary_source(&f),
            timeout,
            true,
        ))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("git fetch failed"),
        "{error:#}"
    );
    assert!(
        !fresh
            .path()
            .join("repositories")
            .join(format!("{CHILD_REPOSITORY}.git"))
            .join("HEAD")
            .exists()
            || git_fails(
                &fresh
                    .path()
                    .join("repositories")
                    .join(format!("{CHILD_REPOSITORY}.git")),
                &["cat-file", "-e", &f.a],
            )
    );
    // The child exists upstream with no advertised branch: the seed stops
    // instead of retrying forever.
    git(
        s.central.dir.path(),
        &["init", "-q", "--bare", &format!("{CHILD_REPOSITORY}.git")],
    );
    let fresh = tempfile::tempdir().unwrap();
    let cold = config(fresh.path()).node(remote(&s.central));
    let primary = f.primary("primary-empty");
    let error = rt
        .block_on(cold.start_bundle_siblings(
            Uuid::from_u128(0xd01),
            &primary,
            primary_source(&f),
            timeout,
            true,
        ))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("repository has no advertised branches"),
        "{error:#}"
    );
}

#[test]
fn bundle_primary_without_children_keeps_ordinary_workspace_behavior() {
    let f = Fixture::new();
    let s = server(f.bundle.clone());
    let timeout = Duration::from_secs(30);
    let rt = runtime();
    let state = tempfile::tempdir().unwrap();
    let node = config(state.path()).node(remote(&s.central));
    // An unrelated primary without gitlinks and an empty plan: no record.
    let primary = state.path().join("archive-home");
    std::fs::create_dir(&primary).unwrap();
    let attempt = Uuid::from_u128(0xe0);
    let source = primary_source(&f);
    rt.block_on(async {
        node.start_bundle_siblings(attempt, &primary, source.clone(), timeout, false)
            .await
            .unwrap();
        assert!(
            node.start_bundle_siblings(attempt, &primary, source, timeout, true)
                .await
                .is_err()
        );
    });
    assert!(load_bundle_primary(&primary).unwrap().is_none());
    assert_eq!(s.bundle_requests.load(Ordering::SeqCst), 0);
    // History or services alone: the ordinary bundle home, no record.
    *s.plan.lock().unwrap() = Workspaces {
        read_only_git: true,
        ..Workspaces::default()
    };
    rt.block_on(node.start_bundle_siblings(attempt, &primary, primary_source(&f), timeout, true))
        .unwrap();
    assert!(load_bundle_primary(&primary).unwrap().is_none());
    rt.block_on(node.end_siblings(&primary)).unwrap();
}

/// An LFS child of a bundle-restored primary goes through the existing
/// LFS-aware preparation: exact bundle, authenticated inventory and object,
/// with the primary required to stay without a node grant throughout.
#[test]
fn bundle_primary_hydrates_lfs_child_through_lfs_aware_preparation() {
    use crate::lfs::LfsPreparation;
    use axum::extract::Query;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    let Ok(runtime_path) = std::env::var("AQ_TEST_GIT_RUNTIME") else {
        return;
    };
    let payload: Vec<u8> = (0..=255).cycle().take(65_536).collect();
    let digest = format!("{:x}", Sha256::digest(&payload));
    let dir = tempfile::tempdir().unwrap();
    // Child A: an LFS pointer; child main advances to B.
    let child = dir.path().join("child");
    std::fs::create_dir(&child).unwrap();
    git(&child, &["init", "-q", "-b", "main"]);
    std::fs::write(
        child.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
        payload.len()
    );
    std::fs::write(child.join("asset.bin"), &pointer).unwrap();
    git(&child, &["add", "."]);
    let a = commit(&child, "A");
    let blob = git(&child, &["rev-parse", "HEAD:asset.bin"]);
    git(&child, &["branch", "exact", &a]);
    std::fs::write(child.join("later.txt"), "B\n").unwrap();
    git(&child, &["add", "later.txt"]);
    let b = commit(&child, "B");
    assert_ne!(a, b);
    let file = dir.path().join("exact.bundle");
    git(
        &child,
        &["bundle", "create", "-q", file.to_str().unwrap(), "exact"],
    );
    let bundle = std::fs::read(&file).unwrap();
    // Parent P: gitlink deps/shared -> A and its .gitmodules.
    let parent = dir.path().join("parent");
    std::fs::create_dir(&parent).unwrap();
    git(&parent, &["init", "-q", "-b", "main"]);
    std::fs::write(
        parent.join(".gitmodules"),
        "[submodule \"deps/shared\"]\n\tpath = deps/shared\n\turl = ../child\n",
    )
    .unwrap();
    git(&parent, &["add", ".gitmodules"]);
    let cacheinfo = format!("160000,{a},deps/shared");
    git(
        &parent,
        &["update-index", "--add", "--cacheinfo", &cacheinfo],
    );
    let parent_commit = commit(&parent, "P");
    let modules = git(&parent, &["rev-parse", "HEAD:.gitmodules"]);
    let primary = dir.path().join("primary");
    git(
        dir.path(),
        &["clone", "-q", parent.to_str().unwrap(), "primary"],
    );

    let manifest = LfsManifest {
        entries: vec![LfsEntry {
            path: "asset.bin".into(),
            mode: "100644".into(),
            blob_oid: blob,
            sha256: digest.clone(),
            size: payload.len() as u64,
        }],
    };
    let child_source = SourceIdentity {
        repository_id: CHILD_REPOSITORY,
        binding_generation: 2,
        checkout_head: a.clone(),
    };
    let inventory = serde_json::to_vec(&ScopedLfsManifest::new(&child_source, &manifest)).unwrap();
    let mut plan = Workspaces {
        workspaces: vec![Project {
            project_id: CHILD_PROJECT,
            project_revision: 1,
            binding_generation: 2,
            access: Access::Read,
            checkout_head: a.clone(),
            lfs_v1: Some(LfsSource {
                repository_id: CHILD_REPOSITORY,
                binding_generation: 2,
                checkout_head: a.clone(),
                manifest_sha256: format!("{:x}", Sha256::digest(&inventory)),
                manifest_size: inventory.len() as u64,
            }),
            submodule_v1: Some(SubmoduleSource {
                parent_repository_id: PARENT_REPOSITORY,
                parent_commit: parent_commit.clone(),
                modules_blob_oid: modules,
                path: "deps/shared".into(),
                gitlink_oid: a.clone(),
            }),
            git: Grant {
                endpoint: project_endpoint(CHILD_PROJECT, CHILD_REPOSITORY),
                repository_id: CHILD_REPOSITORY,
                base: a.clone(),
                task_ref: "refs/heads/aq/child".into(),
                lease: None,
                update_from_main: false,
                allow_merge: false,
                optional_history: false,
                branches: Default::default(),
            },
        }],
        ..Workspaces::default()
    };
    let attempt = Uuid::from_u128(0xf0);
    let objects = Arc::new(AtomicUsize::new(0));
    let manifests = Arc::new(AtomicUsize::new(0));
    let (data, n, m) = (payload.clone(), objects.clone(), manifests.clone());
    let manifest_digest = plan.workspaces[0]
        .lfs_v1
        .as_ref()
        .unwrap()
        .manifest_sha256
        .clone();
    let lfs = Router::new()
        .route(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repo}/{digest}",
            get(
                move |UrlPath((id, repo, digest)): UrlPath<(Uuid, Uuid, String)>,
                      headers: HeaderMap| {
                    let (inventory, expected, m) =
                        (inventory.clone(), manifest_digest.clone(), m.clone());
                    async move {
                        assert_eq!(id, attempt);
                        assert_eq!(repo, CHILD_REPOSITORY);
                        assert_eq!(digest, expected);
                        assert_eq!(headers["authorization"], "Bearer node-secret");
                        assert_eq!(headers["aq-source-api-version"], "1");
                        assert_eq!(headers["accept-encoding"], "identity");
                        m.fetch_add(1, Ordering::SeqCst);
                        (
                            [
                                ("aq-source-api-version", "1"),
                                ("cache-control", "no-store"),
                                ("content-type", "application/json"),
                            ],
                            inventory,
                        )
                    }
                },
            ),
        )
        .route(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repo}/{digest}/object",
            get(
                move |UrlPath((id, repo, object)): UrlPath<(Uuid, Uuid, String)>,
                      Query(query): Query<BTreeMap<String, String>>,
                      headers: HeaderMap| {
                    let (data, n, source, digest) = (
                        data.clone(),
                        n.clone(),
                        child_source.clone(),
                        digest.clone(),
                    );
                    async move {
                        assert_eq!(id, attempt);
                        assert_eq!(repo, source.repository_id);
                        assert_eq!(object, digest);
                        assert_eq!(query.len(), 3);
                        assert_eq!(
                            query["binding_generation"],
                            source.binding_generation.to_string()
                        );
                        assert_eq!(query["checkout_head"], source.checkout_head);
                        assert_eq!(query["size"], data.len().to_string());
                        assert_eq!(headers["authorization"], "Bearer node-secret");
                        assert_eq!(headers["aq-source-api-version"], "1");
                        assert_eq!(headers["accept-encoding"], "identity");
                        n.fetch_add(1, Ordering::SeqCst);
                        (
                            [
                                ("aq-source-api-version", "1"),
                                ("cache-control", "no-store"),
                                ("content-type", "application/octet-stream"),
                            ],
                            data,
                        )
                    }
                },
            ),
        );
    let s = server_with(bundle, lfs);
    *s.plan.lock().unwrap() = plan.clone();
    let central = &s.central;
    let state = tempfile::tempdir().unwrap();
    let mut cfg = config(state.path());
    cfg.git = Path::new(&runtime_path).join("bin/git");
    let node = cfg.node(remote(central));
    let source = SourceIdentity {
        repository_id: PARENT_REPOSITORY,
        binding_generation: 3,
        checkout_head: parent_commit,
    };
    let request = || LfsPreparation {
        attempt,
        project_id: Uuid::from_u128(0x77),
        primary: primary.clone(),
        source: source.clone(),
        remaining: Duration::from_secs(60),
        required: true,
    };
    let rt = runtime();
    rt.block_on(async {
        // The ordinary (granted) preparation refuses a bundle primary.
        let error = node
            .prepare_workspace_sources(request(), |_| Ok(()))
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("LFS primary grant absent"));
        let hydrated = node
            .prepare_bundle_workspace_sources(request(), |usage| {
                assert_eq!(usage.working_bytes, 65_536);
                Ok(())
            })
            .await
            .unwrap()
            .expect("LFS sources hydrated");
        hydrated.revalidate(&primary).unwrap();
        let checkout = checkout_path(&primary, CHILD_PROJECT);
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]), a);
        assert_eq!(std::fs::read(checkout.join("asset.bin")).unwrap(), payload);
        assert_eq!(objects.load(Ordering::SeqCst), 1);
        assert_eq!(s.bundle_requests.load(Ordering::SeqCst), 1);
        assert_eq!(central.requests("git-upload-pack"), 0, "no upstream fetch");
        assert_eq!(primary_repository(&primary), Some(PARENT_REPOSITORY));
        drop(hydrated);
        // A warm child revalidates its scoped inventory without another object transfer.
        let reads = manifests.load(Ordering::SeqCst);
        let warm = node
            .prepare_bundle_workspace_sources(request(), |_| Ok(()))
            .await
            .unwrap()
            .unwrap();
        warm.revalidate(&primary).unwrap();
        drop(warm);
        assert!(manifests.load(Ordering::SeqCst) > reads);
        assert_eq!(objects.load(Ordering::SeqCst), 1);
        assert_eq!(s.bundle_requests.load(Ordering::SeqCst), 2);
        assert_eq!(central.requests("git-upload-pack"), 0, "no upstream fetch");
        // A primary grant appearing for the attempt is not silently accepted.
        central
            .grants
            .lock()
            .unwrap()
            .insert(attempt, central.grant("x", None));
        assert!(
            node.prepare_bundle_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
        central.grants.lock().unwrap().clear();
        // Revoked exact bundle on warm reuse.
        s.bundle_mode.store(REVOKED, Ordering::SeqCst);
        assert!(
            node.prepare_bundle_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
        s.bundle_mode.store(SERVE, Ordering::SeqCst);
        // A changed supplemental grant (another child generation) is refused.
        plan.workspaces[0].binding_generation = 9;
        if let Some(lfs) = plan.workspaces[0].lfs_v1.as_mut() {
            lfs.binding_generation = 9;
        }
        *s.plan.lock().unwrap() = plan;
        assert!(
            node.prepare_bundle_workspace_sources(request(), |_| Ok(()))
                .await
                .is_err()
        );
    });
}
