//! Sandbox source trees and optional offline Git history. Git authority stays on the node.
#[cfg(test)]
use crate::workspace::collect_tree;
use crate::{
    docker_engine::WorkspaceBindPaths,
    tar::TreeEntry,
    workspace::{CopyBackRefused, changes_since, check_tree_in, collect_streamed, sync_tree},
};
use anyhow::{Context, Result, ensure};
use aq_node_git::workspaces::{self, Access, Workspaces};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// The primary's sandbox path (`/aq/work`).
pub const WORK_TARGET: &str = "/aq/work";

/// A read-only submodule child joined, in Docker only, at its committed
/// gitlink path below a parent: the primary or a writable sibling. The trusted
/// parent keeps an empty placeholder directory there; the child's exact
/// snapshot is bind-mounted over it read-only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildMount {
    pub project: uuid::Uuid,
    /// `None` for the primary, else the writable sibling project.
    pub parent: Option<uuid::Uuid>,
    /// The literal gitlink path, relative to the parent's root.
    pub path: String,
}

impl ChildMount {
    pub fn parent_target(&self) -> String {
        self.parent
            .map_or_else(|| WORK_TARGET.into(), workspaces::sandbox_path)
    }
    pub fn target(&self) -> String {
        format!("{}/{}", self.parent_target(), self.path)
    }
    pub fn parent_root(&self, primary: &Path) -> PathBuf {
        self.parent.map_or_else(
            || primary.to_owned(),
            |parent| workspaces::checkout_path(primary, parent),
        )
    }
}

/// Every authorized child of the frozen plan with its verified parent. The
/// declaration supplies no authority: the parent must be the primary's own
/// repository (from its trusted worktree or bundle source record) or a
/// writable sibling of the plan.
pub fn child_mounts(primary: &Path) -> Result<Vec<ChildMount>> {
    let plan = workspaces::load(primary)?;
    if !plan.has_children() {
        return Ok(Vec::new());
    }
    // A bundle-restored primary has no node worktree: its verified bundle
    // source record names the repository instead.
    children_of_plan(&plan, workspaces::primary_repository(primary))
}

pub fn children_of_plan(
    plan: &Workspaces,
    primary_repository: Option<uuid::Uuid>,
) -> Result<Vec<ChildMount>> {
    let mut mounts = Vec::new();
    for entry in &plan.workspaces {
        let Some(child) = &entry.submodule_v1 else {
            continue;
        };
        ensure!(
            entry.access == Access::Read
                && crate::workspace::plain_path(&child.path)
                && !child.path.is_empty(),
            "submodule child mount is not a read-only plain path"
        );
        let parent = match plan
            .workspaces
            .iter()
            .find(|p| p.git.repository_id == child.parent_repository_id)
        {
            Some(parent) => {
                ensure!(
                    parent.access == Access::Write && parent.submodule_v1.is_none(),
                    "unsupported submodule parent (nested or read-only)"
                );
                Some(parent.project_id)
            }
            None => {
                ensure!(
                    primary_repository == Some(child.parent_repository_id),
                    "submodule parent not authorized"
                );
                None
            }
        };
        mounts.push(ChildMount {
            project: entry.project_id,
            parent,
            path: child.path.clone(),
        });
    }
    // Targets of distinct children never collide or overlap (one mount
    // inside another), whatever the parents.
    let targets: Vec<_> = mounts.iter().map(ChildMount::target).collect();
    for (i, a) in targets.iter().enumerate() {
        for b in &targets[i + 1..] {
            ensure!(
                !inside(a, b) && !inside(b, a),
                "overlapping submodule mount destinations"
            );
        }
    }
    Ok(mounts)
}

fn inside(path: &str, parent: &str) -> bool {
    path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// In the trusted parent, the gitlink placeholder and each ancestor below the
/// root are real directories (never symlinks), and the placeholder is empty.
fn check_placeholder(root: &Path, path: &str) -> Result<std::fs::Metadata> {
    let mut at = root.to_owned();
    let mut meta = None;
    for part in path.split('/') {
        at.push(part);
        let m = std::fs::symlink_metadata(&at)
            .with_context(|| format!("submodule placeholder {path} absent from its parent"))?;
        ensure!(
            m.file_type().is_dir(),
            "submodule placeholder {path} or an ancestor is not a real directory"
        );
        meta = Some(m);
    }
    ensure!(
        std::fs::read_dir(&at)?.next().is_none(),
        "submodule placeholder {path} is not empty in its trusted parent"
    );
    meta.context("empty submodule path")
}

/// The same check on the entries uploaded from the parent, so the tree the
/// sandbox receives is the tree that was checked (no rename race).
fn check_uploaded_placeholder(entries: &[TreeEntry], path: &str) -> Result<()> {
    let below = format!("{path}/");
    for ancestor in Path::new(path).ancestors() {
        let Some(ancestor) = ancestor.to_str().filter(|a| !a.is_empty()) else {
            continue;
        };
        ensure!(
            entries
                .iter()
                .any(|e| e.path() == ancestor && matches!(e, TreeEntry::Dir { .. })),
            "submodule placeholder {path} or an ancestor is not a real directory"
        );
    }
    ensure!(
        entries.iter().all(|e| !e.path().starts_with(&below)),
        "submodule placeholder {path} is not empty in its trusted parent"
    );
    Ok(())
}

/// A parent's entries for upload: the placeholders are left out, so the
/// daemon creates them as mount points and never writes over a read-only bind.
fn upload_view<'a>(entries: &'a [TreeEntry], placeholders: &[&str]) -> Cow<'a, [TreeEntry]> {
    if placeholders.is_empty() {
        return Cow::Borrowed(entries);
    }
    Cow::Owned(
        entries
            .iter()
            .filter(|e| !placeholders.contains(&e.path()))
            .cloned()
            .collect(),
    )
}

/// Copy-back never takes a mounted child's files into its parent: anything
/// returned at or below a placeholder is dropped and the placeholder comes
/// back as the trusted, empty directory (so the gitlink stays unchanged).
///
/// The whole returned tree is checked first ([`check_returned`]), so an
/// archive that includes the mounted content and one that omits it yield the
/// same parent tree, and a suspicious archive is refused ([`CopyBackRefused`])
/// before anything is written: the stopped sandbox keeps the evidence and the
/// parent's edits for the owner.
pub fn without_children(
    primary: &Path,
    parent: Option<uuid::Uuid>,
    entries: Vec<TreeEntry>,
) -> Result<Vec<TreeEntry>> {
    let mounts: Vec<_> = child_mounts(primary)?
        .into_iter()
        .filter(|m| m.parent == parent)
        .collect();
    if mounts.is_empty() {
        return Ok(entries);
    }
    if let Err(error) = check_returned(primary, &mounts, &entries) {
        tracing::warn!(error = %format!("{error:#}"), "copy-back of a submodule parent refused");
        return Err(error.context(CopyBackRefused));
    }
    let mut kept: Vec<_> = entries
        .into_iter()
        .filter(|e| mounts.iter().all(|m| !inside(e.path(), &m.path)))
        .collect();
    for mount in &mounts {
        use std::os::unix::fs::MetadataExt as _;
        let root = mount.parent_root(primary);
        check_placeholder(&root, &mount.path)?;
        // The placeholder and any ancestor the archive left out come back as
        // the trusted parent has them (checked above to be real directories).
        let mut ancestors: Vec<_> = Path::new(&mount.path)
            .ancestors()
            .filter_map(|a| a.to_str().filter(|a| !a.is_empty()))
            .collect();
        ancestors.reverse();
        for path in ancestors {
            if path != mount.path && kept.iter().any(|e| e.path() == path) {
                continue;
            }
            let meta = std::fs::symlink_metadata(root.join(path))?;
            kept.push(TreeEntry::Dir {
                path: path.into(),
                mode: meta.mode() & 0o777,
            });
        }
    }
    Ok(kept)
}

/// The returned tree of one parent, checked as a whole against its children:
/// every path is plain and unique (no traversal, alias or conflicting entry);
/// each ancestor of a destination and the destination itself (the exact
/// protected path) is a directory, never a file or symlink shadowing it; and
/// each descendant (the mounted content, if the runtime returned it) is
/// exactly the child's read-only snapshot. A link, hard-linked alias or any
/// other change below a destination differs from the snapshot and is refused.
fn check_returned(primary: &Path, mounts: &[ChildMount], entries: &[TreeEntry]) -> Result<()> {
    let refuse = |path: &str, why: String| {
        Err(anyhow::anyhow!(why).context(crate::workspace::RefusedPath::new(path)))
    };
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries {
        let path = entry.path();
        if !strictly_plain(path) {
            return refuse(path, "copy-back path is not plain".into());
        }
        if !seen.insert(path) {
            return refuse(path, "copy-back path appears twice".into());
        }
    }
    for mount in mounts {
        let below = format!("{}/", mount.path);
        let mut snapshot: Option<BTreeMap<String, TreeEntry>> = None;
        for entry in entries {
            let path = entry.path();
            if inside(&mount.path, path) {
                // The exact destination or one of its ancestors.
                if !matches!(entry, TreeEntry::Dir { .. }) {
                    let why = format!("shadows the read-only submodule at {}", mount.path);
                    return refuse(path, why);
                }
                continue;
            }
            let Some(rel) = path.strip_prefix(&below) else {
                continue;
            };
            if snapshot.is_none() {
                let root = workspaces::readonly_path(primary, mount.project);
                let Ok(tree) = collect_streamed(&root) else {
                    let why = format!("read-only snapshot of {} unavailable", mount.path);
                    return refuse(path, why);
                };
                let tree = tree.into_iter().map(|e| (e.path().to_owned(), e));
                snapshot = Some(tree.collect());
            }
            let same = match (entry, snapshot.as_ref().and_then(|s| s.get(rel))) {
                (TreeEntry::Dir { .. }, Some(TreeEntry::Dir { .. })) => true,
                (TreeEntry::File { .. } | TreeEntry::SpoolFile { .. }, Some(kept)) => {
                    crate::tar::spool::file_digest(entry) == crate::tar::spool::file_digest(kept)
                }
                (
                    TreeEntry::Symlink { target, .. },
                    Some(TreeEntry::Symlink { target: kept, .. }),
                ) => target == kept,
                _ => false,
            };
            if !same {
                let why = format!("differs from the read-only snapshot of {}", mount.path);
                return refuse(path, why);
            }
        }
    }
    Ok(())
}

/// Plain components only, with no empty or `.` component that `Path`
/// would silently normalize away (`a//b`, `a/./b`, a trailing `/`).
fn strictly_plain(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Only the staging code can choose bind targets and daemon paths.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadOnlySources(BTreeMap<String, PathBuf>);

impl ReadOnlySources {
    pub fn has_history(&self) -> bool {
        self.0.contains_key(crate::git_source::TARGET)
    }
    pub fn mounts(&self) -> impl Iterator<Item = serde_json::Value> + '_ {
        self.0
            .iter()
            .map(|(target, path)| crate::docker_engine::bind(path, target, true))
    }

    /// Charge all read-only sources before uploading Home and the optional main view.
    pub fn stage(
        &mut self,
        primary: &Path,
        _legacy_limit: u64,
        mapping: Option<&WorkspaceBindPaths>,
        git: Option<uuid::Uuid>,
    ) -> Result<u64> {
        let mut remaining = u64::MAX;
        let plan = workspaces::load(primary)?;
        plan.require_hydration_supported()?;
        aq_node_git::pin_update::require_applied(primary, &plan)?;
        let children = child_mounts(primary)?;
        let mut mounts = BTreeMap::new();
        let daemon =
            || mapping.context("read-only sources require a worker-to-daemon path mapping");
        for entry in plan
            .workspaces
            .into_iter()
            .filter(|entry| entry.access == Access::Read)
        {
            let child = children.iter().find(|c| c.project == entry.project_id);
            if let Some(child) = child {
                check_placeholder(&child.parent_root(primary), &child.path)?;
            }
            // Per-attempt checkout and snapshot: never the shared repository
            // cache, and never its Git administration (no `.git`).
            let checkout = workspaces::checkout_path(primary, entry.project_id);
            let snapshot = workspaces::readonly_path(primary, entry.project_id);
            let entries = collect_streamed(&checkout)?;
            remaining = after_tree(remaining, &entries)?;
            std::fs::create_dir_all(&snapshot)?;
            sync_tree(&snapshot, &entries)?;
            let target = child.map_or_else(
                || workspaces::sandbox_path(entry.project_id),
                ChildMount::target,
            );
            ensure!(
                mounts
                    .insert(target, daemon()?.on_daemon(&snapshot)?)
                    .is_none(),
                "read-only source mount collision"
            );
        }
        if let Some(attempt) = git {
            let mapping = daemon()?;
            // The driver can live under a separate short runtime path. Use
            // the same mapped, attempt-owned directory as sibling snapshots.
            let private = primary.with_extension("snapshots");
            let tree = aq_node_git::NodeGit::open(primary)?;
            ensure!(tree.attempt == attempt, "Git source attempt differs");
            let optional = tree.grant.optional_history;
            let staged = crate::git_source::stage(primary, attempt, &private, remaining).and_then(
                |(snapshot, left)| {
                    // A convenience mount must never displace the actual job.
                    if optional {
                        LaunchTrees::collect(primary, left).context("keep space for task files")?;
                    }
                    Ok((mapping.on_daemon(&snapshot)?, left))
                },
            );
            match staged {
                Ok((snapshot, left)) => {
                    mounts.insert(crate::git_source::TARGET.into(), snapshot);
                    remaining = left;
                }
                Err(error) if optional => {
                    tracing::warn!(%attempt, %error, "optional Git history unavailable");
                    eprintln!("aq-sandbox-harness: optional Git history unavailable: {error:#}");
                }
                Err(error) => return Err(error),
            }
        }
        self.0 = mounts;
        Ok(remaining)
    }
}

pub struct ProjectTree {
    pub project: uuid::Uuid,
    pub path: PathBuf,
    pub entries: Vec<TreeEntry>,
    /// Where the sandbox gets the tree: `/aq/projects/<project>`, or
    /// `/aq/main` for the view of main (project nil, never copied back).
    pub target: String,
}

/// Source uploaded for one attempt and used to measure the retained changes.
pub struct LaunchTrees {
    pub home: Vec<TreeEntry>,
    pub siblings: Vec<ProjectTree>,
    /// Read-only children mounted over placeholders of `home` or a sibling.
    pub children: Vec<ChildMount>,
}

impl LaunchTrees {
    pub fn collect(primary: &Path, _legacy_limit: u64) -> Result<Self> {
        let limit = u64::MAX;
        let home = collect_streamed(primary)?;
        let siblings = upload_trees(primary, after_tree(limit, &home)?)?;
        let children = child_mounts(primary)?;
        for child in &children {
            let entries = match child.parent {
                None => &home,
                Some(parent) => {
                    &siblings
                        .iter()
                        .find(|tree| tree.project == parent)
                        .context("submodule parent absent from the uploaded trees")?
                        .entries
                }
            };
            check_uploaded_placeholder(entries, &child.path)?;
        }
        Ok(Self {
            home,
            siblings,
            children,
        })
    }

    fn placeholders(&self, parent: Option<uuid::Uuid>) -> Vec<&str> {
        (self.children.iter())
            .filter(|c| c.parent == parent)
            .map(|c| c.path.as_str())
            .collect()
    }

    /// Home as uploaded: without the placeholders the daemon mounts over.
    pub fn upload_home(&self) -> Cow<'_, [TreeEntry]> {
        upload_view(&self.home, &self.placeholders(None))
    }

    /// A sibling (or the view of main) as uploaded.
    pub fn upload_sibling<'a>(&self, tree: &'a ProjectTree) -> Cow<'a, [TreeEntry]> {
        let parent = Some(tree.project).filter(|p| !p.is_nil());
        match parent {
            Some(_) => upload_view(&tree.entries, &self.placeholders(parent)),
            None => Cow::Borrowed(&tree.entries),
        }
    }

    /// Validate all returned trees before writing. Measure the retained source
    /// against what was uploaded so a repeated copy-back reports the same edits.
    pub fn copy_back(
        &self,
        primary: &Path,
        home: &[TreeEntry],
        siblings: &[ProjectTree],
    ) -> Result<Vec<String>> {
        let originals = siblings
            .iter()
            .map(|tree| {
                self.siblings
                    .iter()
                    .find(|original| original.project == tree.project)
                    .context("returned project was absent at launch")
            })
            .collect::<Result<Vec<_>>>()?;
        check(siblings)?;
        sync_tree(primary, home)?;
        let mut changed = changes_since(primary, &self.home)?;
        for (tree, original) in siblings.iter().zip(originals) {
            sync_tree(&tree.path, &tree.entries)?;
            changed.extend(
                changes_since(&tree.path, &original.entries)?
                    .into_iter()
                    .map(|path| format!("{}/{path}", tree.target)),
            );
        }
        Ok(changed)
    }
}

pub fn after_tree(mut remaining: u64, entries: &[TreeEntry]) -> Result<u64> {
    for entry in entries {
        if let Some(len) = crate::tar::spool::file_len(entry) {
            remaining = remaining
                .checked_sub(len)
                .context("sibling workspace byte bound")?;
        }
    }
    Ok(remaining)
}

pub fn writable_trees(primary: &Path, _legacy_limit: u64) -> Result<Vec<ProjectTree>> {
    let limit = u64::MAX;
    let plan = workspaces::load(primary)?;
    let mut remaining = limit;
    let mut trees = Vec::new();
    for entry in plan
        .workspaces
        .into_iter()
        .filter(|entry| entry.access == Access::Write)
    {
        let path = workspaces::checkout_path(primary, entry.project_id);
        let entries = collect_streamed(&path)?;
        remaining = after_tree(remaining, &entries)?;
        trees.push(ProjectTree {
            project: entry.project_id,
            path,
            entries,
            target: workspaces::sandbox_path(entry.project_id),
        });
    }
    Ok(trees)
}

/// The trees uploaded beside Home: the writable projects, then the attempt's
/// view of main ([`aq_node_git::main_view`]); legacy limits are ignored.
pub fn upload_trees(primary: &Path, _legacy_limit: u64) -> Result<Vec<ProjectTree>> {
    let limit = u64::MAX;
    let mut trees = writable_trees(primary, limit)?;
    let view = aq_node_git::main_view(primary);
    if !aq_node_git::NodeGit::open(primary).is_ok_and(|tree| tree.main.is_some()) {
        return Ok(trees);
    }
    match collect_streamed(&view) {
        Ok(entries) => trees.push(ProjectTree {
            project: uuid::Uuid::nil(),
            path: view,
            entries: entries.into_iter().map(read_only).collect(),
            target: aq_node_git::SANDBOX_MAIN.into(),
        }),
        Err(error) => tracing::warn!(%error, "view of main left out of the sandbox"),
    }
    Ok(trees)
}

/// Files of the main view lose their write bits; directories keep theirs so
/// the daemon can unpack into them.
fn read_only(entry: TreeEntry) -> TreeEntry {
    match entry {
        TreeEntry::SpoolFile { path, mode, data } => TreeEntry::SpoolFile {
            path,
            mode: mode & !0o222,
            data,
        },
        TreeEntry::File { path, mode, data } => TreeEntry::File {
            path,
            mode: mode & !0o222,
            data,
        },
        other => other,
    }
}

pub async fn returned_trees<F>(
    primary: &Path,
    _legacy_limit: u64,
    mut read: impl FnMut(uuid::Uuid, u64) -> F,
) -> Result<Vec<ProjectTree>>
where
    F: Future<Output = Result<Vec<TreeEntry>>> + Send,
{
    let mut remaining = u64::MAX;
    let plan = workspaces::load(primary)?;
    let mut trees = Vec::new();
    for entry in plan
        .workspaces
        .into_iter()
        .filter(|entry| entry.access == Access::Write)
    {
        let project = entry.project_id;
        let entries = read(project, remaining)
            .await
            .with_context(|| format!("copy-back of project {project}"))?;
        let entries = without_children(primary, Some(project), entries)?;
        remaining = after_tree(remaining, &entries)?;
        trees.push(ProjectTree {
            project,
            path: workspaces::checkout_path(primary, project),
            entries,
            target: workspaces::sandbox_path(project),
        });
    }
    Ok(trees)
}

/// Every tree passes the copy-back path checks before any of them is written: a refused
/// sibling leaves every checkout as it was (the error carries `CopyBackRefused`).
pub fn check(trees: &[ProjectTree]) -> Result<()> {
    for tree in trees {
        check_tree_in(&tree.path, &tree.entries)
            .with_context(|| format!("copy-back of project {}", tree.project))?;
    }
    Ok(())
}

pub fn apply(trees: &[ProjectTree]) -> Result<Vec<String>> {
    check(trees)?;
    let mut changed = Vec::new();
    for tree in trees {
        changed.extend(
            sync_tree(&tree.path, &tree.entries)?
                .into_iter()
                .map(|path| format!("{}/{path}", tree.target)),
        );
    }
    Ok(changed)
}

pub fn note(primary: &Path) -> Result<String> {
    let mut note = String::new();
    let children = child_mounts(primary)?;
    for entry in workspaces::load(primary)?.workspaces {
        use std::fmt::Write as _;
        let access = if entry.access == Access::Read {
            "read-only"
        } else {
            "writable"
        };
        let child = children.iter().find(|c| c.project == entry.project_id);
        let (path, kind) = match child {
            Some(child) => (child.target(), " submodule"),
            None => (workspaces::sandbox_path(entry.project_id), ""),
        };
        writeln!(
            note,
            "Related project {}: {path} ({access}{kind}, revision {}).",
            entry.project_id, entry.checkout_head,
        )?;
    }
    if !note.is_empty() {
        note.insert_str(0, "\nSibling checkouts are mounted separately from Home (/aq/work). Run each project's checks in its own checkout.\n");
    }
    Ok(note)
}

/// Verify every recovered tree before a checkout is modified.
pub fn refuse_credentials(primary: &[TreeEntry], siblings: &[ProjectTree]) -> Result<()> {
    use crate::workspace::{CredentialRefused, try_credential_shaped};
    let mut leaked = try_credential_shaped(primary)?;
    for tree in siblings {
        leaked |= try_credential_shaped(&tree.entries)?;
    }
    if leaked {
        let e = anyhow::anyhow!("credential in stopped workspace");
        return Err(e.context(CredentialRefused));
    }
    Ok(())
}

#[cfg(test)]
mod mount_tests;

#[cfg(test)]
mod check_tests {
    use super::*;
    use crate::workspace::CopyBackRefused;

    #[test]
    fn copy_back_reports_changes_against_launch_for_home_and_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let sibling = dir.path().join("sibling");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        std::fs::write(home.join("old.txt"), "before").unwrap();
        std::fs::write(sibling.join("changed.txt"), "before").unwrap();
        let project = uuid::Uuid::new_v4();
        let snapshot = || ProjectTree {
            project,
            path: sibling.clone(),
            entries: collect_tree(&sibling, 1024).unwrap(),
            target: "/aq/projects/sibling".into(),
        };
        let launch = LaunchTrees {
            home: collect_tree(&home, 1024).unwrap(),
            siblings: vec![snapshot()],
            children: Vec::new(),
        };
        std::fs::remove_file(home.join("old.txt")).unwrap();
        std::fs::write(home.join("readme-task.txt"), "added").unwrap();
        std::fs::write(sibling.join("changed.txt"), "after").unwrap();
        let captured = collect_tree(&home, 1024).unwrap();
        let captured_sibling = snapshot();
        for _ in 0..2 {
            assert_eq!(
                launch
                    .copy_back(&home, &captured, std::slice::from_ref(&captured_sibling))
                    .unwrap(),
                [
                    "old.txt",
                    "readme-task.txt",
                    "/aq/projects/sibling/changed.txt"
                ]
            );
        }
    }

    /// One sibling's refused path leaves every sibling checkout as it was.
    #[test]
    fn a_refused_sibling_writes_no_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let tree = |name: &str, path: &str| {
            let root = dir.path().join(name);
            std::fs::create_dir(&root).unwrap();
            ProjectTree {
                project: uuid::Uuid::new_v4(),
                path: root,
                entries: vec![TreeEntry::File {
                    path: path.into(),
                    mode: 0o644,
                    data: b"x".to_vec(),
                }],
                target: format!("/aq/projects/{name}"),
            }
        };
        let trees = [tree("good", "ok.txt"), tree("bad", "../escape.txt")];
        let refused = apply(&trees).unwrap_err();
        assert!(
            refused.downcast_ref::<CopyBackRefused>().is_some(),
            "{refused:#}"
        );
        assert!(check(&trees).is_err());
        assert!(!dir.path().join("good/ok.txt").exists());
        assert!(!dir.path().join("escape.txt").exists());
        assert_eq!(apply(&trees[..1]).unwrap(), ["/aq/projects/good/ok.txt"]);
    }
}
