//! M4 deterministic mount plans: read-only submodule children joined below
//! their parent, validated before launch (no Docker daemon needed).
use super::*;
use crate::docker_engine::WorkspaceBindPaths;
use aq_node_git::{
    Grant,
    workspaces::{Project, SubmoduleSource, Workspaces, checkout_path, readonly_path},
};
use uuid::Uuid;

const PRIMARY_REPOSITORY: Uuid = Uuid::from_u128(7);

fn oid(c: char) -> String {
    c.to_string().repeat(40)
}

fn project(id: u128, access: Access, child: Option<(Uuid, &str)>) -> Project {
    let (project_id, repository_id) = (Uuid::from_u128(id), Uuid::from_u128(id + 1000));
    let head = oid('c');
    Project {
        project_id,
        project_revision: 1,
        binding_generation: 1,
        access,
        checkout_head: head.clone(),
        lfs_v1: None,
        submodule_v1: child.map(|(parent, path)| SubmoduleSource {
            parent_repository_id: parent,
            // The primary is at `a`; a writable sibling parent at `c`.
            parent_commit: oid(if parent == PRIMARY_REPOSITORY {
                'a'
            } else {
                'c'
            }),
            modules_blob_oid: oid('d'),
            path: path.into(),
            gitlink_oid: head.clone(),
        }),
        git: Grant {
            endpoint: format!("/v1/git/workspaces/{project_id}/{repository_id}"),
            repository_id,
            base: head,
            task_ref: format!("refs/heads/aq/p{id}"),
            lease: None,
            update_from_main: false,
            allow_merge: false,
            optional_history: false,
            branches: Default::default(),
        },
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    primary: PathBuf,
    plan: Workspaces,
}

impl Fixture {
    /// `children` direct children of the primary at `deps/c<i>`, an ordinary
    /// read-only sibling, and a writable sibling with one child of its own.
    fn new(children: u128) -> Self {
        let paths: Vec<_> = (0..children).map(|i| format!("deps/c{i}")).collect();
        Self::with_paths(&paths)
    }
    /// The same with the primary's children at `paths`.
    fn with_paths(paths: &[String]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("work");
        std::fs::create_dir_all(primary.join("src")).unwrap();
        std::fs::write(primary.join("src/parent.txt"), "parent").unwrap();
        let record = serde_json::json!({
            "attempt": Uuid::from_u128(1), "repository": dir.path().join("cache/7"),
            "path": primary, "grant": {
                "endpoint": format!("/v1/git/{PRIMARY_REPOSITORY}"),
                "repository_id": PRIMARY_REPOSITORY, "base": oid('a'),
                "task_ref": "refs/heads/aq/parent", "lease": null, "update_from_main": false
            }, "start": oid('a'), "synced": "Fetched"
        });
        std::fs::write(
            primary.with_extension("grant.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let mut workspaces = Vec::new();
        for (i, path) in (0u128..).zip(paths) {
            std::fs::create_dir_all(primary.join(path)).unwrap();
            workspaces.push(project(
                10 + i,
                Access::Read,
                Some((PRIMARY_REPOSITORY, path)),
            ));
        }
        workspaces.push(project(40, Access::Read, None));
        let parent = project(50, Access::Write, None);
        let parent_repository = parent.git.repository_id;
        workspaces.push(parent);
        workspaces.push(project(
            60,
            Access::Read,
            Some((parent_repository, "vendor/lib")),
        ));
        let plan = Workspaces {
            workspaces,
            ..Workspaces::default()
        };
        let fixture = Self { dir, primary, plan };
        let sibling = checkout_path(&fixture.primary, Uuid::from_u128(50));
        std::fs::create_dir_all(sibling.join("vendor/lib")).unwrap();
        std::fs::write(sibling.join("README"), "writable parent").unwrap();
        for entry in &fixture.plan.workspaces {
            if entry.access == Access::Read {
                let checkout = checkout_path(&fixture.primary, entry.project_id);
                std::fs::create_dir_all(&checkout).unwrap();
                let bytes = format!("child {} bytes", entry.project_id);
                std::fs::write(checkout.join("shared.txt"), bytes).unwrap();
                // A linked worktree's `.git` file never reaches the snapshot.
                std::fs::write(checkout.join(".git"), "gitdir: /node/cache/secret").unwrap();
            }
        }
        fixture.seal();
        fixture
    }
    fn seal(&self) {
        std::fs::write(
            self.primary.with_extension("workspaces.json"),
            serde_json::to_vec(&self.plan).unwrap(),
        )
        .unwrap();
    }
    fn mapping(&self) -> WorkspaceBindPaths {
        WorkspaceBindPaths {
            worker_root: self.dir.path().into(),
            daemon_root: "/daemon/state".into(),
        }
    }
    fn stage(&self, budget: u64) -> Result<(ReadOnlySources, u64)> {
        let mut sources = ReadOnlySources::default();
        let left = sources.stage(&self.primary, budget, Some(&self.mapping()), None)?;
        Ok((sources, left))
    }
}

fn expanded_bytes(fixture: &Fixture) -> u64 {
    (fixture.plan.workspaces.iter())
        .filter(|p| p.access == Access::Read)
        .map(|p| format!("child {} bytes", p.project_id).len() as u64)
        .sum()
}

#[test]
fn one_and_six_children_mount_read_only_below_their_parents_with_ordinary_siblings() {
    for count in [1, 6] {
        let fixture = Fixture::new(count);
        let (sources, left) = fixture.stage(1 << 20).unwrap();
        let expanded = expanded_bytes(&fixture);
        assert_eq!(
            left,
            u64::MAX - expanded,
            "snapshots are reserved before launch"
        );
        let mounts: Vec<_> = sources.mounts().collect();
        let mut expected = BTreeMap::new();
        for i in 0..count {
            expected.insert(format!("/aq/work/deps/c{i}"), Uuid::from_u128(10 + i));
        }
        let (ordinary, child) = (Uuid::from_u128(40), Uuid::from_u128(60));
        expected.insert(format!("/aq/projects/{ordinary}"), ordinary);
        expected.insert(
            format!("/aq/projects/{}/vendor/lib", Uuid::from_u128(50)),
            child,
        );
        assert_eq!(mounts.len(), expected.len());
        for mount in &mounts {
            let target = mount["Target"].as_str().unwrap();
            let project = expected[target];
            assert_eq!(mount["Type"], "bind");
            assert_eq!(mount["ReadOnly"], true, "{target}");
            let snapshot = readonly_path(&fixture.primary, project);
            let relative = snapshot.strip_prefix(fixture.dir.path()).unwrap();
            assert_eq!(
                mount["Source"],
                Path::new("/daemon/state").join(relative).to_str().unwrap()
            );
            // Exact child bytes, no Git administration, no repository cache.
            assert_eq!(
                std::fs::read_to_string(snapshot.join("shared.txt")).unwrap(),
                format!("child {project} bytes")
            );
            assert!(!snapshot.join(".git").exists());
            assert!(!mount["Source"].as_str().unwrap().contains("cache"));
        }
        println!(
            "evidence: m4-mount-plan children={count} mounts={} expanded_bytes={expanded}",
            mounts.len()
        );

        // Uploads leave each placeholder out (the daemon mounts over it).
        let launch = LaunchTrees::collect(&fixture.primary, 1 << 20).unwrap();
        assert_eq!(launch.children.len() as u128, count + 1);
        let home = launch.upload_home();
        assert!(home.iter().any(|e| e.path() == "deps"));
        assert!(home.iter().all(|e| !e.path().starts_with("deps/c")));
        assert!(launch.home.iter().any(|e| e.path() == "deps/c0"));
        let parent = (launch.siblings.iter())
            .find(|t| t.project == Uuid::from_u128(50))
            .unwrap();
        let uploaded = launch.upload_sibling(parent);
        assert!(uploaded.iter().any(|e| e.path() == "vendor"));
        assert!(uploaded.iter().all(|e| e.path() != "vendor/lib"));

        let note = note(&fixture.primary).unwrap();
        assert!(
            note.contains("/aq/work/deps/c0 (read-only submodule"),
            "{note}"
        );
    }
}

#[test]
fn copy_back_drops_mounted_child_files_and_restores_the_trusted_placeholder() {
    let fixture = Fixture::new(1);
    let launch = LaunchTrees::collect(&fixture.primary, 1 << 20).unwrap();
    let file = |path: &str, data: &[u8]| TreeEntry::File {
        path: path.into(),
        mode: 0o644,
        data: data.to_vec(),
    };
    // What the daemon returns for /aq/work: parent edits, output elsewhere,
    // and the child's files seen through the read-only mount (exactly its
    // staged snapshot; anything else is refused, see the M5 tests).
    fixture.stage(1 << 20).unwrap();
    let child_bytes = |id: u128| format!("child {} bytes", Uuid::from_u128(id)).into_bytes();
    let mut returned = launch.home.clone();
    returned.retain(|e| !matches!(e.path(), "deps/c0" | "src/parent.txt"));
    returned.push(TreeEntry::Dir {
        path: "deps/c0".into(),
        mode: 0o555,
    });
    returned.push(file("deps/c0/shared.txt", &child_bytes(10)));
    returned.push(file("src/parent.txt", b"edited parent"));
    returned.push(TreeEntry::Dir {
        path: "out".into(),
        mode: 0o755,
    });
    returned.push(file("out/result.txt", b"generated"));
    let kept = without_children(&fixture.primary, None, returned).unwrap();
    assert!(kept.iter().all(|e| !e.path().starts_with("deps/c0/")));
    let placeholder = launch.home.iter().find(|e| e.path() == "deps/c0").unwrap();
    assert!(kept.contains(placeholder));
    let changed = launch.copy_back(&fixture.primary, &kept, &[]).unwrap();
    assert_eq!(changed, ["out", "out/result.txt", "src/parent.txt"]);
    let placeholder = fixture.primary.join("deps/c0");
    assert!(placeholder.is_dir() && std::fs::read_dir(&placeholder).unwrap().next().is_none());
    // A writable parent sibling's copy-back is filtered the same way.
    let parent = Uuid::from_u128(50);
    let sibling_child = child_bytes(60);
    let trees = futures_block(returned_trees(&fixture.primary, 1 << 20, |_, _| async {
        Ok(vec![
            file("README", b"writable parent"),
            TreeEntry::Dir {
                path: "vendor".into(),
                mode: 0o755,
            },
            TreeEntry::Dir {
                path: "vendor/lib".into(),
                mode: 0o755,
            },
            file("vendor/lib/shared.txt", &sibling_child),
        ])
    }))
    .unwrap();
    assert_eq!(trees[0].project, parent);
    assert!(
        trees[0]
            .entries
            .iter()
            .all(|e| !e.path().starts_with("vendor/lib/"))
    );
}

fn futures_block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn unsafe_placeholders_missing_snapshots_space_and_backends_stop_preparation() {
    let refuse =
        |fixture: &Fixture, budget: u64| format!("{:#}", fixture.stage(budget).unwrap_err());
    // A symlinked ancestor or placeholder (a swap after checkout).
    let fixture = Fixture::new(1);
    let deps = fixture.primary.join("deps");
    std::fs::rename(&deps, fixture.dir.path().join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(fixture.dir.path().join("elsewhere"), &deps).unwrap();
    assert!(refuse(&fixture, 1 << 20).contains("not a real directory"));
    assert!(LaunchTrees::collect(&fixture.primary, 1 << 20).is_err());
    let fixture = Fixture::new(1);
    let placeholder = fixture.primary.join("deps/c0");
    std::fs::remove_dir(&placeholder).unwrap();
    std::os::unix::fs::symlink("/etc", &placeholder).unwrap();
    assert!(refuse(&fixture, 1 << 20).contains("not a real directory"));
    // Content at the placeholder would be hidden by (or mixed into) the mount.
    let fixture = Fixture::new(1);
    std::fs::write(fixture.primary.join("deps/c0/planted"), "x").unwrap();
    assert!(refuse(&fixture, 1 << 20).contains("not empty"));
    assert!(LaunchTrees::collect(&fixture.primary, 1 << 20).is_err());
    let fixture = Fixture::new(1);
    std::fs::remove_dir(fixture.primary.join("deps/c0")).unwrap();
    assert!(refuse(&fixture, 1 << 20).contains("absent"));
    // A missing child checkout (and so snapshot).
    let fixture = Fixture::new(1);
    std::fs::remove_dir_all(checkout_path(&fixture.primary, Uuid::from_u128(10))).unwrap();
    refuse(&fixture, 1 << 20);
    // The legacy byte ceiling no longer rejects expanded snapshots.
    let fixture = Fixture::new(6);
    let needed = expanded_bytes(&fixture);
    assert!(fixture.stage(needed - 1).is_ok());
    assert!(fixture.stage(needed).is_ok());
    // No worker-to-daemon mapping: no mount backend for read-only sources.
    let fixture = Fixture::new(1);
    let mut sources = ReadOnlySources::default();
    let error = sources
        .stage(&fixture.primary, 1 << 20, None, None)
        .unwrap_err();
    assert!(error.to_string().contains("path mapping"), "{error:#}");
    // A parent other than the primary's own repository or a writable sibling.
    let fixture = Fixture::new(1);
    std::fs::remove_file(fixture.primary.with_extension("grant.json")).unwrap();
    assert!(refuse(&fixture, 1 << 20).contains("parent not authorized"));
}

#[test]
fn malicious_or_overlapping_child_paths_never_reach_a_mount_plan() {
    for (first, second) in [
        ("../escape", None),
        ("/aq/home", None),
        ("deps/.git", None),
        ("deps/./x", None),
        ("deps//x", None),
        ("deps", Some("deps/x")),
        ("deps/x", Some("deps/x")),
    ] {
        let mut fixture = Fixture::new(1);
        fixture.plan.workspaces[0]
            .submodule_v1
            .as_mut()
            .unwrap()
            .path = first.into();
        if let Some(second) = second {
            let mut other = project(70, Access::Read, Some((PRIMARY_REPOSITORY, second)));
            other.project_id = Uuid::from_u128(71);
            fixture.plan.workspaces.push(other);
        }
        fixture.seal();
        assert!(fixture.stage(1 << 20).is_err(), "{first} {second:?}");
        assert!(
            child_mounts(&fixture.primary).is_err(),
            "{first} {second:?}"
        );
    }
    // Two parents may use the same literal path: distinct targets.
    let fixture = Fixture::new(1);
    let mut plan = fixture.plan.clone();
    plan.workspaces[0].submodule_v1.as_mut().unwrap().path = "vendor/lib".into();
    let mounts = children_of_plan(&plan, Some(PRIMARY_REPOSITORY)).unwrap();
    assert_eq!(mounts[0].target(), "/aq/work/vendor/lib");
    assert_eq!(
        mounts[1].target(),
        format!("/aq/projects/{}/vendor/lib", Uuid::from_u128(50))
    );
}

#[test]
fn only_the_docker_local_mount_backend_accepts_children() {
    use crate::services::{Backend, Provisioning};
    let fixture = Fixture::new(1);
    for backend in [Backend::NativeHost, Backend::Synthetic] {
        let error = Provisioning::from_plan(true, &fixture.primary, backend).unwrap_err();
        assert!(
            error.to_string().contains("unsupported mount backend"),
            "{error:#}"
        );
    }
    assert!(Provisioning::from_plan(true, &fixture.primary, Backend::DockerLocal).is_ok());
}

// ---- M5: every copy-back keeps child paths out of the parent ----

use crate::workspace::{CopyBackRefused, refusal_code, refused_path};

/// Six direct children: glob characters, a space, and two parent directories.
fn m5_paths() -> Vec<String> {
    [
        "deps/c0",
        "deps/c*1",
        "deps/c?2",
        "deps/[c]3",
        "deps/c 4",
        "vendor/c5",
    ]
    .map(String::from)
    .to_vec()
}

fn m5_file(path: &str, data: &[u8]) -> TreeEntry {
    TreeEntry::File {
        path: path.into(),
        mode: 0o644,
        data: data.to_vec(),
    }
}

fn m5_dir(path: &str) -> TreeEntry {
    TreeEntry::Dir {
        path: path.into(),
        mode: 0o755,
    }
}

/// A primary with six children, adjacent ordinary names and an empty
/// directory; snapshots staged, launch trees collected.
fn m5_fixture() -> (Fixture, LaunchTrees) {
    let fixture = Fixture::with_paths(&m5_paths());
    let first = checkout_path(&fixture.primary, Uuid::from_u128(10));
    std::fs::create_dir_all(first.join("sub")).unwrap();
    std::fs::write(first.join("sub/inner.txt"), "nested child file").unwrap();
    std::os::unix::fs::symlink("shared.txt", first.join("link")).unwrap();
    let primary = &fixture.primary;
    std::fs::create_dir_all(primary.join("empty")).unwrap();
    std::fs::create_dir_all(primary.join("deps/c0x")).unwrap();
    std::fs::write(primary.join("deps/c0x/file"), "adjacent dir").unwrap();
    std::fs::write(primary.join("deps/c0.txt"), "adjacent file").unwrap();
    std::fs::write(primary.join("deps/c*1-old"), "to delete").unwrap();
    std::fs::write(primary.join("vendor/c5.rs"), "adjacent in vendor").unwrap();
    fixture.stage(1 << 20).unwrap();
    let launch = LaunchTrees::collect(primary, 1 << 20).unwrap();
    (fixture, launch)
}

/// The parent's own edits in a returned tree.
fn m5_edits(home: &[TreeEntry]) -> Vec<TreeEntry> {
    let mut returned: Vec<_> = (home.iter())
        .filter(|e| !matches!(e.path(), "deps/c*1-old" | "src/parent.txt" | "deps/c0.txt"))
        .cloned()
        .collect();
    returned.extend([
        m5_file("src/parent.txt", b"edited parent"),
        m5_file("deps/c0.txt", b"edited adjacent"),
        m5_file("deps/c0x/new", b"new beside a child"),
        m5_dir("out"),
        m5_dir("out/empty"),
        m5_file("out/build.txt", b"generated"),
    ]);
    returned
}

/// What a runtime that returns mounted content gives back: each child's
/// exact snapshot below its destination (mount roots read-only).
fn m5_included(fixture: &Fixture, home: &[TreeEntry]) -> Vec<TreeEntry> {
    let mut returned: Vec<_> = m5_edits(home)
        .into_iter()
        .filter(|e| !m5_paths().iter().any(|p| p == e.path()))
        .collect();
    for (i, path) in (10u128..).zip(m5_paths()) {
        returned.push(TreeEntry::Dir {
            path: path.clone(),
            mode: 0o555,
        });
        let snapshot = readonly_path(&fixture.primary, Uuid::from_u128(i));
        for entry in collect_tree(&snapshot, 1 << 20).unwrap() {
            returned.push(match entry {
                TreeEntry::SpoolFile {
                    path: p,
                    mode,
                    data,
                } => TreeEntry::SpoolFile {
                    path: format!("{path}/{p}"),
                    mode,
                    data,
                },
                TreeEntry::Dir { path: p, mode } => TreeEntry::Dir {
                    path: format!("{path}/{p}"),
                    mode,
                },
                TreeEntry::File {
                    path: p,
                    mode,
                    data,
                } => TreeEntry::File {
                    path: format!("{path}/{p}"),
                    mode,
                    data,
                },
                TreeEntry::Symlink { path: p, target } => TreeEntry::Symlink {
                    path: format!("{path}/{p}"),
                    target,
                },
            });
        }
    }
    returned
}

fn m5_parent_view(primary: &Path) -> Vec<TreeEntry> {
    collect_tree(primary, 1 << 20).unwrap()
}

#[test]
fn included_and_omitted_mount_contents_yield_the_same_parent_only_diff() {
    type Returned = fn(&Fixture, &[TreeEntry]) -> Vec<TreeEntry>;
    let variants: [(&str, Returned); 3] = [
        ("included", m5_included),
        ("omitted contents", |_, home| m5_edits(home)),
        ("omitted mount points", |_, home| {
            let paths = m5_paths();
            (m5_edits(home).into_iter())
                .filter(|e| !paths.iter().any(|p| p == e.path()))
                .collect()
        }),
    ];
    let mut results = Vec::new();
    for (name, returned) in variants {
        let (fixture, launch) = m5_fixture();
        let returned = returned(&fixture, &launch.home);
        let mounted = (returned.iter())
            .filter(|e| {
                m5_paths()
                    .iter()
                    .any(|p| e.path().starts_with(&format!("{p}/")))
            })
            .count();
        let kept = without_children(&fixture.primary, None, returned).unwrap();
        let changed = launch.copy_back(&fixture.primary, &kept, &[]).unwrap();
        assert_eq!(
            changed,
            [
                "deps/c*1-old",
                "deps/c0.txt",
                "deps/c0x/new",
                "out",
                "out/build.txt",
                "out/empty",
                "src/parent.txt",
            ],
            "{name}"
        );
        for path in m5_paths() {
            let placeholder = fixture.primary.join(&path);
            assert!(
                placeholder.is_dir() && std::fs::read_dir(&placeholder).unwrap().next().is_none(),
                "{name}: {path} is the trusted empty placeholder"
            );
        }
        assert!(fixture.primary.join("empty").is_dir(), "{name}");
        assert!(fixture.primary.join("vendor/c5.rs").is_file(), "{name}");
        println!(
            "evidence: m5-archive variant={name:?} children=6 mounted_entries={mounted} parent_changes={}",
            changed.len()
        );
        results.push(m5_parent_view(&fixture.primary));
    }
    assert_eq!(results[0], results[1]);
    assert_eq!(results[1], results[2]);
}

/// A tar member: name, type flag, data and link target.
fn m5_tar(members: &[(&str, u8, &[u8], &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, kind, data, link) in members {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        let mode: u64 = if *kind == b'5' { 0o755 } else { 0o644 };
        for (start, len, value) in [
            (100, 8, mode),
            (108, 8, 0),
            (116, 8, 0),
            (124, 12, data.len() as u64),
            (136, 12, 0),
        ] {
            let text = format!("{value:0width$o}\0", width = len - 1);
            header[start..start + len].copy_from_slice(text.as_bytes());
        }
        header[156] = *kind;
        header[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].copy_from_slice(b"        ");
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

fn m5_refused(fixture: &Fixture, parent: Option<Uuid>, returned: Vec<TreeEntry>, case: &str) {
    let before = m5_parent_view(&fixture.primary);
    let error = without_children(&fixture.primary, parent, returned).unwrap_err();
    assert!(
        error.downcast_ref::<CopyBackRefused>().is_some(),
        "{case}: {error:#}"
    );
    // Recovery holds the stopped sandbox (evidence and parent edits) for
    // the owner instead of retrying or discarding it.
    assert_eq!(refusal_code(&error), Some("copy_back_refused"), "{case}");
    assert!(refused_path(&error).is_some(), "{case}: {error:#}");
    println!("evidence: m5-refused case={case:?} reason={error:#}");
    assert_eq!(
        m5_parent_view(&fixture.primary),
        before,
        "{case}: the trusted parent is unchanged"
    );
}

#[test]
fn malicious_entries_below_or_around_a_child_are_refused_before_any_write() {
    let (fixture, launch) = m5_fixture();
    let included = || m5_included(&fixture, &launch.home);
    let replace = |path: &str, with: Option<TreeEntry>| {
        let mut returned: Vec<_> = (included().into_iter())
            .filter(|e| e.path() != path)
            .collect();
        returned.extend(with);
        returned
    };
    let push = |extra: TreeEntry| {
        let mut returned = included();
        returned.push(extra);
        returned
    };
    let cases: Vec<(&str, Vec<TreeEntry>)> = vec![
        (
            "file at the destination",
            replace("deps/c0", Some(m5_file("deps/c0", b"x"))),
        ),
        (
            "symlink at the destination",
            replace(
                "deps/c0",
                Some(TreeEntry::Symlink {
                    path: "deps/c0".into(),
                    target: "../src".into(),
                }),
            ),
        ),
        (
            "symlink shadowing an ancestor",
            replace(
                "deps",
                Some(TreeEntry::Symlink {
                    path: "deps".into(),
                    target: "src".into(),
                }),
            ),
        ),
        (
            "changed child file",
            replace(
                "deps/c0/shared.txt",
                Some(m5_file("deps/c0/shared.txt", b"tampered")),
            ),
        ),
        (
            "metacharacter child changed",
            replace(
                "deps/c*1/shared.txt",
                Some(m5_file("deps/c*1/shared.txt", b"tampered")),
            ),
        ),
        ("planted child file", push(m5_file("deps/c0/planted", b"x"))),
        (
            "changed child symlink",
            replace(
                "deps/c0/link",
                Some(TreeEntry::Symlink {
                    path: "deps/c0/link".into(),
                    target: "sub/inner.txt".into(),
                }),
            ),
        ),
        (
            "child directory replaced by a file",
            replace("deps/c0/sub", Some(m5_file("deps/c0/sub", b"x"))),
        ),
        ("double-slash alias", push(m5_file("deps//c0/x", b"x"))),
        ("dot alias", push(m5_file("deps/./c0/x", b"x"))),
        ("traversal", push(m5_file("deps/c0/../../escape", b"x"))),
        ("trailing-slash alias", push(m5_dir("deps/c0/"))),
        ("duplicate path", push(m5_file("src/parent.txt", b"other"))),
        ("directory and file conflict", push(m5_file("out", b"x"))),
    ];
    for (case, returned) in cases {
        m5_refused(&fixture, None, returned, case);
    }

    // A hard link in the archive below a child aliases a parent file: read
    // by the real tar reader, it differs from the snapshot and is refused.
    let archive = m5_tar(&[
        ("work/", b'5', b"", ""),
        ("work/src/", b'5', b"", ""),
        ("work/src/parent.txt", b'0', b"parent", ""),
        ("work/deps/", b'5', b"", ""),
        ("work/deps/c0/", b'5', b"", ""),
        ("work/deps/c0/shared.txt", b'1', b"", "work/src/parent.txt"),
    ]);
    let read = crate::tar::read_tree(&archive, 1 << 20).unwrap();
    assert!(read.contains(&m5_file("deps/c0/shared.txt", b"parent")));
    m5_refused(&fixture, None, read, "hard link below a child");

    // Without its snapshot a returned descendant cannot be verified; an
    // archive with no descendants still copies back.
    let returned = included();
    std::fs::remove_dir_all(readonly_path(&fixture.primary, Uuid::from_u128(10))).unwrap();
    m5_refused(&fixture, None, returned, "missing snapshot");
    assert!(without_children(&fixture.primary, None, m5_edits(&launch.home)).is_ok());
}

#[test]
fn a_writable_sibling_parent_refuses_a_changed_child_and_keeps_its_tree() {
    let fixture = Fixture::new(1);
    fixture.stage(1 << 20).unwrap();
    let parent = Uuid::from_u128(50);
    let sibling = checkout_path(&fixture.primary, parent);
    let before = collect_tree(&sibling, 1 << 20).unwrap();
    let returned = vec![
        m5_file("README", b"edited writable parent"),
        m5_dir("vendor"),
        m5_dir("vendor/lib"),
        m5_file("vendor/lib/shared.txt", b"tampered"),
    ];
    m5_refused(&fixture, Some(parent), returned.clone(), "sibling child");
    let Err(error) = futures_block(returned_trees(&fixture.primary, 1 << 20, |_, _| {
        let returned = returned.clone();
        async move { Ok(returned) }
    })) else {
        panic!("a changed sibling child was copied back")
    };
    assert!(
        error.downcast_ref::<CopyBackRefused>().is_some(),
        "{error:#}"
    );
    assert_eq!(collect_tree(&sibling, 1 << 20).unwrap(), before);
}

#[test]
fn m6_pin_update_requires_index_updated_journal_before_mounting_c_and_verifies_copy_back() {
    use aq_node_git::workspaces::{
        PinSourceReceipt, PinUpdateEnvelope, PinUpdateJournal, PinUpdatePhase,
        SUBMODULE_PIN_UPDATE_OPERATION, SubmodulePinUpdatePayload,
    };

    let mut fixture = Fixture::with_paths(&["deps/shared".into(), "deps/other".into()]);
    let old_a = oid('1');
    let delivered_c = oid('2');
    let second = oid('3');
    let child_repo = fixture.plan.workspaces[0].git.repository_id;
    let child_project = fixture.plan.workspaces[0].project_id;
    // Update first child to transition A -> C; keep second child at its original pin.
    fixture.plan.workspaces[0].checkout_head = delivered_c.clone();
    fixture.plan.workspaces[0].git.base = delivered_c.clone();
    fixture.plan.workspaces[0]
        .submodule_v1
        .as_mut()
        .unwrap()
        .gitlink_oid = old_a.clone();
    fixture.plan.workspaces[1].checkout_head = second.clone();
    fixture.plan.workspaces[1].git.base = second.clone();
    fixture.plan.workspaces[1]
        .submodule_v1
        .as_mut()
        .unwrap()
        .gitlink_oid = second.clone();
    let envelope = PinUpdateEnvelope {
        schema_version: 1,
        operation: SUBMODULE_PIN_UPDATE_OPERATION.into(),
        operation_id: Uuid::from_u128(8001),
        attempt_id: Uuid::from_u128(1),
        parent_binding_generation: 1,
        payload: SubmodulePinUpdatePayload {
            parent_repository_id: PRIMARY_REPOSITORY,
            parent_commit: oid('a'),
            modules_blob_oid: oid('d'),
            path: "deps/shared".into(),
            old_oid: old_a.clone(),
            child_repository_id: child_repo,
            child_binding_generation: 1,
            delivered_oid: delivered_c.clone(),
            delivery_receipt_id: Uuid::from_u128(9001),
        },
    };
    fixture.plan.submodule_pin_update_v1 = Some(envelope.clone());
    fixture.seal();
    let child_checkout = checkout_path(&fixture.primary, child_project);
    std::fs::write(child_checkout.join("shared.txt"), b"delivered C bytes\n").unwrap();

    // Missing journal: mounting C must be refused.
    let err = fixture.stage(1 << 20).unwrap_err();
    assert!(
        err.to_string().contains("not been applied"),
        "expected refusal without journal: {err:#}"
    );

    // Interrupted journal (ChildFetched only): mounting C must still be refused.
    let mut journal = PinUpdateJournal {
        envelope,
        child_project_id: child_project,
        phase: PinUpdatePhase::ChildFetched,
        original_pin_receipt: PinSourceReceipt {
            repository_id: child_repo,
            binding_generation: 1,
            commit_oid: old_a,
            delivery_receipt_id: None,
        },
        delivered_pin_receipt: PinSourceReceipt {
            repository_id: child_repo,
            binding_generation: 1,
            commit_oid: delivered_c.clone(),
            delivery_receipt_id: Some(Uuid::from_u128(9001)),
        },
    };
    std::fs::write(
        aq_node_git::pin_update::journal_path(&fixture.primary),
        serde_json::to_vec(&journal).unwrap(),
    )
    .unwrap();
    let err = fixture.stage(1 << 20).unwrap_err();
    assert!(
        err.to_string().contains("incomplete"),
        "expected refusal when interrupted before index update: {err:#}"
    );

    // Completed journal (IndexUpdated): mounting C succeeds read-only.
    journal.phase = PinUpdatePhase::IndexUpdated;
    std::fs::write(
        aq_node_git::pin_update::journal_path(&fixture.primary),
        serde_json::to_vec(&journal).unwrap(),
    )
    .unwrap();
    let (sources, _) = fixture.stage(1 << 20).unwrap();
    let mounts: Vec<_> = sources.mounts().collect();
    let shared_mount = mounts
        .iter()
        .find(|m| m["Target"] == "/aq/work/deps/shared")
        .unwrap();
    assert_eq!(shared_mount["ReadOnly"], true);
    assert_eq!(
        std::fs::read(readonly_path(&fixture.primary, child_project).join("shared.txt")).unwrap(),
        b"delivered C bytes\n"
    );
    // Copy-back accepts exact C snapshot and refuses B bytes under deps/shared.
    let returned_c = vec![
        m5_dir("src"),
        m5_file("src/parent.txt", b"parent rebuilt against C"),
        m5_dir("deps"),
        m5_dir("deps/shared"),
        m5_file("deps/shared/shared.txt", b"delivered C bytes\n"),
    ];
    let kept = without_children(&fixture.primary, None, returned_c).unwrap();
    assert!(kept.iter().all(|e| !e.path().starts_with("deps/shared/")));
    let returned_b = vec![
        m5_dir("src"),
        m5_file("src/parent.txt", b"parent"),
        m5_dir("deps"),
        m5_dir("deps/shared"),
        m5_file("deps/shared/shared.txt", b"child B bytes\n"),
    ];
    m5_refused(&fixture, None, returned_b, "child B bytes instead of C");
    let note_text = note(&fixture.primary).unwrap();
    assert!(
        note_text.contains(&format!(
            "/aq/work/deps/shared (read-only submodule, revision {delivered_c})"
        )),
        "{note_text}"
    );
}

/// A primary restored from an authenticated bundle has no node worktree
/// record: its verified bundle source record names the parent repository.
/// Mount plan and copy-back then behave exactly as for a node worktree.
#[test]
fn bundle_primary_record_authorizes_its_children_mounts_and_copy_back() {
    use aq_node_git::workspaces::{BundlePrimary, SourceIdentity};
    let bundle = |fixture: &Fixture, repository: Uuid| {
        std::fs::remove_file(fixture.primary.with_extension("grant.json")).ok();
        let record = BundlePrimary {
            attempt: Uuid::from_u128(1),
            source: SourceIdentity {
                repository_id: repository,
                binding_generation: 1,
                checkout_head: oid('a'),
            },
        };
        std::fs::write(
            fixture.primary.with_extension("bundle-source.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    };
    let fixture = Fixture::new(1);
    bundle(&fixture, PRIMARY_REPOSITORY);
    let mounts = child_mounts(&fixture.primary).unwrap();
    let primary_child = mounts.iter().find(|m| m.parent.is_none()).unwrap();
    assert_eq!(primary_child.project, Uuid::from_u128(10));
    assert_eq!(primary_child.target(), "/aq/work/deps/c0");
    fixture.stage(1 << 20).unwrap();
    let launch = LaunchTrees::collect(&fixture.primary, 1 << 20).unwrap();
    let mut returned = launch.home.clone();
    returned.retain(|e| e.path() != "src/parent.txt");
    returned.push(TreeEntry::File {
        path: "deps/c0/shared.txt".into(),
        mode: 0o644,
        data: format!("child {} bytes", Uuid::from_u128(10)).into_bytes(),
    });
    returned.push(TreeEntry::File {
        path: "src/parent.txt".into(),
        mode: 0o644,
        data: b"edited parent".to_vec(),
    });
    let kept = without_children(&fixture.primary, None, returned).unwrap();
    assert!(kept.iter().all(|e| !e.path().starts_with("deps/c0/")));
    let changed = launch.copy_back(&fixture.primary, &kept, &[]).unwrap();
    assert_eq!(changed, ["src/parent.txt"]);
    let placeholder = fixture.primary.join("deps/c0");
    assert!(placeholder.is_dir() && std::fs::read_dir(&placeholder).unwrap().next().is_none());
    // Another repository's bundle never stands in for the declared parent.
    let fixture = Fixture::new(1);
    bundle(&fixture, Uuid::from_u128(99));
    assert!(format!("{:#}", fixture.stage(1 << 20).unwrap_err()).contains("parent not authorized"));
}
