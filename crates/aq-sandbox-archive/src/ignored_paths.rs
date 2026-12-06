//! Copy-back entries at untracked, Git-ignored paths of the worktree.
//!
//! A package manager's install tree in the sandbox (pnpm's `node_modules/.pnpm/*/node_modules`
//! links, `node_modules/.bin` links to absolute paths) holds links the copy-back's path checks
//! refuse. Such a tree is not source: the worktree's Git ignores it and tracks nothing in it.
//! The copy-back leaves those entries out, and leaves the worktree's own paths there as they
//! are, instead of refusing the whole result. Only an entry the checks would refuse (a link
//! leaving the workspace, an entry below an archived link) is considered, and only with the
//! worktree's Git as evidence, read before any write: a tracked path (in the index or HEAD, or
//! with a tracked path below it), a path the rules do not ignore, or Git that cannot answer
//! keeps the refusal. A link is never followed.
use crate::{tar::TreeEntry, workspace};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

/// The entries of `entries` the copy-back checks would refuse at paths `root`'s Git ignores and
/// does not track. Empty when nothing is refused or Git cannot answer (the refusal stands).
pub(crate) fn omissible(root: &Path, entries: &[TreeEntry]) -> BTreeSet<String> {
    let refused = refused_links(entries);
    if refused.is_empty() {
        return BTreeSet::new();
    }
    ignored_untracked(root, &refused).unwrap_or_else(|error| {
        let error = format!("{error:#}");
        tracing::warn!(%error, "copy-back cannot read the worktree's Git ignore evidence");
        BTreeSet::new()
    })
}

/// Plain paths (not `.git`) the link checks refuse: a link leaving the workspace, or an entry
/// below a path the archive makes a link. A malformed path is never a candidate.
fn refused_links(entries: &[TreeEntry]) -> Vec<&str> {
    let links = workspace::archive_links(entries);
    (entries.iter())
        .filter(|e| {
            let rel = e.path();
            workspace::plain_path(rel)
                && !workspace::git_path(rel)
                && (workspace::escaping_link(e) || workspace::below_link(rel, &links))
        })
        .map(TreeEntry::path)
        .collect()
}

fn ignored_untracked(root: &Path, candidates: &[&str]) -> Result<BTreeSet<String>> {
    // The worktree's own Git, not a repository above it.
    let git_dir = std::fs::symlink_metadata(root.join(".git")).context("worktree Git metadata")?;
    ensure!(
        git_dir.is_dir() || git_dir.is_file(),
        "worktree Git metadata is not local"
    );
    let mut input = Vec::new();
    for path in candidates {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    // Without --no-index, a path the index tracks is never reported as ignored.
    let ignored = git(root, &["check-ignore", "-z", "--stdin"], input)?;
    ensure!(
        matches!(ignored.status.code(), Some(0 | 1)),
        "git check-ignore failed"
    );
    let ignored: BTreeSet<&[u8]> = paths(&ignored.stdout).collect();
    if ignored.is_empty() {
        return Ok(BTreeSet::new());
    }
    let index = git(root, &["ls-files", "-z", "--cached"], Vec::new())?;
    let head = git(
        root,
        &["ls-tree", "-r", "-z", "--name-only", "HEAD"],
        Vec::new(),
    )?;
    ensure!(
        index.status.success() && head.status.success(),
        "worktree tracking evidence is unavailable"
    );
    let tracked: BTreeSet<&[u8]> = paths(&index.stdout).chain(paths(&head.stdout)).collect();
    Ok((candidates.iter())
        .filter(|path| ignored.contains(path.as_bytes()) && !tracks(&tracked, path))
        .map(|path| (*path).to_owned())
        .collect())
}

fn paths(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output.split(|b| *b == 0).filter(|p| !p.is_empty())
}

/// Whether Git tracks `path` or anything below it.
fn tracks(tracked: &BTreeSet<&[u8]>, path: &str) -> bool {
    let below = format!("{path}/");
    let below = below.as_bytes();
    tracked.contains(path.as_bytes())
        || (tracked.range(below..).next()).is_some_and(|t| t.starts_with(below))
}

fn git(root: &Path, args: &[&str], input: Vec<u8>) -> Result<Output> {
    let mut child = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "-C"])
        .arg(root)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("run git in the worktree")?;
    let mut stdin = child.stdin.take().context("git stdin")?;
    // Written beside the read: a large answer must not block git while it waits for input.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output().context("read git's answer")?;
    // A git that stopped reading early fails its own status.
    let _ = writer.join();
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{check_tree_in, refusal_code, refused_path, sync_tree};

    fn git_ok(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=t@example.invalid"])
            .args([
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }
    fn file(path: &str, data: &[u8]) -> TreeEntry {
        TreeEntry::File {
            path: path.into(),
            mode: 0o644,
            data: data.to_vec(),
        }
    }
    fn dir(path: &str) -> TreeEntry {
        TreeEntry::Dir {
            path: path.into(),
            mode: 0o755,
        }
    }
    fn link(path: &str, target: &str) -> TreeEntry {
        TreeEntry::Symlink {
            path: path.into(),
            target: target.into(),
        }
    }
    /// A committed checkout that ignores `node_modules`, with the archive's modes.
    fn checkout() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        git_ok(path, &["init", "--quiet"]);
        std::fs::write(path.join(".gitignore"), b"node_modules\n").unwrap();
        std::fs::create_dir(path.join("src")).unwrap();
        std::fs::write(path.join("src/app.js"), b"base\n").unwrap();
        for (rel, mode) in [(".gitignore", 0o644), ("src", 0o755), ("src/app.js", 0o644)] {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(path.join(rel), mode).unwrap();
        }
        git_ok(path, &["add", "."]);
        git_ok(path, &["commit", "--quiet", "-m", "base"]);
        root
    }

    const PNPM_LINK: &str =
        "node_modules/.pnpm/@asamuzakjp+css-color@7.1.9/node_modules/@csstools/css-calc";
    const PNPM_STORE: &str =
        "node_modules/.pnpm/@csstools+css-calc@2.1.4/node_modules/@csstools/css-calc";

    /// The sandbox after an edit and a `pnpm install`: a real `node_modules` tree whose
    /// package links climb out of their directory (`..`), plus absolute links.
    fn pnpm_tree() -> Vec<TreeEntry> {
        let mut entries = vec![
            file(".gitignore", b"node_modules\n"),
            dir("src"),
            file("src/app.js", b"edited\n"),
        ];
        for path in [
            "node_modules",
            "node_modules/.bin",
            "node_modules/@csstools",
            "node_modules/.pnpm",
            "node_modules/.pnpm/@asamuzakjp+css-color@7.1.9",
            "node_modules/.pnpm/@asamuzakjp+css-color@7.1.9/node_modules",
            "node_modules/.pnpm/@asamuzakjp+css-color@7.1.9/node_modules/@csstools",
            "node_modules/.pnpm/@csstools+css-calc@2.1.4",
            "node_modules/.pnpm/@csstools+css-calc@2.1.4/node_modules",
            "node_modules/.pnpm/@csstools+css-calc@2.1.4/node_modules/@csstools",
            PNPM_STORE,
        ] {
            entries.push(dir(path));
        }
        entries.extend([
            file(&format!("{PNPM_STORE}/index.js"), b"module.exports = 1;\n"),
            link(
                PNPM_LINK,
                "../../../@csstools+css-calc@2.1.4/node_modules/@csstools/css-calc",
            ),
            // A link that stays inside the workspace is copied back.
            link(
                "node_modules/css-calc",
                ".pnpm/@csstools+css-calc@2.1.4/node_modules/@csstools/css-calc",
            ),
            link(
                "node_modules/@csstools/css-calc",
                "../.pnpm/@csstools+css-calc@2.1.4/node_modules/@csstools/css-calc",
            ),
            link(
                "node_modules/.bin/tsc",
                "/usr/local/lib/node_modules/tsc/bin",
            ),
            link("node_modules/.pnpm/node_modules", "/tmp/pnpm-store/v3"),
        ]);
        entries
    }

    /// AQ 3b1b4e29: an untracked, ignored pnpm `node_modules` with escaping and absolute
    /// links no longer refuses the copy-back. The source edit is copied back; the refused
    /// links are left out (never followed); the worktree's own paths there stay as they were.
    #[test]
    fn a_pnpm_node_modules_tree_is_copied_back_without_its_escaping_links() {
        let root = checkout();
        let path = root.path();
        std::fs::create_dir_all(path.join("node_modules/.bin")).unwrap();
        std::fs::write(path.join("node_modules/.bin/tsc"), b"node's own\n").unwrap();
        assert!(check_tree_in(path, &pnpm_tree()).is_ok());
        let entries = crate::dependency_links::salvage_tree(path, pnpm_tree(), None).unwrap();
        assert_eq!(
            entries,
            pnpm_tree(),
            "salvage keeps the tree; the copy-back omits"
        );
        let changed = sync_tree(path, &entries).unwrap();
        assert!(changed.contains(&"src/app.js".to_owned()), "{changed:?}");
        let omitted = [
            PNPM_LINK,
            "node_modules/@csstools/css-calc",
            "node_modules/.bin/tsc",
            "node_modules/.pnpm/node_modules",
        ];
        for omitted in omitted {
            assert!(!changed.iter().any(|c| c == omitted), "{omitted}");
        }
        assert_eq!(std::fs::read(path.join("src/app.js")).unwrap(), b"edited\n");
        assert!(std::fs::symlink_metadata(path.join(PNPM_LINK)).is_err());
        assert!(std::fs::symlink_metadata(path.join("node_modules/.pnpm/node_modules")).is_err());
        assert_eq!(
            std::fs::read(path.join("node_modules/.bin/tsc")).unwrap(),
            b"node's own\n"
        );
        assert!(std::fs::symlink_metadata(path.join("node_modules/@csstools/css-calc")).is_err());
        let kept = path.join("node_modules/css-calc/index.js");
        assert_eq!(std::fs::read(kept).unwrap(), b"module.exports = 1;\n");
        assert!(sync_tree(path, &entries).unwrap().is_empty(), "idempotent");
    }

    /// Criterion 2: an escaping link at a path Git tracks (in the index, in HEAD, or with a
    /// tracked path below it) or does not ignore still refuses the whole copy-back, before
    /// any write, naming the path.
    #[test]
    fn escaping_links_at_tracked_or_unignored_paths_are_still_refused() {
        let cases: [(&str, &[&str]); 5] = [
            ("src/out", &[]),
            (
                "node_modules/pinned",
                &["add", "--force", "node_modules/pinned"],
            ),
            (
                "node_modules/pkg",
                &["add", "--force", "node_modules/pkg/index.js"],
            ),
            (
                "node_modules/pinned",
                &["rm", "--cached", "--quiet", "node_modules/pinned"],
            ),
            ("node_modules", &["add", "--force", "node_modules/pinned"]),
        ];
        for (index, (refused, prepare)) in cases.into_iter().enumerate() {
            let root = checkout();
            let path = root.path();
            if index == 3 {
                // Tracked in HEAD, staged for deletion: still a tracked source path.
                std::fs::create_dir(path.join("node_modules")).unwrap();
                std::fs::write(path.join("node_modules/pinned"), b"x").unwrap();
                git_ok(path, &["add", "--force", "node_modules/pinned"]);
                git_ok(path, &["commit", "--quiet", "-m", "pin"]);
            } else if !prepare.is_empty() {
                let tracked = path.join(prepare[2]);
                std::fs::create_dir_all(tracked.parent().unwrap()).unwrap();
                std::fs::write(&tracked, b"x").unwrap();
            }
            if !prepare.is_empty() {
                git_ok(path, prepare);
            }
            let _ = std::fs::remove_dir_all(path.join("node_modules"));
            let mut entries = pnpm_tree();
            entries.retain(|e| !e.path().starts_with(&format!("{refused}/")));
            entries.retain(|e| e.path() != refused);
            entries.push(link(refused, "/etc"));
            let e = sync_tree(path, &entries).unwrap_err();
            assert_eq!(refusal_code(&e), Some("copy_back_refused"), "{e:#}");
            assert_eq!(refused_path(&e), Some(refused), "{e:#}");
            let shown = format!("{e:#}");
            assert!(shown.contains("untracked, Git-ignored"), "{shown}");
            assert_eq!(std::fs::read(path.join("src/app.js")).unwrap(), b"base\n");
        }
    }

    /// Without the worktree's own Git (no repository, or only one above it), nothing is
    /// omitted: the refusal stands. A malformed path is never omitted.
    #[test]
    fn without_git_evidence_the_refusal_stands() {
        let outer = checkout();
        let inner = outer.path().join("node_modules/inner");
        std::fs::create_dir_all(&inner).unwrap();
        let plain = tempfile::tempdir().unwrap();
        for root in [plain.path(), inner.as_path()] {
            let e = sync_tree(root, &pnpm_tree()).unwrap_err();
            assert_eq!(refusal_code(&e), Some("copy_back_refused"));
            assert!(std::fs::symlink_metadata(root.join("src")).is_err());
        }
        let bad = [file("node_modules/../../escape", b"x")];
        let e = sync_tree(outer.path(), &bad).unwrap_err();
        assert_eq!(refusal_code(&e), Some("copy_back_refused"));
    }
}
