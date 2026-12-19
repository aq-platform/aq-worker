//! M6: trusted child-first submodule pin update unit and lifecycle tests.
use super::*;
use crate::{gitlinks::PinsChanged, test_support::*, workspaces::SourceIdentity};
use serde_json::{Value, json};
use std::cell::Cell;

const PARENT_REPOSITORY: u128 = 7;
const PARENT_GENERATION: u64 = 3;
const CHILD_PROJECT: u128 = 31;
const CHILD_REPOSITORY: u128 = 32;
const CHILD_GENERATION: u64 = 5;
const SECOND_PROJECT: u128 = 41;
const SECOND_REPOSITORY: u128 = 42;
const TRUSTED_RECEIPT: u128 = 9001;
const UNTRUSTED_RECEIPT: u128 = 9999;

fn staged_entry(dir: &Path, path: &str) -> String {
    let literal = format!(":(literal){path}");
    git(dir, &["ls-files", "--stage", "--", &literal])
}

fn index_bytes(dir: &Path) -> Vec<u8> {
    let index = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    std::fs::read(index).unwrap()
}

fn blob_id(dir: &Path, bytes: &[u8]) -> String {
    let scratch = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(scratch.path(), bytes).unwrap();
    git(dir, &["hash-object", scratch.path().to_str().unwrap()])
}

fn objects(dir: &Path, commit: &str) -> String {
    git(dir, &["rev-list", "--objects", commit])
}

/// Simulate central `candidate.create(pin_update)` followed by `publish`:
/// only central publication moves the selected gitlink from `A` to `C`,
/// producing a candidate OID distinct from the worker's outgoing source commit.
fn publish_candidate_on_central(
    central: &Central,
    source_commit: &str,
    path: &str,
    delivered_oid: &str,
) -> String {
    let repo = central.remote();
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("index");
    let run_git = |args: &[&str]| {
        let out = Command::new(git_executable())
            .arg("-C")
            .arg(&repo)
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "AQ Central")
            .env("GIT_AUTHOR_EMAIL", "central@aq.invalid")
            .env("GIT_COMMITTER_NAME", "AQ Central")
            .env("GIT_COMMITTER_EMAIL", "central@aq.invalid")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run_git(&["read-tree", source_commit]);
    let info = format!("160000,{delivered_oid},{path}");
    run_git(&["update-index", "--cacheinfo", &info]);
    let tree = run_git(&["write-tree"]);
    run_git(&[
        "commit-tree",
        &tree,
        "-p",
        source_commit,
        "-m",
        "central candidate.create(pin_update)",
    ])
}

/// Recorded server/execution-owner authority for pin updates.
/// Validates current deadline, exact envelope match, and that `delivery_receipt_id`
/// belongs to a trusted protected delivery receipt for `(child_repository_id,
/// child_binding_generation, delivered_oid)`.
struct RecordedPinAuthority {
    expected: PinUpdateEnvelope,
    trusted_receipts: std::collections::BTreeMap<Uuid, (Uuid, u64, String)>,
    expired: Cell<bool>,
    checks: Cell<usize>,
    expire_after_check: Option<usize>,
}

impl RecordedPinAuthority {
    fn new(expected: PinUpdateEnvelope) -> Self {
        let mut trusted_receipts = std::collections::BTreeMap::new();
        trusted_receipts.insert(
            expected.payload.delivery_receipt_id,
            (
                expected.payload.child_repository_id,
                expected.payload.child_binding_generation,
                expected.payload.delivered_oid.clone(),
            ),
        );
        Self {
            expected,
            trusted_receipts,
            expired: Cell::new(false),
            checks: Cell::new(0),
            expire_after_check: None,
        }
    }
}

impl PinUpdateAuthorization for RecordedPinAuthority {
    fn check_current(&self, request: &PinUpdateEnvelope) -> Result<()> {
        let n = self.checks.get() + 1;
        self.checks.set(n);
        if self.expire_after_check.is_some_and(|limit| n > limit) {
            self.expired.set(true);
        }
        ensure!(
            !self.expired.get(),
            "pin update authority expired before completion"
        );
        let Some((repo, generation, delivered)) = self
            .trusted_receipts
            .get(&request.payload.delivery_receipt_id)
        else {
            bail!(
                "untrusted delivery receipt {}",
                request.payload.delivery_receipt_id
            );
        };
        ensure!(
            *repo == request.payload.child_repository_id
                && *generation == request.payload.child_binding_generation
                && *delivered == request.payload.delivered_oid,
            "delivery receipt does not match delivered child revision"
        );
        ensure!(
            *request == self.expected,
            "pin update request differs from server-authorized operation"
        );
        Ok(())
    }
}

struct Harness {
    central: Central,
    fixture: PinUpdateFixture,
    state: tempfile::TempDir,
    node: NodeGit,
    remote: Remote,
}

impl Harness {
    fn new() -> Self {
        let central = Central::start();
        let fixture = central.submodule_pin_update_fixture();
        central.reject_gitlink_and_modules_changes();
        let state = tempfile::tempdir().unwrap();
        let node = node(state.path());
        let remote = remote(&central);
        Self {
            central,
            fixture,
            state,
            node,
            remote,
        }
    }

    fn envelope(&self, attempt: u128, operation: u128, receipt: u128) -> PinUpdateEnvelope {
        self.fixture.envelope(
            (Uuid::from_u128(operation), Uuid::from_u128(attempt)),
            (Uuid::from_u128(PARENT_REPOSITORY), PARENT_GENERATION),
            (Uuid::from_u128(CHILD_REPOSITORY), CHILD_GENERATION),
            Uuid::from_u128(receipt),
        )
    }

    fn plan(&self, envelope: PinUpdateEnvelope) -> Workspaces {
        let p = &envelope.payload;
        Workspaces {
            workspaces: vec![
                self.fixture.updated_child(
                    (
                        Uuid::from_u128(CHILD_PROJECT),
                        p.child_repository_id,
                        p.child_binding_generation,
                    ),
                    (p.parent_repository_id, &p.parent_commit),
                    (&p.old_oid, &p.delivered_oid),
                ),
                self.fixture.second_child(
                    Uuid::from_u128(SECOND_PROJECT),
                    Uuid::from_u128(SECOND_REPOSITORY),
                    p.parent_repository_id,
                    &p.parent_commit,
                ),
            ],
            submodule_pin_update_v1: Some(envelope),
            ..Workspaces::default()
        }
    }

    fn start_parent(&self, attempt: u128, branch_base: Option<&str>) -> Worktree {
        let path = at(self.state.path(), attempt);
        let mut grant = self.central.grant(&format!("m6-{attempt}"), None);
        if let Some(base) = branch_base {
            grant.base = base.into();
        }
        self.node
            .start(&self.remote, &grant, Uuid::from_u128(attempt), &path)
            .unwrap()
    }

    fn seal_plan(&self, primary: &Path, plan: &Workspaces) {
        std::fs::write(
            primary.with_extension("workspaces.json"),
            serde_json::to_vec(plan).unwrap(),
        )
        .unwrap();
    }

    fn assert_no_child_pushes(&self) {
        assert!(
            self.central.child_pushes().is_empty(),
            "parent task must never publish child: {:?}",
            self.central.child_pushes()
        );
    }

    fn assert_no_child_blobs(&self, dir: &Path, commit: &str) {
        let reached = objects(dir, commit);
        for bytes in [
            CHILD_A_BYTES,
            CHILD_B_BYTES,
            CHILD_TASK_TIP_BYTES,
            CHILD_C_BYTES,
            CHILD_D_BYTES,
            SECOND_PIN_BYTES,
        ] {
            assert!(
                !reached.contains(&blob_id(dir, bytes)),
                "child blob leaked into parent Git objects"
            );
        }
    }
}

/// Authorized operation envelope wire contract: exact scoped payload fields,
/// positive fixture accepted, identical-looking request with an untrusted
/// receipt refused without mutating the parent or fetching the child.
#[test]
fn authorized_pin_update_envelope_positive_and_untrusted_receipt_fixtures() {
    let h = Harness::new();
    let wt = h.start_parent(601, None);
    let positive = h.envelope(601, 7001, TRUSTED_RECEIPT);
    let mut untrusted = positive.clone();
    untrusted.payload.delivery_receipt_id = Uuid::from_u128(UNTRUSTED_RECEIPT);

    // Wire shape must agree across peers on all 9 exact scoped payload fields.
    let positive_json: Value = serde_json::to_value(&positive).unwrap();
    let untrusted_json: Value = serde_json::to_value(&untrusted).unwrap();
    let expected_payload_keys = [
        "child_binding_generation",
        "child_repository_id",
        "delivered_oid",
        "delivery_receipt_id",
        "modules_blob_oid",
        "old_oid",
        "parent_commit",
        "parent_repository_id",
        "path",
    ];
    for fixture in [&positive_json, &untrusted_json] {
        assert_eq!(fixture["schema_version"], json!(1));
        assert_eq!(fixture["operation"], json!("submodule.pin_update"));
        let mut keys: Vec<_> = fixture["payload"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, expected_payload_keys);
    }
    assert_eq!(
        serde_json::from_value::<PinUpdateEnvelope>(positive_json.clone()).unwrap(),
        positive
    );
    assert_eq!(
        serde_json::from_value::<PinUpdateEnvelope>(untrusted_json.clone()).unwrap(),
        untrusted
    );

    // Ordinary work without `submodule_pin_update_v1` still forbids checkout_head != gitlink_oid
    // and keeps the exact legacy JSON shape (no `submodule_pin_update_v1` field emitted).
    let ordinary = Workspaces {
        workspaces: vec![h.fixture.second_child(
            Uuid::from_u128(SECOND_PROJECT),
            Uuid::from_u128(SECOND_REPOSITORY),
            Uuid::from_u128(PARENT_REPOSITORY),
            &h.fixture.parent_a,
        )],
        ..Workspaces::default()
    };
    assert!(
        serde_json::to_value(&ordinary)
            .unwrap()
            .get("submodule_pin_update_v1")
            .is_none()
    );
    let mut mismatched_ordinary = h.plan(positive.clone());
    mismatched_ordinary.submodule_pin_update_v1 = None;
    assert!(
        mismatched_ordinary.validate().is_err(),
        "ordinary work must require checkout_head == gitlink_oid"
    );

    // Identical-looking request with an untrusted receipt fails BEFORE fetch or index edit.
    let authority = RecordedPinAuthority::new(positive.clone());
    let untrusted_plan = h.plan(untrusted.clone());
    let before = index_bytes(&wt.path);
    let err = h
        .node
        .apply_pin_update(&h.remote, &wt.path, &untrusted_plan, &untrusted, &authority)
        .unwrap_err();
    assert!(
        err.to_string().contains("untrusted delivery receipt"),
        "{err:#}"
    );
    assert_eq!(index_bytes(&wt.path), before, "parent index untouched");
    assert!(!journal_path(&wt.path).exists());
    assert!(!checkout_path(&wt.path, Uuid::from_u128(CHILD_PROJECT)).exists());

    // Positive fixture succeeds cleanly.
    let positive_plan = h.plan(positive.clone());
    h.seal_plan(&wt.path, &positive_plan);
    let outcome = h
        .node
        .apply_pin_update(&h.remote, &wt.path, &positive_plan, &positive, &authority)
        .unwrap();
    assert_eq!(outcome, PinUpdateOutcome::Applied);
    assert_eq!(
        staged_entry(&wt.path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
    );
    h.assert_no_child_pushes();
    println!(
        "evidence: m6-envelope-fixtures positive_receipt={} untrusted_receipt={} delivered_oid={}",
        Uuid::from_u128(TRUSTED_RECEIPT),
        Uuid::from_u128(UNTRUSTED_RECEIPT),
        h.fixture.child_c
    );
}

/// AC 1 & AC 4 (normal edits + delivered squash): authorized A -> C changes
/// exactly one mode 160000 entry, mounts/observes delivered squash C (never B
/// or unverified task tip T), preserves second pin and `.gitmodules`
/// byte-identically, preserves both receipts, and delivers via checkpoint,
/// record, and finish without ever publishing the child.
#[test]
fn authorized_a_to_c_changes_one_gitlink_preserves_second_pin_and_gitmodules_with_normal_edits_and_squash()
 {
    let h = Harness::new();
    h.central.reject_gitlink_and_modules_changes();
    // Sanity: A, B, T (unverified task tip), and C (delivered squash) are all distinct commits.
    assert_ne!(h.fixture.child_a, h.fixture.child_b);
    assert_ne!(h.fixture.child_b, h.fixture.child_c);
    assert_ne!(h.fixture.child_c, h.fixture.child_task_tip);
    assert_ne!(h.fixture.child_a, h.fixture.child_c);

    let wt = h.start_parent(602, None);
    let envelope = h.envelope(602, 7002, TRUSTED_RECEIPT);
    let plan = h.plan(envelope.clone());
    h.seal_plan(&wt.path, &plan);
    let authority = RecordedPinAuthority::new(envelope.clone());

    let primary_source = SourceIdentity {
        repository_id: Uuid::from_u128(PARENT_REPOSITORY),
        binding_generation: PARENT_GENERATION,
        checkout_head: h.fixture.parent_a.clone(),
    };
    plan.validate_for_project(Uuid::from_u128(101), &primary_source)
        .unwrap();

    // Unrelated file on disk before update must stay intact.
    let modules_before = std::fs::read(wt.path.join(".gitmodules")).unwrap();
    let outcome = h
        .node
        .apply_pin_update(&h.remote, &wt.path, &plan, &envelope, &authority)
        .unwrap();
    assert_eq!(outcome, PinUpdateOutcome::Applied);

    // Exact index state: deps/shared -> C, deps/other -> second_pin, .gitmodules unchanged.
    assert_eq!(
        staged_entry(&wt.path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
    );
    assert_eq!(
        staged_entry(&wt.path, "deps/other"),
        format!("160000 {} 0\tdeps/other", h.fixture.second_pin)
    );
    assert_eq!(
        git(&wt.path, &["rev-parse", ":.gitmodules"]),
        h.fixture.modules_blob
    );
    assert_eq!(
        std::fs::read(wt.path.join(".gitmodules")).unwrap(),
        modules_before
    );
    // Parent HEAD still records A (old parent tree preserved until commit).
    assert_eq!(
        git(&wt.path, &["ls-tree", "HEAD", "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", h.fixture.child_a)
    );
    // Child checkout observes exact delivered squash C (never A, B, or T).
    let child_path = checkout_path(&wt.path, Uuid::from_u128(CHILD_PROJECT));
    assert_eq!(git(&child_path, &["rev-parse", "HEAD"]), h.fixture.child_c);
    assert_eq!(
        std::fs::read(child_path.join("shared.txt")).unwrap(),
        CHILD_C_BYTES
    );

    // Durable journal preserves both A and C source receipts.
    let journal = load_journal(&wt.path).unwrap().unwrap();
    assert_eq!(journal.phase, PinUpdatePhase::IndexUpdated);
    assert_eq!(journal.original_pin_receipt.commit_oid, h.fixture.child_a);
    assert_eq!(journal.original_pin_receipt.delivery_receipt_id, None);
    assert_eq!(journal.delivered_pin_receipt.commit_oid, h.fixture.child_c);
    assert_eq!(
        journal.delivered_pin_receipt.delivery_receipt_id,
        Some(Uuid::from_u128(TRUSTED_RECEIPT))
    );

    // Normal parent edits (adds, deletions, adjacent names, metacharacters),
    // with placeholders removed as an omitting archive would leave them.
    let apply_edits = |root: &Path, text: &str| {
        let _ = std::fs::remove_dir(root.join("deps/shared"));
        let _ = std::fs::remove_dir(root.join("deps/other"));
        std::fs::write(root.join("a.txt"), text).unwrap();
        for (rel, content) in [
            ("deps/shared2/x", "adjacent dir"),
            ("deps/shared.txt", "adjacent file"),
            ("deps/sh*red [x]/m", "metacharacters"),
            ("out/build.txt", "observed child C"),
        ] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
    };

    #[cfg(feature = "environment-try")]
    {
        let tried = h
            .node
            .checkpoint(&h.remote, &wt, "AQ try m9a", None, |tree| {
                apply_edits(tree, "try edit\n");
                Ok(())
            })
            .unwrap();
        assert_eq!(
            git(&wt.path, &["ls-tree", &tried, "deps/shared"]),
            format!("160000 commit {}\tdeps/shared", h.fixture.child_a)
        );
        assert_eq!(
            git(&wt.path, &["ls-tree", &tried, "deps/other"]),
            format!("160000 commit {}\tdeps/other", h.fixture.second_pin)
        );
        assert_eq!(
            git(&wt.path, &["rev-parse", &format!("{tried}:.gitmodules")]),
            h.fixture.modules_blob
        );
        assert_eq!(
            staged_entry(&wt.path, "deps/shared"),
            format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
        );
        h.assert_no_child_blobs(&wt.path, &tried);

        let recorded = h
            .node
            .record(&wt, "AQ record m9a", None, |tree| {
                apply_edits(tree, "recorded edit\n");
                Ok(())
            })
            .unwrap();
        assert_eq!(
            git(&wt.path, &["ls-tree", &recorded, "deps/shared"]),
            format!("160000 commit {}\tdeps/shared", h.fixture.child_a)
        );
        assert_eq!(
            git(&wt.path, &["ls-tree", &recorded, "deps/other"]),
            format!("160000 commit {}\tdeps/other", h.fixture.second_pin)
        );
        assert_eq!(
            staged_entry(&wt.path, "deps/shared"),
            format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
        );
    }

    // Final parent delivery via finish.
    apply_edits(&wt.path, "final parent edit\n");
    let Pushed::Pushed { commit, task_ref } =
        h.node.finish(&h.remote, &wt, "AQ attempt m9a").unwrap()
    else {
        panic!("parent not pushed");
    };
    assert_eq!(h.central.head(&task_ref), Some(commit.clone()));
    assert_eq!(
        git(&wt.path, &["ls-tree", &commit, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", h.fixture.child_a)
    );
    assert_eq!(
        git(&wt.path, &["ls-tree", &commit, "deps/other"]),
        format!("160000 commit {}\tdeps/other", h.fixture.second_pin)
    );
    assert_eq!(
        git(&wt.path, &["rev-parse", &format!("{commit}:.gitmodules")]),
        h.fixture.modules_blob
    );
    assert_eq!(
        staged_entry(&wt.path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
    );
    let files = git(&wt.path, &["ls-tree", "-r", "--name-only", "-z", &commit]);
    let files: Vec<&str> = files.split('\0').collect();
    for expected in [
        "a.txt",
        "deps/shared2/x",
        "deps/shared.txt",
        "deps/sh*red [x]/m",
        "out/build.txt",
    ] {
        assert!(
            files.contains(&expected),
            "{expected} missing from {files:?}"
        );
    }
    h.assert_no_child_blobs(&wt.path, &commit);
    h.assert_no_child_pushes();
    println!(
        "evidence: m6-normal-squash parent_commit={commit} old_pin={} delivered_pin={} second_pin={} modules_blob={}",
        h.fixture.child_a, h.fixture.child_c, h.fixture.second_pin, h.fixture.modules_blob
    );
}

/// AC 2: wrong source, wrong path, stale old pin, missing C, expired authority
/// (before fetch and mid-fetch), unverified task tip T, and sandbox-supplied
/// changes fail with actionable evidence and zero unintended changes.
#[test]
fn wrong_source_path_stale_pin_missing_c_expired_authority_and_sandbox_changes_fail_cleanly() {
    let h = Harness::new();
    h.central.reject_gitlink_and_modules_changes();

    // 1. Wrong source (wrong parent_repository_id, wrong parent_commit, wrong modules_blob_oid).
    {
        let wt = h.start_parent(611, None);
        let before = index_bytes(&wt.path);
        let base_env = h.envelope(611, 7111, TRUSTED_RECEIPT);
        let mut wrong_parent_repo = base_env.clone();
        wrong_parent_repo.payload.parent_repository_id = Uuid::from_u128(999);
        let mut wrong_parent_commit = base_env.clone();
        wrong_parent_commit.payload.parent_commit = h.fixture.parent_d.clone();
        let mut wrong_modules = base_env.clone();
        wrong_modules.payload.modules_blob_oid = "e".repeat(40);
        let mut wrong_path = base_env.clone();
        wrong_path.payload.path = "deps/missing".into();
        for (label, env) in [
            ("wrong_parent_repo", wrong_parent_repo),
            ("wrong_parent_commit", wrong_parent_commit),
            ("wrong_modules_blob", wrong_modules),
            ("wrong_path", wrong_path),
        ] {
            let plan = h.plan(env.clone());
            let authority = RecordedPinAuthority::new(env.clone());
            let err = h
                .node
                .apply_pin_update(&h.remote, &wt.path, &plan, &env, &authority)
                .unwrap_err();
            assert!(!err.to_string().is_empty(), "{label}");
            assert_eq!(
                index_bytes(&wt.path),
                before,
                "{label} must not mutate index"
            );
            assert!(!journal_path(&wt.path).exists(), "{label} wrote journal");
        }
    }

    // 2. Stale old pin in index (index already holds newer pin D instead of A).
    {
        let wt = h.start_parent(612, None);
        let info = format!("160000,{},deps/shared", h.fixture.child_d);
        git(&wt.path, &["update-index", "--cacheinfo", &info]);
        let before = index_bytes(&wt.path);
        let env = h.envelope(612, 7112, TRUSTED_RECEIPT);
        let plan = h.plan(env.clone());
        let authority = RecordedPinAuthority::new(env.clone());
        let err = h
            .node
            .apply_pin_update(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap_err();
        let conflict = err
            .downcast_ref::<PinConflict>()
            .expect("actionable PinConflict expected");
        assert_eq!(conflict.path, "deps/shared");
        assert_eq!(conflict.expected_old_oid, h.fixture.child_a);
        assert_eq!(
            conflict.actual_oid.as_deref(),
            Some(h.fixture.child_d.as_str())
        );
        assert_eq!(conflict.requested_oid, h.fixture.child_c);
        assert_eq!(
            index_bytes(&wt.path),
            before,
            "stale pin check left index intact"
        );
    }

    // 3. Missing C on central server: fails cleanly before mutating parent index.
    {
        let wt = h.start_parent(613, None);
        let before = index_bytes(&wt.path);
        let missing_oid = "f".repeat(40);
        let mut env = h.envelope(613, 7113, TRUSTED_RECEIPT);
        env.payload.delivered_oid = missing_oid.clone();
        let plan = h.plan(env.clone());
        let authority = RecordedPinAuthority::new(env.clone());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let node = node(h.state.path());
        let remote = h.remote.clone();
        let wt_path = wt.path.clone();
        let err = runtime.block_on(async {
            tokio::task::spawn_blocking(move || {
                node.apply_pin_update(&remote, &wt_path, &plan, &env, &authority)
                    .unwrap_err()
            })
            .await
            .unwrap()
        });
        assert!(
            err.to_string().contains(&format!(
                "missing or unavailable delivered child commit {missing_oid}"
            )),
            "{err:#}"
        );
        assert_eq!(index_bytes(&wt.path), before, "missing C left index intact");
        assert!(!journal_path(&wt.path).exists());
    }

    // 4. Expired authority: both before fetch and expiring mid-fetch.
    {
        let wt = h.start_parent(614, None);
        let before = index_bytes(&wt.path);
        let env = h.envelope(614, 7114, TRUSTED_RECEIPT);
        let plan = h.plan(env.clone());
        let authority = RecordedPinAuthority::new(env.clone());
        authority.expired.set(true);
        let err = h
            .node
            .apply_pin_update(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap_err();
        assert!(err.to_string().contains("expired"), "{err:#}");
        assert_eq!(index_bytes(&wt.path), before);

        // Expire after the pre-fetch check (mid-fetch expiry): must not write journal or mutate index.
        let mut mid = RecordedPinAuthority::new(env.clone());
        mid.expire_after_check = Some(1);
        let err = h
            .node
            .apply_pin_update(&h.remote, &wt.path, &plan, &env, &mid)
            .unwrap_err();
        assert!(err.to_string().contains("expired"), "{err:#}");
        assert_eq!(index_bytes(&wt.path), before);
        assert!(!journal_path(&wt.path).exists());
    }

    // 5. Unverified task tip T with untrusted receipt refused; sandbox-supplied
    //    .gitmodules alteration or embedded repo refused with index restored byte-for-byte.
    {
        let wt = h.start_parent(615, None);
        let env = h.envelope(615, 7115, TRUSTED_RECEIPT);
        let authority = RecordedPinAuthority::new(env.clone());

        let mut tip_env = env.clone();
        tip_env.payload.delivered_oid = h.fixture.child_task_tip.clone();
        tip_env.payload.delivery_receipt_id = Uuid::from_u128(UNTRUSTED_RECEIPT);
        let tip_plan = h.plan(tip_env.clone());
        let before = index_bytes(&wt.path);
        assert!(
            h.node
                .apply_pin_update(&h.remote, &wt.path, &tip_plan, &tip_env, &authority)
                .is_err()
        );
        assert_eq!(index_bytes(&wt.path), before);

        // Now apply the real authorized A -> C update, then test sandbox-supplied tampering.
        let plan = h.plan(env.clone());
        h.seal_plan(&wt.path, &plan);
        h.node
            .apply_pin_update(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap();
        let after_update = index_bytes(&wt.path);

        // Sandbox modifies `.gitmodules` while also making a recoverable parent edit.
        std::fs::write(wt.path.join("a.txt"), "recoverable edit\n").unwrap();
        std::fs::write(
            wt.path.join(".gitmodules"),
            "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = https://attacker.invalid/x.git\n",
        )
        .unwrap();
        let err = h.node.finish(&h.remote, &wt, "tampered").unwrap_err();
        assert!(err.downcast_ref::<PinsChanged>().is_some(), "{err:#}");
        assert_eq!(
            index_bytes(&wt.path),
            after_update,
            "index restored byte-for-byte after sandbox .gitmodules tamper"
        );
        assert_eq!(
            std::fs::read_to_string(wt.path.join("a.txt")).unwrap(),
            "recoverable edit\n"
        );

        // Restore .gitmodules, replace deps/shared placeholder with a fake git repo pointing at B.
        git(&wt.path, &["checkout", "--", ".gitmodules"]);
        let placeholder = wt.path.join("deps/shared");
        std::fs::remove_dir(&placeholder).unwrap();
        std::fs::create_dir(&placeholder).unwrap();
        git(&placeholder, &["init", "--quiet"]);
        std::fs::write(placeholder.join("shared.txt"), CHILD_B_BYTES).unwrap();
        git(&placeholder, &["add", "shared.txt"]);
        git(&placeholder, &["commit", "--quiet", "-m", "sandbox fake B"]);
        let Pushed::Pushed { commit, .. } = h
            .node
            .finish(&h.remote, &wt, "sandbox fake replaced")
            .unwrap()
        else {
            panic!("not pushed");
        };
        assert_eq!(
            git(&wt.path, &["ls-tree", &commit, "deps/shared"]),
            format!("160000 commit {}\tdeps/shared", h.fixture.child_a),
            "sandbox-supplied replacement cannot override A in outgoing source commit"
        );
        assert_eq!(
            staged_entry(&wt.path, "deps/shared"),
            format!("160000 {} 0\tdeps/shared", h.fixture.child_c),
            "live index keeps authorized C"
        );
        h.assert_no_child_blobs(&wt.path, &commit);
    }

    h.assert_no_child_pushes();
}

/// AC 3: restart after the index edit reuses the same verified transition;
/// retrying a parent build neither republishes nor modifies the child.
#[test]
fn restart_after_index_edit_reuses_transition_and_retry_never_republishes_child() {
    let plans: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<Uuid, Workspaces>>> =
        Default::default();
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
    let attempt = Uuid::from_u128(621);
    let primary = at(state.path(), 621);
    let envelope = fixture.envelope(
        (Uuid::from_u128(7211), attempt),
        (Uuid::from_u128(PARENT_REPOSITORY), PARENT_GENERATION),
        (Uuid::from_u128(CHILD_REPOSITORY), CHILD_GENERATION),
        Uuid::from_u128(TRUSTED_RECEIPT),
    );
    let plan = Workspaces {
        workspaces: vec![
            fixture.updated_child(
                (
                    Uuid::from_u128(CHILD_PROJECT),
                    Uuid::from_u128(CHILD_REPOSITORY),
                    CHILD_GENERATION,
                ),
                (Uuid::from_u128(PARENT_REPOSITORY), &fixture.parent_a),
                (&fixture.child_a, &fixture.child_c),
            ),
            fixture.second_child(
                Uuid::from_u128(SECOND_PROJECT),
                Uuid::from_u128(SECOND_REPOSITORY),
                Uuid::from_u128(PARENT_REPOSITORY),
                &fixture.parent_a,
            ),
        ],
        submodule_pin_update_v1: Some(envelope.clone()),
        ..Workspaces::default()
    };
    plans.lock().unwrap().insert(attempt, plan.clone());
    let child_main_before = central.head("refs/heads/child-main").unwrap();
    let child_task_before = central.head("refs/heads/aq/child-task").unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let first_node = config(state.path()).node(remote(&central));
    let grant = central.grant("m6-restart", None);
    runtime.block_on(async {
        first_node
            .start(attempt, primary.clone(), grant)
            .await
            .unwrap();
        first_node
            .start_siblings(attempt, &primary, Duration::from_secs(30), true)
            .await
            .unwrap();
    });
    let index_after_first = index_bytes(&primary);
    let journal_after_first = load_journal(&primary).unwrap().unwrap();
    assert_eq!(journal_after_first.phase, PinUpdatePhase::IndexUpdated);
    assert_eq!(
        staged_entry(&primary, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", fixture.child_c)
    );

    // Restart: new NodeGit and new Node over the same durable state.
    drop(first_node);
    let restarted_git = node(state.path());
    let authority = RecordedPinAuthority::new(envelope.clone());
    let reused = restarted_git
        .apply_pin_update(&remote(&central), &primary, &plan, &envelope, &authority)
        .unwrap();
    assert_eq!(reused, PinUpdateOutcome::Reused);
    assert_eq!(
        index_bytes(&primary),
        index_after_first,
        "restart must reuse the exact index without rewriting it"
    );
    assert_eq!(
        load_journal(&primary).unwrap().unwrap(),
        journal_after_first
    );

    // Live HTTP start_siblings replay after restart also reuses the verified transition.
    let restarted_node = config(state.path()).node(remote(&central));
    runtime.block_on(async {
        restarted_node
            .start_siblings(attempt, &primary, Duration::from_secs(30), true)
            .await
            .unwrap();
    });
    assert_eq!(index_bytes(&primary), index_after_first);

    // First parent build succeeds and delivers via finish_result; retry reuses frozen commit.
    std::fs::write(primary.join("a.txt"), "rebuilt parent after restart\n").unwrap();
    let mut frozen = None;
    let pushed = runtime.block_on(async {
        restarted_node
            .finish_siblings(attempt, &primary, None)
            .await
            .unwrap();
        restarted_node
            .finish_result(primary.clone(), attempt, None, None, async |head| {
                frozen = Some(head);
                Ok(())
            })
            .await
            .unwrap()
    });
    let frozen = frozen.unwrap();
    let Pushed::Pushed { commit, task_ref } = &pushed else {
        panic!("not pushed");
    };
    assert_eq!(commit, &frozen.hex);
    assert_eq!(
        git(&primary, &["ls-tree", commit, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", fixture.child_a)
    );
    assert_eq!(
        staged_entry(&primary, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", fixture.child_c)
    );
    // Retrying finish_result after another restart reuses frozen commit.
    let third_node = config(state.path()).node(remote(&central));
    let retried = runtime
        .block_on(third_node.finish_result(
            primary.clone(),
            attempt,
            None,
            Some(frozen.clone()),
            async |_| panic!("frozen commit must be reused on retry"),
        ))
        .unwrap();
    assert_eq!(retried, pushed);

    // Central service publishes candidate C from the outgoing source commit (source OID != candidate OID).
    let published_c =
        publish_candidate_on_central(&central, commit, "deps/shared", &fixture.child_c);
    assert_ne!(&published_c, commit);
    git(&central.remote(), &["update-ref", task_ref, &published_c]);

    // Retrying a parent build in a follow-up attempt on the candidate commit (now ordinary work at C).
    let attempt2 = Uuid::from_u128(622);
    let primary2 = at(state.path(), 622);
    let mut grant2 = central.grant("m6-restart", Some(published_c.clone()));
    grant2.base = fixture.parent_a.clone();
    let ordinary_plan = Workspaces {
        workspaces: vec![
            fixture.updated_child(
                (
                    Uuid::from_u128(CHILD_PROJECT),
                    Uuid::from_u128(CHILD_REPOSITORY),
                    CHILD_GENERATION,
                ),
                (Uuid::from_u128(PARENT_REPOSITORY), &published_c),
                (&fixture.child_c, &fixture.child_c),
            ),
            fixture.second_child(
                Uuid::from_u128(SECOND_PROJECT),
                Uuid::from_u128(SECOND_REPOSITORY),
                Uuid::from_u128(PARENT_REPOSITORY),
                &published_c,
            ),
        ],
        submodule_pin_update_v1: None,
        ..Workspaces::default()
    };
    plans.lock().unwrap().insert(attempt2, ordinary_plan);
    runtime.block_on(async {
        third_node
            .start(attempt2, primary2.clone(), grant2)
            .await
            .unwrap();
        third_node
            .start_siblings(attempt2, &primary2, Duration::from_secs(30), true)
            .await
            .unwrap();
        std::fs::write(primary2.join("a.txt"), "retried parent build\n").unwrap();
        third_node
            .finish_siblings(attempt2, &primary2, None)
            .await
            .unwrap();
        third_node
            .finish(primary2.clone(), "AQ attempt m6 retry".into())
            .await
            .unwrap();
    });

    // Child repository was NEVER republished or modified across all restarts and retries.
    assert!(central.child_pushes().is_empty());
    assert_eq!(
        central.head("refs/heads/child-main").unwrap(),
        child_main_before
    );
    assert_eq!(
        central.head("refs/heads/aq/child-task").unwrap(),
        child_task_before
    );
    println!(
        "evidence: m6-restart-retry first_commit={commit} child_pushes=0 operation_id={}",
        envelope.operation_id
    );
}

/// AC 5: interrupt between fetching C and changing the index, then restart.
/// Replay applies the authorized update once, checks the actual old pin, and
/// never silently mounts B or republishes the child.
#[test]
fn interrupt_between_fetch_c_and_index_edit_replays_once_and_checks_actual_old_pin() {
    let h = Harness::new();

    // Variant A: clean interruption between fetch C and index edit, then restart & replay.
    {
        let wt = h.start_parent(631, None);
        let env = h.envelope(631, 7311, TRUSTED_RECEIPT);
        let plan = h.plan(env.clone());
        h.seal_plan(&wt.path, &plan);
        let authority = RecordedPinAuthority::new(env.clone());

        // Phase 1 completes (C fetched), process interrupts BEFORE Phase 2 (index edit).
        let journal = h
            .node
            .prepare_pin_update_child(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap();
        assert_eq!(journal.phase, PinUpdatePhase::ChildFetched);
        assert_eq!(
            staged_entry(&wt.path, "deps/shared"),
            format!("160000 {} 0\tdeps/shared", h.fixture.child_a),
            "index still holds A before Phase 2"
        );
        // Mounting or staging is refused while interrupted before index edit.
        assert!(require_applied(&wt.path, &plan).is_err());

        // Simulate restart: new NodeGit instance over the same state directory.
        let restarted = node(h.state.path());
        let outcome = restarted
            .apply_pin_update(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap();
        assert_eq!(outcome, PinUpdateOutcome::Applied);
        assert_eq!(
            load_journal(&wt.path).unwrap().unwrap().phase,
            PinUpdatePhase::IndexUpdated
        );
        assert_eq!(
            staged_entry(&wt.path, "deps/shared"),
            format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
        );
        assert!(require_applied(&wt.path, &plan).unwrap().is_some());
        let child_path = checkout_path(&wt.path, Uuid::from_u128(CHILD_PROJECT));
        assert_eq!(
            std::fs::read(child_path.join("shared.txt")).unwrap(),
            CHILD_C_BYTES,
            "never silently mounts B"
        );

        // Second replay after IndexUpdated is a no-op reuse.
        let again = restarted
            .apply_pin_update(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap();
        assert_eq!(again, PinUpdateOutcome::Reused);
    }

    // Variant B: interrupted at ChildFetched, index mutated to conflicting pin D before restart.
    // Replay checks the actual old pin and refuses with PinConflict showing both revisions.
    {
        let wt = h.start_parent(632, None);
        let env = h.envelope(632, 7312, TRUSTED_RECEIPT);
        let plan = h.plan(env.clone());
        h.seal_plan(&wt.path, &plan);
        let authority = RecordedPinAuthority::new(env.clone());

        h.node
            .prepare_pin_update_child(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap();
        let info = format!("160000,{},deps/shared", h.fixture.child_d);
        git(&wt.path, &["update-index", "--cacheinfo", &info]);
        let before = index_bytes(&wt.path);

        let restarted = node(h.state.path());
        let err = restarted
            .apply_pin_update(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap_err();
        let conflict = err
            .downcast_ref::<PinConflict>()
            .expect("replay must detect actual old pin mismatch");
        assert_eq!(conflict.expected_old_oid, h.fixture.child_a);
        assert_eq!(
            conflict.actual_oid.as_deref(),
            Some(h.fixture.child_d.as_str())
        );
        assert_eq!(conflict.requested_oid, h.fixture.child_c);
        assert_eq!(index_bytes(&wt.path), before);
        assert!(require_applied(&wt.path, &plan).is_err());
    }

    // Variant C: crash right after git update-index succeeded and before IndexUpdated was written.
    {
        let wt = h.start_parent(633, None);
        let env = h.envelope(633, 7313, TRUSTED_RECEIPT);
        let plan = h.plan(env.clone());
        h.seal_plan(&wt.path, &plan);
        let authority = RecordedPinAuthority::new(env.clone());

        h.node
            .prepare_pin_update_child(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap();
        let info = format!("160000,{},deps/shared", h.fixture.child_c);
        git(&wt.path, &["update-index", "--cacheinfo", &info]);

        let restarted = node(h.state.path());
        let outcome = restarted
            .apply_pin_update(&h.remote, &wt.path, &plan, &env, &authority)
            .unwrap();
        assert_eq!(outcome, PinUpdateOutcome::Reused);
        assert_eq!(
            load_journal(&wt.path).unwrap().unwrap().phase,
            PinUpdatePhase::IndexUpdated
        );
    }

    h.assert_no_child_pushes();
}

/// AC 4: conflicting newer pin with both revisions visible across index check,
/// `update_from_main` merge conflict, and central task-ref push conflict.
#[test]
fn conflicting_newer_pin_exposes_both_revisions_in_index_merge_and_push() {
    let h = Harness::new();
    h.central.reject_gitlink_and_modules_changes();

    // 1. Parent HEAD already at conflicting newer pin D while transition expects old_oid A.
    let wt_d = h.start_parent(641, Some(&h.fixture.parent_d));
    let mut env = h.envelope(641, 7411, TRUSTED_RECEIPT);
    env.payload.parent_commit = h.fixture.parent_d.clone();
    let plan = h.plan(env.clone());
    let authority = RecordedPinAuthority::new(env.clone());
    let err = h
        .node
        .apply_pin_update(&h.remote, &wt_d.path, &plan, &env, &authority)
        .unwrap_err();
    assert!(
        err.to_string().contains("submodule gitlinks differ")
            || err.to_string().contains("pin conflict"),
        "{err:#}"
    );
    assert_eq!(
        staged_entry(&wt_d.path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", h.fixture.child_d)
    );

    // 2. Candidate branch commits parent edit keeping A while central publishes A -> C,
    //    and parent main independently advances A -> D: `update_from_main` surfaces
    //    GitlinkMergeConflict with both C (ours) and D (theirs) visible.
    let wt_c = h.start_parent(642, None);
    let env_c = h.envelope(642, 7412, TRUSTED_RECEIPT);
    let plan_c = h.plan(env_c.clone());
    h.seal_plan(&wt_c.path, &plan_c);
    let auth_c = RecordedPinAuthority::new(env_c.clone());
    h.node
        .apply_pin_update(&h.remote, &wt_c.path, &plan_c, &env_c, &auth_c)
        .unwrap();
    std::fs::write(wt_c.path.join("a.txt"), "candidate edit before publish\n").unwrap();
    let Pushed::Pushed {
        commit: source_c,
        task_ref,
    } = h.node.finish(&h.remote, &wt_c, "parent source A").unwrap()
    else {
        panic!("parent source not pushed");
    };
    assert_eq!(
        git(&wt_c.path, &["ls-tree", &source_c, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", h.fixture.child_a)
    );
    let parent_c =
        publish_candidate_on_central(&h.central, &source_c, "deps/shared", &h.fixture.child_c);
    git(&h.central.remote(), &["update-ref", &task_ref, &parent_c]);

    // Move central `refs/heads/main` to `parent_d` (conflicting newer pin D).
    git(
        &h.central.remote(),
        &["update-ref", "refs/heads/main", &h.fixture.parent_d],
    );
    let mut merge_grant = h.central.grant("m6-642", Some(parent_c.clone()));
    merge_grant.base = h.fixture.parent_a.clone();
    merge_grant.update_from_main = true;
    let merge_path = at(h.state.path(), 643);
    let err = h
        .node
        .start(&h.remote, &merge_grant, Uuid::from_u128(643), &merge_path)
        .unwrap_err();
    let merge_conflict = err
        .downcast_ref::<GitlinkMergeConflict>()
        .expect("conflicting gitlink merge must report both revisions");
    assert_eq!(merge_conflict.path, "deps/shared");
    assert_eq!(
        merge_conflict.base_oid.as_deref(),
        Some(h.fixture.child_a.as_str())
    );
    assert_eq!(
        merge_conflict.ours_oid.as_deref(),
        Some(h.fixture.child_c.as_str())
    );
    assert_eq!(
        merge_conflict.theirs_oid.as_deref(),
        Some(h.fixture.child_d.as_str())
    );

    // 3. Push conflict when task ref already moved to `parent_d`: outgoing source
    //    commit (keeping A + parent edit) is preserved at `refs/aq/unpushed/<attempt>`
    //    while live index keeps C and central task ref holds D.
    git(
        &h.central.remote(),
        &["update-ref", &task_ref, &h.fixture.parent_d],
    );
    let wt_push = h.start_parent(644, Some(&h.fixture.parent_a));
    let mut wt_push_same_ref = wt_push.clone();
    wt_push_same_ref.grant.task_ref = task_ref.clone();
    wt_push_same_ref.grant.lease = Some(parent_c);
    let env_p = h.envelope(644, 7414, TRUSTED_RECEIPT);
    let plan_p = h.plan(env_p.clone());
    h.seal_plan(&wt_push.path, &plan_p);
    let auth_p = RecordedPinAuthority::new(env_p.clone());
    h.node
        .apply_pin_update(&h.remote, &wt_push.path, &plan_p, &env_p, &auth_p)
        .unwrap();
    std::fs::write(wt_push.path.join("a.txt"), "conflict edit\n").unwrap();
    let pushed = h
        .node
        .finish(&h.remote, &wt_push_same_ref, "parent push conflict")
        .unwrap();
    assert_eq!(pushed, Pushed::Conflict);
    let unpushed = git(
        &wt_push.path,
        &["rev-parse", &unpushed_ref(wt_push.attempt)],
    );
    assert_eq!(
        git(&wt_push.path, &["ls-tree", &unpushed, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", h.fixture.child_a)
    );
    assert_eq!(
        staged_entry(&wt_push.path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
    );
    let remote_commit = h.central.head(&task_ref).unwrap();
    assert_eq!(
        git(
            &h.central.remote(),
            &["ls-tree", &remote_commit, "deps/shared"]
        ),
        format!("160000 commit {}\tdeps/shared", h.fixture.child_d)
    );
    h.assert_no_child_pushes();
    println!(
        "evidence: m6-conflict base={} ours_c={} theirs_d={} unpushed={unpushed} remote={remote_commit}",
        h.fixture.child_a, h.fixture.child_c, h.fixture.child_d
    );
}

#[test]
fn receiving_fixture_rejects_gitlink_and_modules_changes_including_transient_reverts() {
    let h = Harness::new();
    h.central.reject_gitlink_and_modules_changes();

    let wt = h.start_parent(901, None);
    let url = h.remote.url(&wt.grant.endpoint);
    let push_via = |target: &str, commit: &str| {
        let mut cmd = Command::new(git_executable());
        cmd.arg("-C")
            .arg(&wt.path)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "push",
                "--no-verify",
                "--force",
                &url,
                &format!("{commit}:{target}"),
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        h.remote.apply(&mut cmd, Scope::Attempt(wt.attempt));
        cmd.output().unwrap()
    };

    // 1. Direct commit changing gitlink A -> C is rejected by central receiving fixture.
    let info_c = format!("160000,{},deps/shared", h.fixture.child_c);
    git(&wt.path, &["update-index", "--cacheinfo", &info_c]);
    git(&wt.path, &["commit", "--quiet", "-m", "move gitlink to C"]);
    let moved_c = git(&wt.path, &["rev-parse", "HEAD"]);
    let rejected = push_via("refs/heads/aq/m9a-direct-move", &moved_c);
    assert!(
        !rejected.status.success(),
        "receiving fixture must reject gitlink move: {}",
        String::from_utf8_lossy(&rejected.stderr)
    );

    // 2. Transient gitlink change A -> C later reverted C -> A is also rejected.
    let info_a = format!("160000,{},deps/shared", h.fixture.child_a);
    git(&wt.path, &["update-index", "--cacheinfo", &info_a]);
    git(
        &wt.path,
        &["commit", "--quiet", "-m", "revert gitlink to A"],
    );
    let reverted = git(&wt.path, &["rev-parse", "HEAD"]);
    let rejected_transient = push_via("refs/heads/aq/m9a-transient-pin", &reverted);
    assert!(
        !rejected_transient.status.success(),
        "receiving fixture must reject transient gitlink change: {}",
        String::from_utf8_lossy(&rejected_transient.stderr)
    );

    // 3. Transient .gitmodules change later reverted is also rejected.
    git(
        &wt.path,
        &["reset", "--quiet", "--hard", &h.fixture.parent_a],
    );
    let original_modules = std::fs::read(wt.path.join(".gitmodules")).unwrap();
    std::fs::write(
        wt.path.join(".gitmodules"),
        "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = https://evil.invalid/x.git\n",
    )
    .unwrap();
    git(&wt.path, &["add", ".gitmodules"]);
    git(&wt.path, &["commit", "--quiet", "-m", "change gitmodules"]);
    std::fs::write(wt.path.join(".gitmodules"), &original_modules).unwrap();
    git(&wt.path, &["add", ".gitmodules"]);
    git(&wt.path, &["commit", "--quiet", "-m", "revert gitmodules"]);
    let reverted_modules = git(&wt.path, &["rev-parse", "HEAD"]);
    let rejected_modules = push_via("refs/heads/aq/m9a-transient-mod", &reverted_modules);
    assert!(
        !rejected_modules.status.success(),
        "receiving fixture must reject transient .gitmodules change: {}",
        String::from_utf8_lossy(&rejected_modules.stderr)
    );

    // 4. Ordinary parent code commit keeping A and exact .gitmodules succeeds.
    git(
        &wt.path,
        &["reset", "--quiet", "--hard", &h.fixture.parent_a],
    );
    std::fs::write(wt.path.join("a.txt"), "clean code edit\n").unwrap();
    git(&wt.path, &["add", "a.txt"]);
    git(&wt.path, &["commit", "--quiet", "-m", "code only"]);
    let clean = git(&wt.path, &["rev-parse", "HEAD"]);
    let accepted = push_via("refs/heads/aq/m9a-clean", &clean);
    assert!(
        accepted.status.success(),
        "clean parent code edit must be accepted: {}",
        String::from_utf8_lossy(&accepted.stderr)
    );
}

/// Criterion 2: pin-only update (no parent edits) keeps outgoing source equal
/// to original base `parent_a` without inventing an empty commit, while
/// keeping `C` in the live index and preserving exact operation receipts.
#[test]
fn pin_only_update_keeps_base_source_without_inventing_commit_and_retains_truthful_evidence() {
    let h = Harness::new();
    h.central.reject_gitlink_and_modules_changes();
    let wt = h.start_parent(902, None);
    let envelope = h.envelope(902, 7902, TRUSTED_RECEIPT);
    let plan = h.plan(envelope.clone());
    h.seal_plan(&wt.path, &plan);
    let authority = RecordedPinAuthority::new(envelope.clone());

    assert_eq!(
        h.node
            .apply_pin_update(&h.remote, &wt.path, &plan, &envelope, &authority)
            .unwrap(),
        PinUpdateOutcome::Applied
    );
    let live_index_before = index_bytes(&wt.path);

    // Copy-back / archive omission removes placeholders with zero parent file edits.
    let omit_placeholders = |root: &Path| {
        let _ = std::fs::remove_dir(root.join("deps/shared"));
        let _ = std::fs::remove_dir(root.join("deps/other"));
    };

    #[cfg(feature = "environment-try")]
    {
        let tried = h
            .node
            .checkpoint(&h.remote, &wt, "AQ try pin-only", None, |tree| {
                omit_placeholders(tree);
                Ok(())
            })
            .unwrap();
        assert_eq!(tried, h.fixture.parent_a, "try must not invent a commit");
        assert_eq!(
            h.central.head(&crate::try_ref(wt.attempt)),
            Some(h.fixture.parent_a.clone())
        );

        let recorded = h
            .node
            .record(&wt, "AQ record pin-only", None, |tree| {
                omit_placeholders(tree);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            recorded, h.fixture.parent_a,
            "record must not invent a commit"
        );
        assert_eq!(git(&wt.path, &["rev-parse", "HEAD"]), h.fixture.parent_a);
    }

    omit_placeholders(&wt.path);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let async_node = config(h.state.path()).node(remote(&h.central));
    let mut frozen = None;
    let pushed = runtime
        .block_on(
            async_node.finish_result(wt.path.clone(), wt.attempt, None, None, async |head| {
                frozen = Some(head);
                Ok(())
            }),
        )
        .unwrap();
    let frozen = frozen.unwrap();
    assert_eq!(
        frozen.hex, h.fixture.parent_a,
        "pin-only result must equal original base without inventing a commit"
    );
    assert_eq!(
        pushed,
        Pushed::Pushed {
            task_ref: wt.grant.task_ref.clone(),
            commit: h.fixture.parent_a.clone(),
        }
    );
    assert_eq!(
        h.central.head(&wt.grant.task_ref),
        Some(h.fixture.parent_a.clone())
    );
    assert_eq!(git(&wt.path, &["rev-parse", "HEAD"]), h.fixture.parent_a);
    assert_eq!(
        index_bytes(&wt.path),
        live_index_before,
        "pin-only commit path must leave live C index byte-identical"
    );
    assert_eq!(
        staged_entry(&wt.path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
    );
    assert_eq!(
        staged_entry(&wt.path, "deps/other"),
        format!("160000 {} 0\tdeps/other", h.fixture.second_pin)
    );
    assert_eq!(
        git(&wt.path, &["rev-parse", ":.gitmodules"]),
        h.fixture.modules_blob
    );

    // Retry with frozen == parent_a reuses the exact pushed ref without pushing again.
    let receives_before = h.central.requests("POST git-receive-pack");
    let retried = runtime
        .block_on(async_node.finish_result(
            wt.path.clone(),
            wt.attempt,
            None,
            Some(frozen),
            async |_| panic!("pin-only frozen base must be reused"),
        ))
        .unwrap();
    assert_eq!(retried, pushed);
    assert_eq!(h.central.requests("POST git-receive-pack"), receives_before);

    let journal = load_journal(&wt.path).unwrap().unwrap();
    assert_eq!(journal.phase, PinUpdatePhase::IndexUpdated);
    assert_eq!(journal.envelope.operation_id, envelope.operation_id);
    assert_eq!(journal.envelope.attempt_id, envelope.attempt_id);
    assert_eq!(
        journal.delivered_pin_receipt.delivery_receipt_id,
        Some(Uuid::from_u128(TRUSTED_RECEIPT))
    );
    assert_eq!(journal.original_pin_receipt.commit_oid, h.fixture.child_a);
    assert_eq!(journal.delivered_pin_receipt.commit_oid, h.fixture.child_c);
    h.assert_no_child_pushes();
}

/// Criteria 1 & 2: when a writable sibling is the submodule parent, `start_siblings`
/// mounts delivered C and updates the sibling's live index to C while
/// `finish_siblings` keeps outgoing source at A and rejects tampered pins.
#[test]
fn writable_sibling_parent_pin_update_keeps_a_in_outgoing_source_and_c_in_live_index() {
    let plans: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<Uuid, Workspaces>>> =
        Default::default();
    let served = plans.clone();
    let results: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
    let received = results.clone();
    let central = Central::start_with(
        axum::Router::new()
            .route(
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
            )
            .route(
                "/v1/git/grants/{attempt}/workspaces/result",
                axum::routing::put(move |axum::Json(value): axum::Json<Value>| async move {
                    received.lock().unwrap().push(value);
                    axum::http::StatusCode::NO_CONTENT
                }),
            ),
    );
    let primary_grant = central.grant("m9a-primary", None);
    let fixture = central.submodule_pin_update_fixture();
    central.reject_gitlink_and_modules_changes();

    let sibling_project = Uuid::from_u128(21);
    let sibling_repo = Uuid::from_u128(22);
    let child_project = Uuid::from_u128(CHILD_PROJECT);
    let child_repo = Uuid::from_u128(CHILD_REPOSITORY);
    let second_project = Uuid::from_u128(SECOND_PROJECT);
    let second_repo = Uuid::from_u128(SECOND_REPOSITORY);

    let attempt = Uuid::from_u128(903);
    let envelope = fixture.envelope(
        (Uuid::from_u128(7903), attempt),
        (sibling_repo, 4),
        (child_repo, CHILD_GENERATION),
        Uuid::from_u128(TRUSTED_RECEIPT),
    );
    let plan = Workspaces {
        workspaces: vec![
            workspaces::Project {
                project_id: sibling_project,
                project_revision: 1,
                binding_generation: 4,
                access: Access::Write,
                checkout_head: fixture.parent_a.clone(),
                lfs_v1: None,
                submodule_v1: None,
                git: Grant {
                    endpoint: format!("/v1/git/workspaces/{sibling_project}/{sibling_repo}"),
                    repository_id: sibling_repo,
                    base: fixture.parent_a.clone(),
                    task_ref: "refs/heads/aq/m9a-sibling".into(),
                    lease: None,
                    update_from_main: false,
                    allow_merge: false,
                    optional_history: false,
                    branches: Default::default(),
                },
            },
            fixture.updated_child(
                (child_project, child_repo, CHILD_GENERATION),
                (sibling_repo, &fixture.parent_a),
                (&fixture.child_a, &fixture.child_c),
            ),
            fixture.second_child(second_project, second_repo, sibling_repo, &fixture.parent_a),
        ],
        submodule_pin_update_v1: Some(envelope),
        ..Workspaces::default()
    };
    plans.lock().unwrap().insert(attempt, plan);

    let state = tempfile::tempdir().unwrap();
    let primary = at(state.path(), 903);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let async_node = config(state.path()).node(remote(&central));
    runtime.block_on(async {
        async_node
            .start(attempt, primary.clone(), primary_grant)
            .await
            .unwrap();
        async_node
            .start_siblings(attempt, &primary, Duration::from_secs(30), true)
            .await
            .unwrap();
    });

    let sibling_path = checkout_path(&primary, sibling_project);
    let child_path = checkout_path(&primary, child_project);
    assert_eq!(git(&child_path, &["rev-parse", "HEAD"]), fixture.child_c);
    assert_eq!(
        staged_entry(&sibling_path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", fixture.child_c)
    );

    // Tampered live index on the writable sibling parent (either target pin or
    // unchanged sibling pin) refuses snapshot projection before touching output.
    #[cfg(feature = "environment-try")]
    {
        let before = index_bytes(&sibling_path);
        let bad = format!("160000,{},deps/shared", fixture.child_d);
        git(&sibling_path, &["update-index", "--cacheinfo", &bad]);
        let wt_primary = NodeGit::open(&primary).unwrap();
        let err = node(state.path())
            .checkpoint(&remote(&central), &wt_primary, "try", None, |_| Ok(()))
            .unwrap_err();
        assert!(err.downcast_ref::<PinConflict>().is_some(), "{err:#}");
        std::fs::write(
            git(
                &sibling_path,
                &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            ),
            &before,
        )
        .unwrap();

        let bad_other = format!("160000,{},deps/other", fixture.child_d);
        git(&sibling_path, &["update-index", "--cacheinfo", &bad_other]);
        let err = node(state.path())
            .checkpoint(
                &remote(&central),
                &wt_primary,
                "try other",
                None,
                |_| Ok(()),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("unrelated submodule pins"),
            "{err:#}"
        );
        std::fs::write(
            git(
                &sibling_path,
                &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            ),
            &before,
        )
        .unwrap();
    }

    // Sibling edit + finish_siblings keeps A on outgoing branch and C in sibling live index.
    std::fs::write(sibling_path.join("a.txt"), "sibling rebuilt with C\n").unwrap();
    let _ = std::fs::remove_dir(sibling_path.join("deps/shared"));
    runtime
        .block_on(async_node.finish_siblings(attempt, &primary, None))
        .unwrap();
    let pushed_sibling = central.head("refs/heads/aq/m9a-sibling").unwrap();
    assert_eq!(
        results.lock().unwrap().as_slice(),
        &[json!({
            "workspaces": [{
                "project_id": sibling_project,
                "repository_id": sibling_repo,
                "result": {"status": "pushed", "head": pushed_sibling},
            }]
        })]
    );
    assert_eq!(
        git(&sibling_path, &["ls-tree", &pushed_sibling, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", fixture.child_a)
    );
    assert_eq!(
        git(&sibling_path, &["ls-tree", &pushed_sibling, "deps/other"]),
        format!("160000 commit {}\tdeps/other", fixture.second_pin)
    );
    assert_eq!(
        git(&sibling_path, &["show", &format!("{pushed_sibling}:a.txt")]),
        "sibling rebuilt with C"
    );
    assert_eq!(
        staged_entry(&sibling_path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", fixture.child_c)
    );

    let seen = central.seen.lock().unwrap().clone();
    for ro in [child_project, second_project] {
        let needle = format!("/v1/git/workspaces/{ro}/");
        assert!(
            !seen
                .iter()
                .any(|req| req.contains(&needle) && req.contains("receive-pack")),
            "read-only child {ro} must never be pushed: {seen:?}"
        );
    }
}

/// Criterion 3: interrupt around both index edit and outgoing staging/transfer,
/// clean stale temp indexes, verify retained checkout, and reuse frozen commit
/// without rebuilding or hitting a stale lease.
#[test]
fn interrupt_and_resume_around_index_and_transfer_cleans_staging_and_avoids_stale_lease() {
    let h = Harness::new();
    h.central.reject_gitlink_and_modules_changes();
    let wt = h.start_parent(904, None);
    let envelope = h.envelope(904, 7904, TRUSTED_RECEIPT);
    let plan = h.plan(envelope.clone());
    h.seal_plan(&wt.path, &plan);
    let authority = RecordedPinAuthority::new(envelope.clone());

    // Interrupt after ChildFetched, then resume with refreshed worker.
    let phase1 = h
        .node
        .prepare_pin_update_child(&h.remote, &wt.path, &plan, &envelope, &authority)
        .unwrap();
    assert_eq!(phase1.phase, PinUpdatePhase::ChildFetched);
    let restarted = node(h.state.path());
    assert_eq!(
        restarted
            .apply_pin_update(&h.remote, &wt.path, &plan, &envelope, &authority)
            .unwrap(),
        PinUpdateOutcome::Applied
    );

    // Plant stale staging artifacts as if a previous attempt crashed mid-staging.
    let index = PathBuf::from(git(
        &wt.path,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    ));
    let index_dir = index.parent().unwrap();
    let stale_dir = index_dir.join("aq-pin-source-stale");
    std::fs::create_dir_all(&stale_dir).unwrap();
    std::fs::write(stale_dir.join("index"), b"stale").unwrap();
    std::fs::write(index_dir.join("index.aq-pin-source"), b"stale").unwrap();
    std::fs::write(index_dir.join("index.aq-pins"), b"stale").unwrap();

    // Interrupt transfer after central receives the push (drop_push with push_attempts=1).
    std::fs::write(wt.path.join("a.txt"), "resumed parent edit\n").unwrap();
    let mut cfg = config(h.state.path());
    cfg.push_attempts = 1;
    let flaky_node = cfg.node(remote(&h.central));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut frozen = None;
    h.central
        .drop_push
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err = runtime
        .block_on(
            flaky_node.finish_result(wt.path.clone(), wt.attempt, None, None, async |head| {
                frozen = Some(head);
                Ok(())
            }),
        )
        .unwrap_err();
    assert!(err.to_string().contains("failed"), "{err:#}");
    let frozen = frozen.unwrap();

    // No leaked staging index files remain in the worktree admin directory.
    for entry in std::fs::read_dir(index_dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(
            !name.starts_with("aq-pin-source-") && !name.starts_with("index.aq-"),
            "leaked staging artifact in index_dir: {name}"
        );
    }

    // Refreshed worker verifies retained checkout (HEAD=A+edit, live index=C) and resumes transfer once.
    let refreshed = config(h.state.path()).node(remote(&h.central));
    runtime
        .block_on(refreshed.verify_checkout(
            wt.attempt,
            wt.path.clone(),
            wt.grant.repository_id,
            wt.grant.task_ref.clone(),
            frozen.hex.clone(),
        ))
        .unwrap();
    let receives_before = h.central.requests("POST git-receive-pack");
    let pushed = runtime
        .block_on(refreshed.finish_result(
            wt.path.clone(),
            wt.attempt,
            None,
            Some(frozen.clone()),
            async |_| panic!("refreshed worker must not rebuild or invent a commit"),
        ))
        .unwrap();
    assert_eq!(
        pushed,
        Pushed::Pushed {
            task_ref: wt.grant.task_ref.clone(),
            commit: frozen.hex.clone(),
        }
    );
    assert_eq!(
        h.central.requests("POST git-receive-pack"),
        receives_before,
        "resumed transfer detected task_ref already at frozen commit"
    );
    assert_eq!(
        git(&wt.path, &["ls-tree", &frozen.hex, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", h.fixture.child_a)
    );
    assert_eq!(
        staged_entry(&wt.path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", h.fixture.child_c)
    );
}

/// Criterion 4: ordinary non-update tasks retain existing behavior and no
/// source projection or local index edit authorizes a normal pin edit.
#[test]
fn ordinary_non_update_tasks_retain_behavior_and_source_projection_never_authorizes_pin_edit() {
    let h = Harness::new();
    h.central.reject_gitlink_and_modules_changes();
    let wt = h.start_parent(905, None);
    let ordinary_plan = Workspaces {
        workspaces: vec![
            h.fixture.updated_child(
                (
                    Uuid::from_u128(CHILD_PROJECT),
                    Uuid::from_u128(CHILD_REPOSITORY),
                    1,
                ),
                (Uuid::from_u128(PARENT_REPOSITORY), &h.fixture.parent_a),
                (&h.fixture.child_a, &h.fixture.child_a),
            ),
            h.fixture.second_child(
                Uuid::from_u128(SECOND_PROJECT),
                Uuid::from_u128(SECOND_REPOSITORY),
                Uuid::from_u128(PARENT_REPOSITORY),
                &h.fixture.parent_a,
            ),
        ],
        submodule_pin_update_v1: None,
        ..Workspaces::default()
    };
    h.seal_plan(&wt.path, &ordinary_plan);

    // Without submodule_pin_update_v1, a manual live index edit to C is refused on finish.
    let info_c = format!("160000,{},deps/shared", h.fixture.child_c);
    git(&wt.path, &["update-index", "--cacheinfo", &info_c]);
    let err = h
        .node
        .finish(&h.remote, &wt, "unauthorized pin edit")
        .unwrap_err();
    assert!(err.downcast_ref::<PinsChanged>().is_some(), "{err:#}");

    // Also verify stray pin-update journal is refused in ordinary tasks.
    let fake_env = h.envelope(905, 7905, TRUSTED_RECEIPT);
    let fake_journal = make_journal(
        &fake_env,
        Uuid::from_u128(CHILD_PROJECT),
        PinUpdatePhase::IndexUpdated,
    );
    write_record(&journal_path(&wt.path), &fake_journal).unwrap();
    assert!(
        h.node
            .finish(&h.remote, &wt, "finish with stray journal")
            .is_err()
    );
    #[cfg(feature = "environment-try")]
    assert!(
        h.node
            .checkpoint(&h.remote, &wt, "try with stray journal", None, |_| Ok(()))
            .is_err()
    );
    std::fs::remove_file(journal_path(&wt.path)).unwrap();

    // Restore original index pin A; ordinary non-update edits succeed and keep A.
    let info_a = format!("160000,{},deps/shared", h.fixture.child_a);
    git(&wt.path, &["update-index", "--cacheinfo", &info_a]);
    std::fs::write(wt.path.join("a.txt"), "ordinary edit\n").unwrap();
    let Pushed::Pushed { commit, task_ref } =
        h.node.finish(&h.remote, &wt, "ordinary task").unwrap()
    else {
        panic!("ordinary push failed");
    };
    assert_eq!(h.central.head(&task_ref), Some(commit.clone()));
    assert_eq!(
        git(&wt.path, &["ls-tree", &commit, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", h.fixture.child_a)
    );
    assert_eq!(
        staged_entry(&wt.path, "deps/shared"),
        format!("160000 {} 0\tdeps/shared", h.fixture.child_a)
    );
}
