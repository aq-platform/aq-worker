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
//!
//! Directory-only rules (`node_modules/`): Git applies such a rule only to a path it sees as a
//! directory, through the index or the worktree. An archived link at that name is not one, and
//! the worktree usually has nothing there, so `git check-ignore node_modules` is silent (AQ
//! 341735b1: a top-level `node_modules -> /…` link refused the whole copy-back). Policy: an
//! untracked link the checks refuse is also left out when the last rule matching its path as
//! a directory is a directory-only rule that ignores it. A link at such a name stands in for
//! the install directory the rule names, and leaving it out writes nothing. A rule that only
//! ignores the contents (`node_modules/*`), a negation, a tracked path or a worktree link on
//! the way keep the refusal.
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

/// Relative paths in a captured container archive (`(path, is_dir)`) that `root`'s Git
/// ignores and does not track. Empty when `root` has no local Git metadata or Git fails.
pub fn ignored_capture_paths(root: &Path, paths: &[(String, bool)]) -> BTreeSet<String> {
    if paths.is_empty() {
        return BTreeSet::new();
    }
    let candidates: Vec<Candidate<'_>> = paths
        .iter()
        .filter(|(path, _)| path != ".git" && !path.starts_with(".git/"))
        .map(|(path, is_dir)| Candidate {
            path: path.as_str(),
            link: *is_dir,
        })
        .collect();
    if candidates.is_empty() {
        return BTreeSet::new();
    }
    ignored_untracked(root, &candidates).unwrap_or_default()
}

/// Plain paths (not `.git`) the link checks refuse: a link leaving the workspace, or an entry
/// below a path the archive makes a link. A malformed path is never a candidate.
fn refused_links(entries: &[TreeEntry]) -> Vec<Candidate<'_>> {
    let links = workspace::archive_links(entries);
    (entries.iter())
        .filter(|e| {
            let rel = e.path();
            workspace::plain_path(rel)
                && !workspace::git_path(rel)
                && (workspace::escaping_link(e) || workspace::below_link(rel, &links))
        })
        .map(|e| Candidate {
            path: e.path(),
            link: matches!(e, TreeEntry::Symlink { .. }),
        })
        .collect()
}

/// A refused entry's path, and whether the archive makes it a link.
struct Candidate<'a> {
    path: &'a str,
    link: bool,
}

fn ignored_untracked(root: &Path, candidates: &[Candidate<'_>]) -> Result<BTreeSet<String>> {
    // The worktree's own Git, not a repository above it.
    let git_dir = std::fs::symlink_metadata(root.join(".git")).context("worktree Git metadata")?;
    ensure!(
        git_dir.is_dir() || git_dir.is_file(),
        "worktree Git metadata is not local"
    );
    let mut input = Vec::new();
    for candidate in candidates {
        input.extend_from_slice(candidate.path.as_bytes());
        input.push(0);
    }
    // Without --no-index, a path the index tracks is never reported as ignored.
    let ignored = git(root, &["check-ignore", "-z", "--stdin"], input)?;
    ensure!(
        matches!(ignored.status.code(), Some(0 | 1)),
        "git check-ignore failed"
    );
    let mut ignored: BTreeSet<Vec<u8>> = paths(&ignored.stdout).map(<[u8]>::to_vec).collect();
    let unmatched_links = (candidates.iter())
        .filter(|c| c.link && !ignored.contains(c.path.as_bytes()))
        .map(|c| c.path);
    ignored.extend(directory_ignored(root, unmatched_links));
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
        .map(|candidate| candidate.path)
        .filter(|path| ignored.contains(path.as_bytes()) && !tracks(&tracked, path))
        .map(str::to_owned)
        .collect())
}

/// The `links` a directory-only rule ignores as directories (see the module notes): Git asked
/// about `<link>/`, accepting only a non-negated rule that ends in `/`. A link whose worktree
/// path, or a parent of it, is a link is not asked (Git refuses a path beyond a link). Git
/// that cannot answer adds nothing; the refusal stands.
fn directory_ignored<'a>(root: &Path, links: impl Iterator<Item = &'a str>) -> Vec<Vec<u8>> {
    let mut input = Vec::new();
    for link in links.filter(|link| !through_worktree_link(root, link)) {
        input.extend_from_slice(link.as_bytes());
        input.extend_from_slice(b"/\0");
    }
    if input.is_empty() {
        return Vec::new();
    }
    let answer = match git(root, &["check-ignore", "-v", "-z", "--stdin"], input) {
        Ok(answer) if matches!(answer.status.code(), Some(0 | 1)) => answer,
        Ok(_) | Err(_) => {
            tracing::warn!("copy-back cannot read directory-only ignore rules for its links");
            return Vec::new();
        }
    };
    // `-v -z` answers <source> NUL <line> NUL <pattern> NUL <path> NUL per matched path.
    let fields: Vec<&[u8]> = answer.stdout.split(|b| *b == 0).collect();
    (fields.chunks_exact(4))
        .filter(|f| f[2].ends_with(b"/") && !f[2].starts_with(b"!"))
        .filter_map(|f| f[3].strip_suffix(b"/"))
        .map(<[u8]>::to_vec)
        .collect()
}

/// Whether `rel` in the worktree `root`, or a parent of it, is a link (or cannot be read).
fn through_worktree_link(root: &Path, rel: &str) -> bool {
    (Path::new(rel).ancestors())
        .take_while(|path| !path.as_os_str().is_empty())
        .any(|path| match std::fs::symlink_metadata(root.join(path)) {
            Ok(meta) => meta.file_type().is_symlink(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        })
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
        checkout_with(PLAIN_RULE)
    }
    /// A committed checkout whose `.gitignore` holds `rules`, with the archive's modes.
    fn checkout_with(rules: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        git_ok(path, &["init", "--quiet"]);
        std::fs::write(path.join(".gitignore"), rules).unwrap();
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

    const PLAIN_RULE: &str = "node_modules\n";
    /// The directory-only rule of the usual Node `.gitignore` (AQ 341735b1).
    const DIRECTORY_RULE: &str = "node_modules/\n";
    const PNPM_LINK: &str =
        "node_modules/.pnpm/@asamuzakjp+css-color@7.1.9/node_modules/@csstools/css-calc";
    const PNPM_STORE: &str =
        "node_modules/.pnpm/@csstools+css-calc@2.1.4/node_modules/@csstools/css-calc";

    /// The sandbox after an edit and a `pnpm install`: a real `node_modules` tree whose
    /// package links climb out of their directory (`..`), plus absolute links.
    fn pnpm_tree() -> Vec<TreeEntry> {
        pnpm_tree_with(PLAIN_RULE)
    }
    fn pnpm_tree_with(rules: &str) -> Vec<TreeEntry> {
        let mut entries = vec![
            file(".gitignore", rules.as_bytes()),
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
    /// Also under the directory-only rule `node_modules/` (AQ 341735b1).
    #[test]
    fn a_pnpm_node_modules_tree_is_copied_back_without_its_escaping_links() {
        for rules in [PLAIN_RULE, DIRECTORY_RULE] {
            pnpm_tree_is_copied_back_without_its_escaping_links(rules);
        }
    }
    fn pnpm_tree_is_copied_back_without_its_escaping_links(rules: &str) {
        let root = checkout_with(rules);
        let path = root.path();
        std::fs::create_dir_all(path.join("node_modules/.bin")).unwrap();
        std::fs::write(path.join("node_modules/.bin/tsc"), b"node's own\n").unwrap();
        assert!(
            check_tree_in(path, &pnpm_tree_with(rules)).is_ok(),
            "{rules}"
        );
        let entries =
            crate::dependency_links::salvage_tree(path, pnpm_tree_with(rules), None).unwrap();
        assert_eq!(
            entries,
            pnpm_tree_with(rules),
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

    /// The sandbox after an edit and an install that links `node_modules` itself to a store
    /// outside the workspace (absolute), and a nested package's `node_modules` that climbs out.
    fn linked_install_tree(rules: &str, nested: bool) -> Vec<TreeEntry> {
        let mut entries = vec![
            file(".gitignore", rules.as_bytes()),
            dir("src"),
            file("src/app.js", b"edited\n"),
            link("node_modules", "/opt/shared-store/node_modules"),
        ];
        if nested {
            entries.extend([
                dir("packages"),
                dir("packages/web"),
                link("packages/web/node_modules", "../../../store/web"),
            ]);
        }
        entries
    }

    /// AQ 341735b1 (dashboard case 133950ee): a top-level `node_modules` that is an absolute
    /// link, and a nested one that leaves the workspace, are left out (never followed, never
    /// written) under the plain rule and under the directory-only rules Git would not apply to
    /// a link. The source edit is copied back.
    #[test]
    fn a_top_level_node_modules_link_is_left_out_under_plain_and_directory_only_rules() {
        let cases = [
            (PLAIN_RULE, true),
            (DIRECTORY_RULE, true),
            ("**/node_modules/\n", true),
            ("/node_modules/\n", false),
        ];
        for (rules, nested) in cases {
            let root = checkout_with(rules);
            let path = root.path();
            let entries = linked_install_tree(rules, nested);
            assert!(check_tree_in(path, &entries).is_ok(), "{rules}");
            let changed = sync_tree(path, &entries).unwrap_or_else(|e| panic!("{rules}: {e:#}"));
            assert!(changed.contains(&"src/app.js".to_owned()), "{changed:?}");
            for omitted in ["node_modules", "packages/web/node_modules"] {
                assert!(!changed.iter().any(|c| c == omitted), "{rules}: {omitted}");
                assert!(
                    std::fs::symlink_metadata(path.join(omitted)).is_err(),
                    "{omitted}"
                );
            }
            assert_eq!(std::fs::read(path.join("src/app.js")).unwrap(), b"edited\n");
            assert!(sync_tree(path, &entries).unwrap().is_empty(), "idempotent");
        }
    }

    /// The directory-only policy is narrow: a rule that ignores only the contents, a later
    /// negation, a rule for another name, a tracked path below the link, or a worktree link
    /// at that path (Git will not answer beyond it) keeps the refusal, before any write.
    #[test]
    fn a_directory_only_rule_does_not_leave_out_other_escaping_links() {
        let cases: [(&str, &[&str]); 5] = [
            ("node_modules/*\n", &[]),
            ("node_modules/\n!node_modules/\n", &[]),
            ("build/\n", &[]),
            (DIRECTORY_RULE, &["add", "--force", "node_modules/pinned"]),
            (DIRECTORY_RULE, &["worktree link"]),
        ];
        for (rules, prepare) in cases {
            let root = checkout_with(rules);
            let path = root.path();
            match prepare {
                ["add", ..] => {
                    std::fs::create_dir(path.join("node_modules")).unwrap();
                    std::fs::write(path.join("node_modules/pinned"), b"x").unwrap();
                    git_ok(path, prepare);
                    std::fs::remove_dir_all(path.join("node_modules")).unwrap();
                }
                [_] => {
                    std::os::unix::fs::symlink("/opt/elsewhere", path.join("node_modules")).unwrap()
                }
                _ => {}
            }
            let e = sync_tree(path, &linked_install_tree(rules, false)).unwrap_err();
            assert_eq!(
                refusal_code(&e),
                Some("copy_back_refused"),
                "{rules}: {e:#}"
            );
            assert_eq!(refused_path(&e), Some("node_modules"), "{rules}: {e:#}");
            let shown = format!("{e:#}");
            assert!(shown.contains("untracked, Git-ignored"), "{shown}");
            assert_eq!(std::fs::read(path.join("src/app.js")).unwrap(), b"base\n");
        }
        // A link elsewhere under the directory-only rule is still refused.
        let root = checkout_with(DIRECTORY_RULE);
        let mut entries = linked_install_tree(DIRECTORY_RULE, false);
        entries.push(link("src/out", "/etc"));
        let e = sync_tree(root.path(), &entries).unwrap_err();
        assert_eq!(refused_path(&e), Some("src/out"), "{e:#}");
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
