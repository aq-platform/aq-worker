//! Sandbox source trees and optional offline Git history. Git authority stays on the node.
use crate::{
    docker_engine::WorkspaceBindPaths,
    tar::TreeEntry,
    workspace::{changes_since, check_tree_in, collect_tree, sync_tree},
};
use anyhow::{Context, Result};
use aq_node_git::workspaces::{self, Access};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Only the staging code can choose bind targets and daemon paths.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadOnlySources(BTreeMap<String, PathBuf>);

impl ReadOnlySources {
    pub fn mounts(&self) -> impl Iterator<Item = serde_json::Value> + '_ {
        self.0
            .iter()
            .map(|(target, path)| crate::docker_engine::bind(path, target, true))
    }

    /// Charge all read-only sources before uploading Home and the optional main view.
    pub fn stage(
        &mut self,
        primary: &Path,
        mut remaining: u64,
        mapping: Option<&WorkspaceBindPaths>,
        git: Option<(uuid::Uuid, &Path)>,
    ) -> Result<u64> {
        let plan = workspaces::load(primary)?;
        plan.require_hydration_supported()?;
        let mut mounts = BTreeMap::new();
        let daemon =
            || mapping.context("read-only sources require a worker-to-daemon path mapping");
        for entry in plan
            .workspaces
            .into_iter()
            .filter(|entry| entry.access == Access::Read)
        {
            let checkout = workspaces::checkout_path(primary, entry.project_id);
            let snapshot = workspaces::readonly_path(primary, entry.project_id);
            let entries = collect_tree(&checkout, remaining)?;
            remaining = after_tree(remaining, &entries)?;
            std::fs::create_dir_all(&snapshot)?;
            sync_tree(&snapshot, &entries)?;
            mounts.insert(
                workspaces::sandbox_path(entry.project_id),
                daemon()?.on_daemon(&snapshot)?,
            );
        }
        if let Some((attempt, driver_file)) = git {
            let mapping = daemon()?;
            let private = driver_file.parent().context("sandbox driver directory")?;
            let (snapshot, left) = crate::git_source::stage(primary, attempt, private, remaining)?;
            mounts.insert(
                crate::git_source::TARGET.into(),
                mapping.on_daemon(&snapshot)?,
            );
            remaining = left;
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
}

impl LaunchTrees {
    pub fn collect(primary: &Path, limit: u64) -> Result<Self> {
        let home = collect_tree(primary, limit)?;
        let siblings = upload_trees(primary, after_tree(limit, &home)?)?;
        Ok(Self { home, siblings })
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
        if let TreeEntry::File { data, .. } = entry {
            remaining = remaining
                .checked_sub(data.len() as u64)
                .context("sibling workspace byte bound")?;
        }
    }
    Ok(remaining)
}

pub fn writable_trees(primary: &Path, limit: u64) -> Result<Vec<ProjectTree>> {
    let plan = workspaces::load(primary)?;
    let mut remaining = limit;
    let mut trees = Vec::new();
    for entry in plan
        .workspaces
        .into_iter()
        .filter(|entry| entry.access == Access::Write)
    {
        let path = workspaces::checkout_path(primary, entry.project_id);
        let entries = collect_tree(&path, remaining)?;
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
/// view of main ([`aq_node_git::main_view`]) when it fits what is left of `limit`.
pub fn upload_trees(primary: &Path, limit: u64) -> Result<Vec<ProjectTree>> {
    let mut trees = writable_trees(primary, limit)?;
    let view = aq_node_git::main_view(primary);
    if !aq_node_git::NodeGit::open(primary).is_ok_and(|tree| tree.main.is_some()) {
        return Ok(trees);
    }
    let remaining = trees
        .iter()
        .try_fold(limit, |left, tree| after_tree(left, &tree.entries))?;
    match collect_tree(&view, remaining) {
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
    mut remaining: u64,
    mut read: impl FnMut(uuid::Uuid, u64) -> F,
) -> Result<Vec<ProjectTree>>
where
    F: Future<Output = Result<Vec<TreeEntry>>> + Send,
{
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
    for entry in workspaces::load(primary)?.workspaces {
        use std::fmt::Write as _;
        let access = if entry.access == Access::Read {
            "read-only"
        } else {
            "writable"
        };
        writeln!(
            note,
            "Related project {}: {} ({access}, revision {}).",
            entry.project_id,
            workspaces::sandbox_path(entry.project_id),
            entry.checkout_head,
        )?;
    }
    if !note.is_empty() {
        note.insert_str(0, "\nSibling checkouts are mounted separately from Home (/aq/work). Run each project's checks in its own checkout.\n");
    }
    Ok(note)
}

/// Verify every recovered tree before a checkout is modified.
pub fn refuse_credentials(primary: &[TreeEntry], siblings: &[ProjectTree]) -> Result<()> {
    use crate::workspace::{CredentialRefused, credential_shaped};
    let leaked =
        credential_shaped(primary) || siblings.iter().any(|tree| credential_shaped(&tree.entries));
    if leaked {
        let e = anyhow::anyhow!("credential in stopped workspace");
        return Err(e.context(CredentialRefused));
    }
    Ok(())
}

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
