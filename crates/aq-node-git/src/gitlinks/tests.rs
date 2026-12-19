//! M5: every commit of a submodule parent keeps the authorized gitlinks and
//! `.gitmodules` exactly, whatever the copied-back tree did to the
//! placeholder, and child files never enter the parent's Git objects.
use super::*;
use crate::test_support::*;
use workspaces::Workspaces;

const PARENT_REPOSITORY: u128 = 7;

/// The staged entries at exactly `path` (`160000 <oid> 0\t<path>` for a
/// gitlink), read with a literal pathspec so glob characters match nothing else.
fn staged_pin(dir: &Path, path: &str) -> String {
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

/// The blob id `bytes` would have, without writing it anywhere.
fn blob_id(dir: &Path, bytes: &[u8]) -> String {
    let scratch = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(scratch.path(), bytes).unwrap();
    git(dir, &["hash-object", scratch.path().to_str().unwrap()])
}

/// Every object a commit reaches: the parent's Git objects for that result.
fn objects(dir: &Path, commit: &str) -> String {
    git(dir, &["rev-list", "--objects", commit])
}

/// Disposable distinct projects: parent P records `deps/shared` as a mode
/// 160000 gitlink to child A and declares it in a committed `.gitmodules`;
/// child main has advanced to B with other bytes.
struct Parent {
    central: Central,
    fixture: SubmoduleFixture,
    state: tempfile::TempDir,
    node: NodeGit,
    remote: Remote,
}

impl Parent {
    fn new() -> Self {
        let central = Central::start();
        let fixture = central.submodule_fixture();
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

    fn plan(&self) -> Workspaces {
        Workspaces {
            workspaces: vec![self.fixture.child(
                Uuid::from_u128(31),
                Uuid::from_u128(32),
                Uuid::from_u128(PARENT_REPOSITORY),
                &self.fixture.parent_a,
                &self.fixture.child_a,
            )],
            ..Workspaces::default()
        }
    }

    /// The attempt's trusted parent checkout at P, with its sealed plan.
    fn attempt(&self, attempt: u128) -> Worktree {
        let path = at(self.state.path(), attempt);
        let grant = self.central.grant(&format!("m5-{attempt}"), None);
        let wt = (self.node)
            .start(&self.remote, &grant, Uuid::from_u128(attempt), &path)
            .unwrap();
        assert_eq!(wt.start, self.fixture.parent_a);
        std::fs::write(
            path.with_extension("workspaces.json"),
            serde_json::to_vec(&self.plan()).unwrap(),
        )
        .unwrap();
        assert_eq!(self.pin(&path), self.expected_pin());
        wt
    }

    fn expected_pin(&self) -> String {
        format!("160000 {} 0\tdeps/shared", self.fixture.child_a)
    }

    fn pin(&self, dir: &Path) -> String {
        staged_pin(dir, "deps/shared")
    }

    /// The commit keeps the exact pin and declaration and holds no child file.
    fn assert_parent_only(&self, dir: &Path, commit: &str) {
        assert_eq!(
            git(dir, &["ls-tree", commit, "deps/shared"]),
            format!("160000 commit {}\tdeps/shared", self.fixture.child_a)
        );
        assert_eq!(
            git(dir, &["rev-parse", &format!("{commit}:.gitmodules")]),
            self.fixture.modules_blob
        );
        let reached = objects(dir, commit);
        for bytes in [CHILD_A_BYTES, CHILD_B_BYTES] {
            assert!(
                !reached.contains(&blob_id(dir, bytes)),
                "a child file entered the parent's objects"
            );
        }
        assert!(!reached.contains(&self.fixture.child_b));
    }
}

/// The copied-back tree's ordinary changes beside the child: they must all
/// stay visible to staging.
fn ordinary_edits(root: &Path) {
    std::fs::remove_file(root.join("a.txt")).unwrap();
    for (path, text) in [
        ("deps/shared2/x", "adjacent directory"),
        ("deps/shared.txt", "adjacent file"),
        ("deps/shared-old/y", "adjacent prefix"),
        ("deps/sh*red [x]/m", "metacharacters"),
        ("out/build.txt", "generated output"),
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
}

fn assert_ordinary_edits(dir: &Path, commit: &str) {
    let files = git(dir, &["ls-tree", "-r", "--name-only", "-z", commit]);
    let files: Vec<&str> = files.split('\0').collect();
    for path in [
        "deps/shared2/x",
        "deps/shared.txt",
        "deps/shared-old/y",
        "deps/sh*red [x]/m",
        "out/build.txt",
    ] {
        assert!(files.contains(&path), "{path} missing from {files:?}");
    }
    assert!(!files.contains(&"a.txt"), "the deletion was staged");
}

/// A repository of its own with six gitlinks whose paths hold glob
/// characters, beside similarly named ordinary paths.
#[test]
fn literal_exclusions_keep_six_gitlinks_and_every_adjacent_or_metacharacter_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "--quiet", "-b", "main"]);
    std::fs::write(root.join("keep.txt"), "keep").unwrap();
    std::fs::write(root.join("gone.txt"), "gone").unwrap();
    let paths = [
        "deps/shared",
        "deps/c*1",
        "deps/c?2",
        "deps/[c]3",
        "deps/c 4",
        "vendor/lib",
    ];
    let mut modules = String::new();
    for (i, path) in paths.iter().enumerate() {
        modules.push_str(&format!(
            "[submodule \"m{i}\"]\n\tpath = {path}\n\turl = https://example.invalid/m{i}.git\n"
        ));
    }
    std::fs::write(root.join(".gitmodules"), &modules).unwrap();
    git(root, &["add", "--all"]);
    let oid = |i: usize| format!("{i}").repeat(40);
    for (i, path) in paths.iter().enumerate() {
        let info = format!("160000,{},{path}", oid(i + 1));
        git(root, &["update-index", "--add", "--cacheinfo", &info]);
        std::fs::create_dir_all(root.join(path)).unwrap();
    }
    git(root, &["commit", "--quiet", "-m", "parent"]);
    let modules_blob = git(root, &["rev-parse", "HEAD:.gitmodules"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    let children: Vec<_> = (paths.iter().enumerate())
        .map(|(i, path)| SubmoduleSource {
            parent_repository_id: Uuid::from_u128(PARENT_REPOSITORY),
            parent_commit: head.clone(),
            modules_blob_oid: modules_blob.clone(),
            path: (*path).into(),
            gitlink_oid: oid(i + 1),
        })
        .collect();
    let gitlinks = || {
        let staged = git(root, &["ls-files", "--stage"]);
        (staged.lines())
            .filter(|l| l.starts_with("160000 "))
            .count()
    };
    // Every placeholder removed (an archive that omits the mount points),
    // with adjacent paths a glob reading of the child paths would match.
    let adjacent = [
        "deps/cx1",
        "deps/cz2",
        "deps/c3",
        "deps/shared2/f",
        "deps/shared.txt",
        "deps/c 4 old",
        "vendor/lib.rs",
        "vendor/libs/f",
    ];
    let reset = || {
        git(root, &["reset", "--quiet", "--hard"]);
        git(root, &["clean", "-fdq"]);
        for path in paths {
            let _ = std::fs::remove_dir(root.join(path));
        }
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        for path in adjacent {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, path).unwrap();
        }
    };

    // The bug: a plain `add --all` stages every removed placeholder as a
    // deleted gitlink.
    reset();
    git(root, &["add", "--all"]);
    assert_eq!(gitlinks(), 0, "plain staging deleted the gitlinks");
    println!(
        "evidence: m5-deletion-bug plain_add_gitlinks=0 of {}",
        paths.len()
    );

    // A glob (non-literal) exclusion also hides adjacent ordinary files.
    reset();
    git(root, &["add", "--all", "--", ".", ":(top,exclude)deps/c*1"]);
    assert!(staged_pin(root, "deps/cx1").is_empty(), "glob hides cx1");

    // The fix: literal exclusions from the root keep all six exact pins and
    // the declaration, and every ordinary add and deletion stays visible.
    reset();
    let node = node(dir.path());
    node.stage(root, &children).unwrap();
    assert_eq!(gitlinks(), paths.len());
    for (i, path) in paths.iter().enumerate() {
        assert_eq!(
            staged_pin(root, path),
            format!("160000 {} 0\t{path}", oid(i + 1))
        );
    }
    for path in adjacent {
        assert!(!staged_pin(root, path).is_empty(), "{path} not staged");
    }
    assert!(staged_pin(root, "gone.txt").is_empty(), "deletion staged");
    assert!(!staged_pin(root, "keep.txt").is_empty());
    println!(
        "evidence: m5-literal-exclusions gitlinks={} adjacent_staged={}",
        gitlinks(),
        adjacent.len()
    );
    assert_eq!(
        exclusions(&children[1..2]),
        [":(top,exclude,literal)deps/c*1"]
    );
}

/// Completion: the placeholder removed before staging, ordinary edits beside
/// it, and the pushed result still pins exactly A with no child bytes.
#[test]
fn completion_keeps_the_exact_gitlink_after_the_placeholder_was_removed() {
    let parent = Parent::new();
    let wt = parent.attempt(501);
    let path = &wt.path;
    // Reproduce first, on the trusted worktree itself, then put it back.
    std::fs::remove_dir(path.join("deps/shared")).unwrap();
    git(path, &["add", "--all"]);
    assert_eq!(parent.pin(path), "", "plain staging deleted the gitlink");
    git(path, &["reset", "--quiet"]);
    assert_eq!(parent.pin(path), parent.expected_pin());

    ordinary_edits(path);
    let Pushed::Pushed { commit, task_ref } = parent
        .node
        .finish(&parent.remote, &wt, "AQ attempt m5")
        .unwrap()
    else {
        panic!("not pushed")
    };
    assert_eq!(parent.central.head(&task_ref), Some(commit.clone()));
    parent.assert_parent_only(path, &commit);
    assert_ordinary_edits(path, &commit);
    assert_eq!(parent.pin(path), parent.expected_pin());
    assert_eq!(
        git(path, &["rev-parse", ":.gitmodules"]),
        parent.fixture.modules_blob
    );
}

/// Altered declarations, new gitlinks and replaced pins never reach the
/// trusted baseline, and a refused commit keeps the index byte for byte and
/// every edit on disk for the owner.
#[test]
fn altered_declarations_and_replaced_pins_never_mutate_the_baseline() {
    let parent = Parent::new();
    // A changed `.gitmodules` (a new URL to follow) is refused.
    let wt = parent.attempt(511);
    let path = &wt.path;
    std::fs::write(path.join("a.txt"), "edited parent\n").unwrap();
    std::fs::write(
        path.join(".gitmodules"),
        "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = https://attacker.invalid/x.git\n",
    )
    .unwrap();
    let before = index_bytes(path);
    let error = parent
        .node
        .finish(&parent.remote, &wt, "altered")
        .unwrap_err();
    assert!(error.downcast_ref::<PinsChanged>().is_some(), "{error:#}");
    assert_eq!(index_bytes(path), before, "index restored exactly");
    assert_eq!(git(path, &["rev-parse", "HEAD"]), wt.start);
    assert!(parent.central.head(&wt.grant.task_ref).is_none());
    assert_eq!(
        std::fs::read_to_string(path.join("a.txt")).unwrap(),
        "edited parent\n",
        "the parent edit stays recoverable"
    );
    assert!(
        std::fs::read_to_string(path.join(".gitmodules"))
            .unwrap()
            .contains("attacker"),
        "the suspicious declaration stays as evidence"
    );
    assert_eq!(parent.pin(path), parent.expected_pin());

    // A new embedded repository elsewhere would become a new gitlink.
    let wt = parent.attempt(512);
    let path = &wt.path;
    let nested = path.join("deps/extra");
    std::fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "--quiet"]);
    std::fs::write(nested.join("f"), "x").unwrap();
    git(&nested, &["add", "f"]);
    git(&nested, &["commit", "--quiet", "-m", "nested"]);
    let before = index_bytes(path);
    let error = parent
        .node
        .finish(&parent.remote, &wt, "extra")
        .unwrap_err();
    assert!(error.downcast_ref::<PinsChanged>().is_some(), "{error:#}");
    assert_eq!(index_bytes(path), before);
    assert!(nested.join("f").is_file());

    // The placeholder replaced by a file, or by a checkout of B: the pin
    // stays A and nothing of the replacement is committed.
    for (attempt, replace) in [(513u128, "file"), (514, "repository")] {
        let wt = parent.attempt(attempt);
        let path = &wt.path;
        let placeholder = path.join("deps/shared");
        std::fs::remove_dir(&placeholder).unwrap();
        if replace == "file" {
            std::fs::write(&placeholder, CHILD_B_BYTES).unwrap();
        } else {
            std::fs::create_dir(&placeholder).unwrap();
            git(&placeholder, &["init", "--quiet"]);
            std::fs::write(placeholder.join("shared.txt"), CHILD_B_BYTES).unwrap();
            git(&placeholder, &["add", "shared.txt"]);
            git(&placeholder, &["commit", "--quiet", "-m", "B"]);
        }
        std::fs::write(path.join("a.txt"), "edited\n").unwrap();
        let Pushed::Pushed { commit, .. } =
            parent.node.finish(&parent.remote, &wt, "replaced").unwrap()
        else {
            panic!("not pushed")
        };
        parent.assert_parent_only(path, &commit);
        assert_eq!(parent.pin(path), parent.expected_pin(), "{replace}");
    }
}

/// Live checkpoint (try ref and recorded commit) and the stopped result
/// after a restart (cancellation and recovery publish it): each keeps the
/// exact index entry and declaration, and a retry reuses the frozen commit.
#[cfg(feature = "environment-try")]
#[test]
fn checkpoint_record_and_result_after_restart_keep_the_exact_index_and_metadata() {
    let parent = Parent::new();
    let attempt = 521u128;
    let wt = parent.attempt(attempt);
    let path = wt.path.clone();
    let index = index_bytes(&path);
    // The live tree as an archive that omitted the mount point would write
    // it, child bytes written where the placeholder was, and parent edits.
    let live = |text: &'static str| {
        move |tree: &Path| -> Result<()> {
            let placeholder = tree.join("deps/shared");
            if placeholder.is_dir() {
                std::fs::remove_dir(&placeholder)?;
            }
            std::fs::write(tree.join("a.txt"), text)?;
            std::fs::create_dir_all(tree.join("out"))?;
            std::fs::write(tree.join("out/build.txt"), CHILD_A_BYTES.len().to_string())?;
            Ok(())
        }
    };
    let tried = parent
        .node
        .checkpoint(&parent.remote, &wt, "AQ attempt", None, live("tried\n"))
        .unwrap();
    assert_eq!(
        parent.central.head(&crate::try_ref(wt.attempt)),
        Some(tried.clone())
    );
    parent.assert_parent_only(&path, &tried);
    assert_eq!(
        index_bytes(&path),
        index,
        "checkpoint never touches the index"
    );

    let recorded = parent
        .node
        .record(&parent.remote, &wt, "Record", None, live("recorded\n"))
        .unwrap();
    parent.assert_parent_only(&path, &recorded);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), recorded);
    assert_eq!(index_bytes(&path), index, "record never touches the index");

    // Restart: a new node over the same state publishes the stopped result.
    std::fs::write(path.join("a.txt"), "stopped\n").unwrap();
    std::fs::remove_dir(path.join("deps/shared")).unwrap();
    let restarted = config(parent.state.path()).node(remote(&parent.central));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut frozen = None;
    let pushed = runtime
        .block_on(
            restarted.finish_result(path.clone(), wt.attempt, None, None, async |head| {
                frozen = Some(head);
                Ok(())
            }),
        )
        .unwrap();
    let frozen = frozen.unwrap();
    let Pushed::Pushed { commit, .. } = &pushed else {
        panic!("not pushed")
    };
    assert_eq!(commit, &frozen.hex);
    parent.assert_parent_only(&path, commit);
    assert_eq!(
        git(&path, &["rev-parse", &format!("{commit}^")]),
        recorded,
        "the recorded checkpoint is an ancestor of the result"
    );
    assert_eq!(parent.pin(&path), parent.expected_pin());
    // A second restart reuses the frozen commit.
    let again = config(parent.state.path()).node(remote(&parent.central));
    let retried = runtime
        .block_on(again.finish_result(
            path.clone(),
            wt.attempt,
            None,
            Some(frozen.clone()),
            async |_| panic!("the frozen commit is reused"),
        ))
        .unwrap();
    assert_eq!(retried, pushed);
    assert_eq!(parent.pin(&path), parent.expected_pin());
    println!(
        "evidence: m5-lifecycle try={tried} recorded={recorded} result={} pin={}",
        frozen.hex, parent.fixture.child_a
    );
}

/// LFS clean and protected-child staging share the commit path. Removing the
/// child's placeholder must preserve its pin while the asset becomes a pointer.
#[test]
fn offline_lfs_edit_and_code_only_edit_preserve_child_pins() {
    use sha2::{Digest as _, Sha256};
    let Ok(runtime) = std::env::var("AQ_TEST_GIT_RUNTIME") else {
        eprintln!("real LFS staging fixture runs in CI with AQ_TEST_GIT_RUNTIME");
        return;
    };
    let mut parent = Parent::new();
    parent.node.git = Path::new(&runtime).join("bin/git");
    let wt = parent.attempt(551);
    parent.node.prepare_offline_lfs(&wt.repository).unwrap();
    let path = &wt.path;
    std::fs::create_dir(path.join("design")).unwrap();
    std::fs::write(
        path.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let payload: Vec<u8> = (0..=255).cycle().take(1 << 20).collect();
    std::fs::write(path.join("design/brand logo.bin"), &payload).unwrap();
    std::fs::remove_dir(path.join("deps/shared")).unwrap();
    let children = protected(path, wt.grant.repository_id).unwrap();
    let head = parent
        .node
        .commit(path, &children, "asset edit", None)
        .unwrap();
    let pointer = git(path, &["show", &format!("{head}:design/brand logo.bin")]);
    assert_eq!(
        pointer,
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{:x}\nsize {}",
            Sha256::digest(&payload),
            payload.len()
        )
    );
    parent.assert_parent_only(path, &head);
    assert_eq!(
        std::fs::read(path.join("design/brand logo.bin")).unwrap(),
        payload
    );
    std::fs::write(path.join("a.txt"), "code only\n").unwrap();
    let next = parent
        .node
        .commit(path, &children, "code edit", None)
        .unwrap();
    assert_ne!(next, head);
    assert_eq!(
        git(path, &["show", &format!("{next}:design/brand logo.bin")]),
        pointer
    );
    parent.assert_parent_only(path, &next);
}
