//! Disposable dependency links in a stopped sandbox's `/aq/work`.
//!
//! An ordinary npm install layout keeps the install tree outside the checkout and links it in
//! as a top-level `node_modules -> /tmp/...`. The copy-back's generic path checks refuse that
//! absolute link, so the stopped sandbox's real source edits could not be recovered. This
//! module drops such a link from the copy-back, but only on trustworthy evidence that it is a
//! disposable, untracked install artifact. Anything ambiguous is refused with the path it names
//! ([`RefusedPath`]), before any write, so the stopped sandbox stays as it is.
//!
//! The link is never followed: only its archive entry (its name, its kind and that nothing in
//! the archive sits below it) is read. The generic checks ([`check_tree_in`]) are unchanged and
//! still apply to every other entry.
use crate::{
    tar::TreeEntry,
    workspace::{CopyBackRefused, RefusedPath, check_tree_in},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::{Command, Stdio},
};

/// Install trees an ordinary package-manager layout puts at the checkout root.
const INSTALL_TREES: &[&str] = &["node_modules"];
/// Stopped checkouts may also contain a disposable link to compiled output or a Playwright report.
const SALVAGE_TREES: &[&str] = &["node_modules", "dist", "playwright-report"];
/// The most of a `.gitignore` read from the source checkout.
const IGNORE_FILE_BOUND: u64 = 1 << 20;

/// The stopped tree without its disposable top-level install links, and the links it dropped.
///
/// A top-level symlink in the applicable list is dropped when all of these hold:
/// - the source checkout (`checkout`, the node's clean checkout of the attempt's base, which
///   the sandbox never writes) has nothing at that path, or only the same link (its own
///   untracked copy, which the copy-back then removes, never following it), and neither its
///   Git HEAD nor its index tracks it or a descendant: dropping it neither deletes nor
///   replaces a tracked path;
/// - nothing in the archive sits below it;
/// - the root `.gitignore` in HEAD, the checkout and the returned tree ignore that name. A
///   directory-only rule (`node_modules/`) counts as the project's intent, although Git would
///   not apply it to a symlink of that name (and would commit the link).
///
/// Otherwise the copy-back is refused ([`CopyBackRefused`], with the path). Every other entry,
/// including a `node_modules` directory, is returned unchanged.
fn omit_install_links(
    git: &Path,
    checkout: &Path,
    entries: Vec<TreeEntry>,
) -> Result<(Vec<TreeEntry>, Vec<String>)> {
    let links: Vec<String> = escaping_links(&entries, SALVAGE_TREES)
        .map(str::to_owned)
        .collect();
    for link in &links {
        disposable(git, checkout, &entries, link, Held::SameLink)
            .with_context(|| RefusedPath::new(link))
            .context(CopyBackRefused)?;
    }
    let kept = entries
        .into_iter()
        .filter(|e| !links.iter().any(|l| l == e.path()));
    Ok((kept.collect(), links))
}

/// A root install link can match a directory-only ignore rule even though Git
/// treats the symlink itself as a file. Use the same proof on ordinary returns
/// and checkpoints that salvage uses for stopped sandboxes.
pub(crate) fn prove_install_links(
    checkout: &Path,
    entries: &[TreeEntry],
    omitted: &mut std::collections::BTreeSet<String>,
) {
    for link in escaping_links(entries, INSTALL_TREES) {
        // An ordinary return keeps the checkout's own omitted paths, so it needs them absent.
        let git = Path::new("git");
        // Git only sees the checkout. The returned tree must still agree that this
        // root link is disposable, even when the generic ignore check accepted it.
        if disposable(git, checkout, entries, link, Held::None).is_ok() {
            omitted.insert(link.to_owned());
        } else {
            omitted.remove(link);
        }
    }
}

fn escaping_links<'a>(
    entries: &'a [TreeEntry],
    names: &'a [&str],
) -> impl Iterator<Item = &'a str> {
    entries
        .iter()
        .filter(move |entry| {
            names.contains(&entry.path())
                && matches!(entry, TreeEntry::Symlink { .. })
                && crate::workspace::checked_entry(entry).is_err()
        })
        .map(TreeEntry::path)
}

/// [`omit_install_links`], then the copy-back's path checks on what is left: the tree a
/// salvage writes back, or an error carrying [`CopyBackRefused`] and the refused path.
pub fn salvage_tree(
    checkout: &Path,
    entries: Vec<TreeEntry>,
    node: Option<&aq_node_git::Config>,
) -> Result<Vec<TreeEntry>> {
    let git = node.map_or(Path::new("git"), |node| node.git.as_path());
    let (entries, omitted) = omit_install_links(git, checkout, entries)?;
    check_tree_in(checkout, &entries)?;
    if !omitted.is_empty() {
        tracing::warn!(
            ?omitted,
            "salvage copy-back omits untracked, ignored dependency or build-output links (not followed)"
        );
    }
    Ok(entries)
}

/// What the source checkout may already hold at a dropped install link's path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Nothing: an ordinary return leaves the checkout's own omitted paths as they are.
    None,
    /// The returned link itself (same target). A salvage drops the entry from the tree it
    /// writes back, so the copy-back removes this untracked copy (a link is never followed)
    /// and the result commit holds no link. Git evidence below still decides tracking.
    SameLink,
}

fn disposable(
    git: &Path,
    checkout: &Path,
    entries: &[TreeEntry],
    link: &str,
    held: Held,
) -> Result<()> {
    let mut named = entries.iter().filter(|entry| entry.path() == link);
    let (Some(TreeEntry::Symlink { target, .. }), None) = (named.next(), named.next()) else {
        bail!("conflicting entries for {link}");
    };
    let same_link =
        || std::fs::read_link(checkout.join(link)).is_ok_and(|t| t == Path::new(target));
    match std::fs::symlink_metadata(checkout.join(link)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(m) if held == Held::SameLink && m.file_type().is_symlink() && same_link() => {}
        Ok(_) => bail!("the source checkout holds {link}: it may be tracked"),
        Err(e) => return Err(e).context("read the source checkout"),
    }
    baseline_allows(git, checkout, link)?;
    let below = format!("{link}/");
    ensure!(
        !entries.iter().any(|e| e.path().starts_with(&below)),
        "the stopped tree holds entries below the {link} link"
    );
    ensure!(
        source_ignore(checkout)?.is_some_and(|rules| ignores(&rules, link)),
        "the source checkout's .gitignore does not ignore {link}"
    );
    let mut ignores_files = entries.iter().filter(|entry| entry.path() == ".gitignore");
    let bytes;
    let data = match ignores_files.next() {
        Some(TreeEntry::File { data, .. }) => data.as_slice(),
        Some(TreeEntry::SpoolFile { data, .. }) if data.len() <= IGNORE_FILE_BOUND => {
            bytes = std::io::read_to_string(data.reader()?)?.into_bytes();
            bytes.as_slice()
        }
        _ => bail!("the returned tree has no bounded regular .gitignore"),
    };
    ensure!(
        ignores_files.next().is_none()
            && data.len() as u64 <= IGNORE_FILE_BOUND
            && ignores(data, link),
        "the returned .gitignore does not establish {link} is disposable"
    );
    Ok(())
}

/// Filesystem absence alone is insufficient (deleted or sparse tracked paths). The node's
/// Git metadata is authoritative, including ignore intent before any partial copy-back.
fn baseline_allows(git: &Path, checkout: &Path, link: &str) -> Result<()> {
    let metadata = std::fs::symlink_metadata(checkout.join(".git"))?;
    ensure!(
        metadata.is_file() || metadata.is_dir(),
        "source Git metadata is not local"
    );
    let run = |args: &[&str]| {
        Command::new(git)
            .args(["-c", "core.fsmonitor=false", "--literal-pathspecs"])
            .arg("-C")
            .arg(checkout)
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("read source Git tracking evidence")
    };
    let head = run(&["ls-tree", "--name-only", "HEAD", "--", link])?;
    ensure!(
        head.status.success() && head.stdout.is_empty(),
        "source HEAD tracks {link}, or its tracking evidence is unavailable"
    );
    // Git treats a missing index as empty. That is not proof that a stopped attempt
    // never tracked this path, so require the actual index (also for linked worktrees).
    let index_path = run(&["rev-parse", "--git-path", "index"])?;
    ensure!(
        index_path.status.success(),
        "source index path is unavailable"
    );
    let index_path = std::str::from_utf8(&index_path.stdout)?.trim_end_matches('\n');
    ensure!(
        !index_path.is_empty() && std::fs::symlink_metadata(checkout.join(index_path))?.is_file(),
        "source index is unavailable"
    );
    let index = run(&["ls-files", "--cached", "--error-unmatch", "--", link])?;
    ensure!(
        index.status.code() == Some(1) && index.stdout.is_empty(),
        "source index tracks {link}, or its tracking evidence is unavailable"
    );
    let ignore = run(&["ls-tree", "HEAD", "--", ".gitignore"])?;
    ensure!(
        ignore.status.success()
            && (ignore.stdout.starts_with(b"100644 blob ")
                || ignore.stdout.starts_with(b"100755 blob ")),
        "source HEAD has no regular .gitignore"
    );
    let rules = run(&["show", "HEAD:.gitignore"])?;
    ensure!(
        rules.status.success()
            && rules.stdout.len() as u64 <= IGNORE_FILE_BOUND
            && ignores(&rules.stdout, link),
        "source HEAD's .gitignore does not ignore {link}"
    );
    Ok(())
}

/// The checkout's root `.gitignore`, a regular file read without following a link.
fn source_ignore(checkout: &Path) -> Result<Option<Vec<u8>>> {
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(checkout.join(".gitignore"));
    let file = match opened {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        opened => opened.context("open the source checkout's .gitignore")?,
    };
    ensure!(
        file.metadata()?.is_file(),
        "the source checkout's .gitignore is not a regular file"
    );
    let mut rules = Vec::new();
    file.take(IGNORE_FILE_BOUND + 1).read_to_end(&mut rules)?;
    ensure!(
        rules.len() as u64 <= IGNORE_FILE_BOUND,
        "the source checkout's .gitignore is too large"
    );
    Ok(Some(rules))
}

/// Whether the root ignore `rules` ignore the top-level `name`. Conservative: the last rule
/// that matches wins, as in Git, and a negation that might re-include `name` counts as one.
fn ignores(rules: &[u8], name: &str) -> bool {
    let Ok(text) = std::str::from_utf8(rules) else {
        return false;
    };
    let mut ignored = false;
    for line in text.lines() {
        let rule = line.trim_end_matches([' ', '\r']);
        if rule.is_empty() || rule.starts_with('#') {
            continue;
        }
        match rule.strip_prefix('!') {
            Some(negated) if matches(negated, name) != Some(false) => ignored = false,
            Some(_) => {}
            None => ignored |= matches(rule, name) == Some(true),
        }
    }
    ignored
}

/// Whether one ignore pattern matches the top-level `name`; `None` when this simple reading
/// cannot tell (a bracket or escape).
fn matches(pattern: &str, name: &str) -> Option<bool> {
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    let pattern = pattern.strip_prefix("**/").unwrap_or(pattern);
    let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
    if pattern.contains(['[', '\\']) {
        return None;
    }
    // A pattern with an inner slash names a deeper path, not this top-level entry.
    Some(!pattern.contains('/') && glob(pattern.as_bytes(), name.as_bytes()))
}

/// `*` and `?` matching within one path component.
fn glob(pattern: &[u8], name: &[u8]) -> bool {
    // matches[i] records whether the pattern consumed so far matches name[..i].
    let mut matched = vec![false; name.len() + 1];
    matched[0] = true;
    for &byte in pattern {
        if byte == b'*' {
            for i in 1..matched.len() {
                matched[i] |= matched[i - 1];
            }
        } else {
            for i in (1..matched.len()).rev() {
                matched[i] = matched[i - 1] && (byte == b'?' || byte == name[i - 1]);
            }
            matched[0] = false;
        }
    }
    matched[name.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{refusal_code, refused_path, sync_tree};

    const TARGET: &str = "/tmp/aq-dashboard-node_modules";

    fn test_git(checkout: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(checkout)
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn preserve_tracked_sources_during_repeated_copy_back() {
        let rules = b"node_modules/\n";
        let dir = checkout(rules);
        std::fs::write(dir.path().join("node_modules"), b"tracked").unwrap();
        test_git(dir.path(), &["add", "-f", "--", "node_modules"]);
        std::fs::remove_file(dir.path().join("node_modules")).unwrap();
        assert_eq!(refused(dir.path(), stopped(rules)), "node_modules");
        test_git(dir.path(), &["commit", "-q", "-m", "tracked install path"]);
        test_git(dir.path(), &["rm", "--cached", "--", "node_modules"]);
        assert_eq!(refused(dir.path(), stopped(rules)), "node_modules");
    }

    #[test]
    fn preserve_internal_links_and_refuse_ambiguous_archives() {
        let rules = b"node_modules/\n";
        let dir = checkout(rules);
        let internal = link("node_modules", "vendor");
        assert_eq!(
            salvage_tree(dir.path(), vec![internal.clone()], None).unwrap(),
            vec![internal]
        );
        for extra in [
            file("node_modules", b"source"),
            file(".gitignore", b"!node_modules"),
        ] {
            let mut entries = stopped(rules);
            entries.push(extra);
            assert_eq!(refused(dir.path(), entries), "node_modules");
        }
    }

    fn file(path: &str, data: &[u8]) -> TreeEntry {
        TreeEntry::File {
            path: path.into(),
            mode: 0o644,
            data: data.to_vec(),
        }
    }
    fn link(path: &str, target: &str) -> TreeEntry {
        TreeEntry::Symlink {
            path: path.into(),
            target: target.into(),
        }
    }
    /// A clean checkout of a project that ignores `node_modules/`.
    fn checkout(ignore: &[u8]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "--quiet"]);
        std::fs::write(dir.path().join(".gitignore"), ignore).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/app.js"), b"base\n").unwrap();
        // The archive's modes, so the host umask adds no change.
        for (path, mode) in [(".gitignore", 0o644), ("src", 0o755), ("src/app.js", 0o644)] {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(dir.path().join(path), mode).unwrap();
        }
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "--quiet", "-m", "base"]);
        dir
    }
    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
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
    fn stopped(ignore: &[u8]) -> Vec<TreeEntry> {
        vec![
            file(".gitignore", ignore),
            TreeEntry::Dir {
                path: "src".into(),
                mode: 0o755,
            },
            file("src/app.js", b"edited\n"),
            link("node_modules", TARGET),
        ]
    }
    fn refused(checkout: &Path, entries: Vec<TreeEntry>) -> String {
        let e = salvage_tree(checkout, entries, None).unwrap_err();
        assert_eq!(refusal_code(&e), Some("copy_back_refused"), "{e:#}");
        refused_path(&e).unwrap().to_owned()
    }

    #[test]
    fn stopped_output_links_require_matching_git_and_archive_evidence() {
        for name in ["dist", "playwright-report"] {
            assert_stopped_output_link_evidence(name);
        }
    }

    fn assert_stopped_output_link_evidence(name: &str) {
        let rules = format!("{name}/\n");
        let dir = checkout(rules.as_bytes());
        let external = tempfile::tempdir().unwrap();
        let sentinel = external.path().join("untouched");
        std::fs::write(&sentinel, b"outside").unwrap();
        let target = external.path().to_str().unwrap();
        let mut entries = stopped(rules.as_bytes());
        *entries.last_mut().unwrap() = link(name, target);
        std::os::unix::fs::symlink(target, dir.path().join(name)).unwrap();
        let kept = salvage_tree(dir.path(), entries.clone(), None).unwrap();
        assert_eq!(kept, entries[..3]);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"outside");

        let mut changed_rules = entries.clone();
        changed_rules[0] = file(".gitignore", format!("!{name}/\n").as_bytes());
        assert_eq!(refused(dir.path(), changed_rules), name);
        let mut with_child = entries.clone();
        with_child.push(file(&format!("{name}/source.js"), b"source"));
        assert_eq!(refused(dir.path(), with_child), name);
        git(dir.path(), &["add", "--force", "--", name]);
        assert_eq!(refused(dir.path(), entries), name);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"outside");
    }

    #[test]
    fn ordinary_return_checks_the_directory_only_rule_before_copying_source() {
        let rules = b"node_modules/\n";
        let dir = checkout(rules);
        let changed = sync_tree(dir.path(), &stopped(rules)).unwrap();
        assert_eq!(changed, ["src/app.js"]);
        assert!(std::fs::symlink_metadata(dir.path().join("node_modules")).is_err());
        let dir = checkout(rules);
        let refused = sync_tree(dir.path(), &stopped(b"!node_modules/\n")).unwrap_err();
        assert_eq!(refused_path(&refused), Some("node_modules"));
        assert_eq!(
            std::fs::read(dir.path().join("src/app.js")).unwrap(),
            b"base\n"
        );
    }

    /// The dashboard layout: an untracked, ignored `node_modules` link to an absolute target.
    /// The link is dropped (never followed) and the source edit is copied back.
    #[test]
    fn an_untracked_ignored_install_link_is_omitted_and_the_edit_copied_back() {
        for ignore in [
            &b"node_modules/\n"[..],
            b"dist\n/node_modules\n",
            b"# deps\r\nnode_modules\r\n",
            b"**/node_modules/\n!keep.txt\n",
            b"node_*/\n",
        ] {
            let dir = checkout(ignore);
            let entries = stopped(ignore);
            let (kept, omitted) =
                omit_install_links(Path::new("git"), dir.path(), entries.clone()).unwrap();
            assert_eq!(omitted, ["node_modules"]);
            assert_eq!(kept, entries[..3]);
            let kept = salvage_tree(dir.path(), entries, None).unwrap();
            let changed = sync_tree(dir.path(), &kept).unwrap();
            assert_eq!(changed, ["src/app.js"]);
            assert_eq!(
                std::fs::read(dir.path().join("src/app.js")).unwrap(),
                b"edited\n"
            );
            assert!(std::fs::symlink_metadata(dir.path().join("node_modules")).is_err());
            // A retry reads the same tree and changes nothing more.
            assert!(salvage_tree(dir.path(), stopped(ignore), None).is_ok());
        }
    }

    /// Ambiguous intent or ownership refuses the whole copy-back before any write and names
    /// the path; the checkout is left as it was.
    #[test]
    fn ambiguous_install_links_are_refused_with_their_path() {
        let ignore = b"node_modules/\n";
        let cases: Vec<(&[u8], Vec<TreeEntry>)> = vec![
            // Not ignored by the source checkout.
            (b"dist/\n", stopped(ignore)),
            // Re-included after the ignore rule.
            (b"node_modules/\n!node_modules\n", stopped(ignore)),
            (b"node_modules/\n!*\n", stopped(ignore)),
            // Ignored only through a pattern this check cannot read.
            (b"[n]ode_modules/\n", stopped(ignore)),
            // Git does not trim a literal tab from an ignore pattern.
            (b"node_modules\t\n", stopped(ignore)),
            // The agent dropped the rule from the returned .gitignore, or the file itself.
            (ignore, stopped(b"dist/\n")),
            (ignore, stopped(ignore).split_off(1)),
            // Entries below the link.
            (
                ignore,
                [stopped(ignore), vec![file("node_modules/x.js", b"x")]].concat(),
            ),
            (
                ignore,
                [stopped(ignore), vec![link("node_modules", TARGET)]].concat(),
            ),
            (
                ignore,
                [stopped(ignore), vec![file("node_modules", b"source")]].concat(),
            ),
            (
                ignore,
                [
                    stopped(ignore),
                    vec![TreeEntry::Dir {
                        path: "node_modules".into(),
                        mode: 0o755,
                    }],
                ]
                .concat(),
            ),
            (
                ignore,
                [stopped(ignore), vec![file(".gitignore", b"dist/\n")]].concat(),
            ),
        ];
        for (base, entries) in cases {
            let dir = checkout(base);
            assert_eq!(refused(dir.path(), entries), "node_modules");
            assert_eq!(
                std::fs::read(dir.path().join("src/app.js")).unwrap(),
                b"base\n"
            );
        }
        // No .gitignore, or one that is a link, in the source checkout.
        let dir = checkout(ignore);
        std::fs::remove_file(dir.path().join(".gitignore")).unwrap();
        assert_eq!(refused(dir.path(), stopped(ignore)), "node_modules");
        std::os::unix::fs::symlink("src/app.js", dir.path().join(".gitignore")).unwrap();
        assert_eq!(refused(dir.path(), stopped(ignore)), "node_modules");
        // A previous partial copy-back cannot manufacture baseline ignore intent.
        let dir = checkout(b"dist/\n");
        std::fs::write(dir.path().join(".gitignore"), ignore).unwrap();
        assert_eq!(refused(dir.path(), stopped(ignore)), "node_modules");
    }

    /// A path the source checkout holds may be tracked: dropping the link would delete it
    /// from the result, so it is refused. A tracked file or directory stays untouched.
    #[test]
    fn a_tracked_path_is_never_dropped() {
        let ignore = b"node_modules/\n";
        for tracked in [true, false] {
            let dir = checkout(ignore);
            let path = dir.path().join("node_modules");
            if tracked {
                std::fs::write(&path, b"tracked\n").unwrap();
            } else {
                std::fs::create_dir(&path).unwrap();
            }
            assert_eq!(refused(dir.path(), stopped(ignore)), "node_modules");
            assert_eq!(std::fs::symlink_metadata(&path).unwrap().is_file(), tracked);
        }
    }

    /// AQ a3e62332: the node checkout already holds the same untracked `node_modules` link
    /// the stopped tree returns. Git (HEAD, index) proves it untracked, so a salvage drops the
    /// link and its copy-back removes the checkout's copy (never following it). A different
    /// link, a tracked one, or an ordinary return (which keeps the checkout's own omitted
    /// paths, and would commit them) is still refused before any write.
    #[test]
    fn a_salvage_replaces_the_checkouts_own_untracked_install_link() {
        let rules = b"node_modules/\n";
        let dir = checkout(rules);
        let held = dir.path().join("node_modules");
        std::os::unix::fs::symlink(TARGET, &held).unwrap();
        let kept = salvage_tree(dir.path(), stopped(rules), None).unwrap();
        assert_eq!(kept, stopped(rules)[..3]);
        let changed = sync_tree(dir.path(), &kept).unwrap();
        assert_eq!(changed, ["node_modules", "src/app.js"]);
        assert!(std::fs::symlink_metadata(&held).is_err());
        let status = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(status.stdout).unwrap(), " M src/app.js\n");

        let dir = checkout(rules);
        std::os::unix::fs::symlink("/elsewhere", dir.path().join("node_modules")).unwrap();
        assert_eq!(refused(dir.path(), stopped(rules)), "node_modules");
        let refused_return = sync_tree(dir.path(), &stopped(rules)).unwrap_err();
        assert_eq!(refused_path(&refused_return), Some("node_modules"));

        let dir = checkout(rules);
        std::os::unix::fs::symlink(TARGET, dir.path().join("node_modules")).unwrap();
        let ordinary = sync_tree(dir.path(), &stopped(rules)).unwrap_err();
        assert_eq!(refused_path(&ordinary), Some("node_modules"));
        test_git(dir.path(), &["add", "-f", "--", "node_modules"]);
        assert_eq!(refused(dir.path(), stopped(rules)), "node_modules");
        test_git(dir.path(), &["commit", "-q", "-m", "tracked link"]);
        assert_eq!(refused(dir.path(), stopped(rules)), "node_modules");
        assert_eq!(
            std::fs::read(dir.path().join("src/app.js")).unwrap(),
            b"base\n"
        );
    }

    #[test]
    fn absent_tracked_paths_and_missing_git_evidence_are_refused() {
        let ignore = b"node_modules/\n";
        for path in ["node_modules", "node_modules/package/index.js"] {
            // A staged addition, a deleted tracked path and a staged deletion all remain
            // source changes; none can be mistaken for a disposable install artifact.
            for state in ["added", "deleted", "staged deletion"] {
                let dir = checkout(ignore);
                let tracked = dir.path().join(path);
                std::fs::create_dir_all(tracked.parent().unwrap()).unwrap();
                std::fs::write(&tracked, b"source\n").unwrap();
                git(dir.path(), &["add", "--force", path]);
                if state != "added" {
                    git(
                        dir.path(),
                        &["commit", "--quiet", "-m", "tracked dependency"],
                    );
                }
                if state == "staged deletion" {
                    git(dir.path(), &["rm", "--quiet", path]);
                } else {
                    std::fs::remove_file(&tracked).unwrap();
                }
                if dir.path().join("node_modules").is_dir() {
                    std::fs::remove_dir_all(dir.path().join("node_modules")).unwrap();
                }
                let index = std::fs::read(dir.path().join(".git/index")).unwrap();
                assert_eq!(
                    refused(dir.path(), stopped(ignore)),
                    "node_modules",
                    "{path}: {state}"
                );
                assert_eq!(std::fs::read(dir.path().join(".git/index")).unwrap(), index);
                assert_eq!(
                    std::fs::read(dir.path().join("src/app.js")).unwrap(),
                    b"base\n"
                );
            }
        }
        let dir = checkout(ignore);
        std::fs::write(dir.path().join(".git/index"), b"invalid index").unwrap();
        assert_eq!(refused(dir.path(), stopped(ignore)), "node_modules");
        std::fs::remove_file(dir.path().join(".git/index")).unwrap();
        assert_eq!(refused(dir.path(), stopped(ignore)), "node_modules");
        std::fs::remove_dir_all(dir.path().join(".git")).unwrap();
        assert_eq!(refused(dir.path(), stopped(ignore)), "node_modules");
    }

    /// Only a top-level install link is considered; a real install directory and every other
    /// link keep the copy-back's generic checks, which still refuse an escaping link by path.
    #[test]
    fn other_entries_keep_the_generic_checks() {
        let ignore = b"node_modules/\n";
        let dir = checkout(ignore);
        let directory = vec![
            file(".gitignore", ignore),
            TreeEntry::Dir {
                path: "node_modules".into(),
                mode: 0o755,
            },
            file("node_modules/x.js", b"x"),
        ];
        let (kept, omitted) =
            omit_install_links(Path::new("git"), dir.path(), directory.clone()).unwrap();
        assert!(omitted.is_empty() && kept == directory);
        // A nested install link this module keeps is left out by the generic checks: the
        // checkout's directory-only rule ignores it (AQ 341735b1).
        let nested = vec![link("web/node_modules", TARGET)];
        assert_eq!(
            salvage_tree(dir.path(), nested.clone(), None).unwrap(),
            nested
        );
        for (entries, path) in [
            (vec![link("vendor", "/etc")], "vendor"),
            (vec![link("d", "sub"), file("d/x.txt", b"x")], "d/x.txt"),
            (vec![file("../escape.txt", b"x")], "../escape.txt"),
        ] {
            assert_eq!(refused(dir.path(), entries), path);
        }
    }

    #[test]
    fn ignore_rules_are_read_conservatively() {
        assert!(ignores(b"node_modules", "node_modules"));
        assert!(ignores(b"!node_modules\nnode_modules/", "node_modules"));
        assert!(!ignores(b"node_modules/x", "node_modules"));
        assert!(!ignores(b"node_modules\n!/node_modules/", "node_modules"));
        assert!(!ignores(b"node_modules\n!n?de*", "node_modules"));
        assert!(ignores(b"node_modules\n!src/*", "node_modules"));
        assert!(!ignores(b"\xff\nnode_modules", "node_modules"));
        assert!(!ignores(b"node_modules\\ ", "node_modules"));
        assert!(!ignores(b"node_modules\t\n", "node_modules"));
    }
}
