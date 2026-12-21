//! An offline, attempt-private Git source. Never mount the node's repository.
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub const TARGET: &str = "/aq/git-source";
pub const NOTE: &str = "\nThis attempt has an offline, read-only Git source at /aq/git-source. The head ref is the original task commit and base is the frozen grant base. Run `git -c safe.directory=/aq/git-source --git-dir=/aq/git-source branch` to see optional refs. requested/... refs are explicitly authorized or fetched branches. main is current main as AQ last fetched it; until a fetch it is the revision supplied at /aq/main. prepared is the task commit after AQ merged main and can contain unresolved conflict markers. Verify ancestry with `git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared` when both exist. Use `git -c safe.directory=/aq/git-source --git-dir=/aq/git-source diff base head` or use `git -c safe.directory=/aq/git-source clone --no-local /aq/git-source /tmp/verifier` for a verifier checkout. It has no remote, credentials or push authority. It is outside /aq/work and is discarded with the attempt.\n";

fn git(repository: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("--git-dir")
        .arg(repository);
    command
}

/// Build only the objects reachable from trusted attempt pins. No refs,
/// alternates, hooks, remotes or configuration are copied from the node.
/// Read at most the remaining copy budget plus one byte before killing an
/// oversized pack producer; neither a full pack nor its output is unbounded.
fn entries(
    repository: &Path,
    head: &str,
    base: &str,
    main: Option<&str>,
    prepared: Option<&str>,
    branches: &std::collections::BTreeMap<String, aq_node_git::BranchPin>,
    limit: u64,
) -> Result<Vec<crate::tar::TreeEntry>> {
    use crate::tar::TreeEntry;
    let mut entries = Vec::new();
    for (path, content) in [
        // Even a local receive-pack run by the staging owner cannot update refs.
        (
            "config",
            "[core]\n\tbare = true\n[receive]\n\thideRefs = refs/\n".to_owned(),
        ),
        ("HEAD", "ref: refs/heads/head\n".to_owned()),
    ] {
        entries.push(TreeEntry::File {
            path: path.into(),
            mode: 0o444,
            data: content.into_bytes(),
        });
    }
    let mut revisions = String::new();
    for (name, pin) in [
        ("head", Some(head)),
        ("base", Some(base)),
        ("main", main),
        ("prepared", prepared),
    ]
    .into_iter()
    .chain(
        branches
            .iter()
            .map(|(name, pin)| (name.as_str(), Some(pin.head.as_str()))),
    ) {
        let Some(pin) = pin else { continue };
        ensure!(
            pin.len() == 40 && pin.bytes().all(|b| b.is_ascii_hexdigit()),
            "Git source requires full commit IDs"
        );
        let output = git(repository)
            .args(["rev-parse", "--verify", &format!("{pin}^{{commit}}")])
            .output()?;
        ensure!(
            output.status.success() && output.stdout == format!("{pin}\n").as_bytes(),
            "Git source pin is not the exact commit"
        );
        let line = format!("{pin}\n");
        revisions.push_str(&line);
        entries.push(TreeEntry::File {
            path: format!("refs/heads/{name}"),
            mode: 0o444,
            data: line.into_bytes(),
        });
    }
    let remaining = crate::projects::after_tree(limit, &entries)?;
    let mut child = git(repository)
        .args(["pack-objects", "--stdout", "--revs"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start pinned Git pack")?;
    let result = (|| -> Result<crate::tar::spool::Spool> {
        child
            .stdin
            .take()
            .context("Git pack stdin")?
            .write_all(revisions.as_bytes())?;
        let pack = crate::tar::spool::Spool::capture(
            child
                .stdout
                .take()
                .context("Git pack stdout")?
                .take(remaining.saturating_add(1)),
        )?;
        ensure!(
            pack.len() <= remaining,
            "Git source exceeds the sandbox copy bound"
        );
        Ok(pack)
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let pack = result?;
    ensure!(status.success(), "pinned Git pack failed");
    entries.push(TreeEntry::SpoolFile {
        path: "objects/pack/source.pack".into(),
        mode: 0o444,
        data: pack,
    });
    Ok(entries)
}

/// Stage with the attempt's read-only snapshots for ordinary workspace cleanup.
/// A requested source that cannot fit refuses launch; it is never silently widened
/// to a shared repository or omitted. Returns the bytes left for source trees.
pub(crate) fn stage(
    primary: &Path,
    attempt: uuid::Uuid,
    private: &Path,
    limit: u64,
) -> Result<(PathBuf, u64)> {
    let tree = aq_node_git::NodeGit::open(primary)?;
    ensure!(tree.attempt == attempt, "Git source attempt differs");
    let entries = entries(
        &tree.repository,
        &tree.start,
        &tree.grant.base,
        tree.main.as_deref(),
        tree.prepared.as_deref(),
        &tree.grant.branches,
        limit,
    )?;
    std::fs::create_dir_all(private)?;
    let snapshot = private.join("git-source");
    std::fs::create_dir(&snapshot)?;
    for dir in ["refs", "refs/heads", "objects", "objects/pack"] {
        std::fs::create_dir(snapshot.join(dir))?;
    }
    for entry in entries {
        let target = snapshot.join(entry.path());
        std::fs::create_dir_all(target.parent().context("Git ref directory")?)?;
        match entry {
            crate::tar::TreeEntry::File { data, .. } => std::fs::write(target, data)?,
            crate::tar::TreeEntry::SpoolFile { data, .. } => {
                std::io::copy(&mut data.reader()?, &mut std::fs::File::create(target)?)?;
            }
            _ => anyhow::bail!("unexpected Git source entry"),
        }
    }
    // index-pack reads the self-contained pack; it must not consult node objects.
    let output = git(&snapshot)
        .args(["index-pack", "objects/pack/source.pack"])
        .current_dir(&snapshot)
        .output()?;
    ensure!(output.status.success(), "index pinned Git pack failed");
    ensure!(
        git(&snapshot)
            .args(["fsck", "--connectivity-only", "--no-reflogs"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success(),
        "pinned Git source is missing required history"
    );
    // The index also counts against the bound, including before a daemon mount.
    let entries = crate::workspace::collect_streamed(&snapshot)?;
    let remaining = crate::projects::after_tree(limit, &entries)?;
    for entry in &entries {
        let mode = if matches!(entry, crate::tar::TreeEntry::Dir { .. }) {
            0o755
        } else {
            0o444
        };
        std::fs::set_permissions(
            snapshot.join(entry.path()),
            std::fs::Permissions::from_mode(mode),
        )?;
    }
    // The driver may run with umask 077; the sandbox's separate runner UID
    // must be able to traverse the bind root. The bind itself is read-only.
    std::fs::set_permissions(&snapshot, std::fs::Permissions::from_mode(0o755))?;
    Ok((snapshot, remaining))
}

/// Adds a commit the agent had the node fetch (aq-node-git `fetch_ref`) to the
/// attempt's staged source as `refs/heads/<alias>`: a pack of the objects it
/// lacks, then the ref. The sandbox's read-only bind of the directory sees both.
// shortcut: the added pack is not charged against the sandbox copy bound; charge it if fetches grow large.
pub fn refresh(primary: &Path, alias: &str, commit: &str) -> Result<()> {
    let refused = |why: &str| anyhow::Error::from(aq_node_git::FetchRefused(why.into()));
    let tree = aq_node_git::NodeGit::open(primary)?;
    let snapshot = primary.with_extension("snapshots").join("git-source");
    if !snapshot.join("HEAD").is_file() {
        return Err(refused("this attempt has no /aq/git-source"));
    }
    ensure!(
        commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "Git source requires full commit IDs"
    );
    let present = git(&snapshot)
        .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
        .stderr(Stdio::null())
        .status()?
        .success();
    if !present {
        let have = git(&snapshot)
            .args(["for-each-ref", "--format=^%(objectname)"])
            .output()?;
        ensure!(have.status.success(), "read Git source refs");
        let revisions = format!("{commit}\n{}", String::from_utf8(have.stdout)?);
        let name = format!("objects/pack/fetch-{}", uuid::Uuid::new_v4());
        let pack = std::fs::File::create(snapshot.join(format!("{name}.pack")))?;
        let mut child = git(&tree.repository)
            .args(["pack-objects", "--stdout", "--revs"])
            .stdin(Stdio::piped())
            .stdout(pack)
            .stderr(Stdio::null())
            .spawn()
            .context("start fetched Git pack")?;
        let written =
            (child.stdin.take().context("Git pack stdin")?).write_all(revisions.as_bytes());
        ensure!(
            child.wait()?.success() && written.is_ok(),
            "fetched Git pack failed"
        );
        let indexed = git(&snapshot)
            .args(["index-pack", &format!("{name}.pack")])
            .current_dir(&snapshot)
            .stdout(Stdio::null())
            .status()?;
        ensure!(indexed.success(), "index fetched Git pack failed");
        let stem = name.trim_start_matches("objects/pack/");
        for entry in std::fs::read_dir(snapshot.join("objects/pack"))? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(stem) {
                std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o444))?;
            }
        }
    }
    // The driver may run with umask 077: new directories must stay traversable.
    let heads = snapshot.join("refs/heads");
    let reference = heads.join(alias);
    let mut dir = heads.clone();
    for part in Path::new(alias)
        .parent()
        .into_iter()
        .flat_map(Path::components)
    {
        dir.push(part);
        if !dir.is_dir() {
            std::fs::create_dir(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    let temporary = snapshot.join(format!("fetch-{}.ref", uuid::Uuid::new_v4()));
    std::fs::write(&temporary, format!("{commit}\n"))?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o444))?;
    std::fs::rename(&temporary, &reference)?;
    let resolved = git(&snapshot)
        .args(["rev-parse", "--verify", &format!("{alias}^{{commit}}")])
        .output()?;
    ensure!(
        resolved.status.success() && resolved.stdout == format!("{commit}\n").as_bytes(),
        "fetched Git source ref is not the exact commit"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(root: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn fixture(root: &Path) -> (PathBuf, String, String, String) {
        let primary = root.join("work");
        std::fs::create_dir(&primary).unwrap();
        run(&primary, &["init", "--template=", "--initial-branch=main"]);
        std::fs::write(primary.join("file"), "base\n").unwrap();
        run(&primary, &["add", "file"]);
        run(&primary, &["commit", "-m", "base"]);
        let base = run(&primary, &["rev-parse", "HEAD"]);
        std::fs::write(primary.join("file"), "head\n").unwrap();
        run(&primary, &["commit", "-am", "head"]);
        let head = run(&primary, &["rev-parse", "HEAD"]);
        // A node's shared object store can contain unrelated refs and objects.
        run(&primary, &["checkout", "--orphan", "unrelated"]);
        std::fs::write(primary.join("file"), "private unrelated source\n").unwrap();
        run(&primary, &["add", "file"]);
        run(&primary, &["commit", "-m", "unrelated"]);
        let hidden = run(&primary, &["rev-parse", "HEAD"]);
        run(&primary, &["tag", "not-granted"]);
        run(
            &primary,
            &[
                "remote",
                "add",
                "central",
                "https://example.invalid/node-only",
            ],
        );
        let record = serde_json::json!({
            "attempt": uuid::Uuid::from_u128(3), "repository": primary.join(".git"),
            "path": primary, "grant": {
                "endpoint": format!("/v1/git/{}", uuid::Uuid::from_u128(7)),
                "repository_id": uuid::Uuid::from_u128(7), "base": base,
                "task_ref": "refs/heads/aq/fixture", "lease": head, "update_from_main": false
            }, "start": head, "synced": "Fetched"
        });
        std::fs::write(
            primary.with_extension("grant.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        (primary, head, base, hidden)
    }

    #[test]
    fn source_uses_the_prepared_merge_and_pinned_main_even_after_the_cache_moves() {
        let dir = tempfile::tempdir().unwrap();
        let (primary, head, base, hidden) = fixture(dir.path());
        run(&primary, &["checkout", "--detach", &base]);
        std::fs::write(primary.join("upstream"), "default branch\n").unwrap();
        run(&primary, &["add", "upstream"]);
        run(&primary, &["commit", "-m", "upstream"]);
        let main = run(&primary, &["rev-parse", "HEAD"]);
        run(&primary, &["checkout", "--detach", &head]);
        run(&primary, &["merge", "--no-ff", "-m", "integrate", &main]);
        let prepared = run(&primary, &["rev-parse", "HEAD"]);
        let record = primary.with_extension("grant.json");
        let mut tree = aq_node_git::NodeGit::open(&primary).unwrap();
        tree.grant.update_from_main = true;
        tree.main = Some(main.clone());
        tree.prepared = Some(prepared.clone());
        std::fs::write(record, serde_json::to_vec(&tree).unwrap()).unwrap();
        run(&primary, &["update-ref", "refs/heads/main", &hidden]);
        run(&primary, &["checkout", "--detach", &hidden]);

        let (source, _) = stage(&primary, tree.attempt, dir.path(), 1 << 20).unwrap();
        for (name, pin) in [
            ("base", &base),
            ("head", &head),
            ("prepared", &prepared),
            ("main", &main),
        ] {
            assert_eq!(&run(&source, &["rev-parse", name]), pin);
        }
        assert_eq!(
            run(&source, &["show", "-s", "--format=%P", "prepared"]),
            format!("{head} {main}")
        );
        run(
            &source,
            &["merge-base", "--is-ancestor", "main", "prepared"],
        );
        assert!(
            !git(&source)
                .args(["cat-file", "-e", &hidden])
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    /// A fetched main and a fetched task branch reach the staged source in
    /// place (the sandbox's bind of the directory sees them), with only the
    /// objects it lacked; a repeat fetch adds no pack.
    #[test]
    fn a_fetched_branch_is_added_to_the_staged_source_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (primary, head, base, _) = fixture(dir.path());
        assert!(
            refresh(&primary, "main", &head).is_err(),
            "nothing staged yet"
        );
        let tree = aq_node_git::NodeGit::open(&primary).unwrap();
        let private = primary.with_extension("snapshots");
        let (source, _) = stage(&primary, tree.attempt, &private, 1 << 20).unwrap();
        run(&primary, &["checkout", "--detach", &head]);
        std::fs::write(primary.join("later"), "main moved\n").unwrap();
        run(&primary, &["add", "later"]);
        run(&primary, &["commit", "-m", "later main"]);
        let main = run(&primary, &["rev-parse", "HEAD"]);
        std::fs::write(primary.join("sibling"), "another task\n").unwrap();
        run(&primary, &["add", "sibling"]);
        run(&primary, &["commit", "-m", "sibling"]);
        let sibling = run(&primary, &["rev-parse", "HEAD"]);

        refresh(&primary, "main", &main).unwrap();
        refresh(&primary, "requested/aq/sibling", &sibling).unwrap();
        assert_eq!(run(&source, &["rev-parse", "main"]), main);
        assert_eq!(
            run(&source, &["rev-parse", "requested/aq/sibling"]),
            sibling
        );
        assert_eq!(run(&source, &["rev-parse", "base"]), base);
        assert_eq!(
            run(&source, &["show", "requested/aq/sibling:sibling"]),
            "another task"
        );
        run(&source, &["fsck", "--connectivity-only", "--no-reflogs"]);
        let packs = || {
            std::fs::read_dir(source.join("objects/pack"))
                .unwrap()
                .count()
        };
        let before = packs();
        refresh(&primary, "main", &main).unwrap();
        assert_eq!(packs(), before, "a commit the source has adds no pack");
        for path in [
            source.join("refs/heads/requested"),
            source.join("refs/heads/requested/aq"),
        ] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let mode = std::fs::metadata(source.join("refs/heads/main"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444);
    }

    #[test]
    fn git_history_uses_the_mapped_attempt_state() {
        use crate::{docker_engine::WorkspaceBindPaths, projects::ReadOnlySources};
        let dir = tempfile::tempdir().unwrap();
        let (primary, head, _, _) = fixture(dir.path());
        let tree = aq_node_git::NodeGit::open(&primary).unwrap();
        let mapping = WorkspaceBindPaths {
            worker_root: dir.path().to_owned(),
            daemon_root: "/daemon".into(),
        };
        let mut sources = ReadOnlySources::default();
        let left = sources
            .stage(&primary, 1 << 20, Some(&mapping), Some(tree.attempt))
            .unwrap();
        assert!(left < u64::MAX);
        let mounts: Vec<_> = sources.mounts().collect();
        assert_eq!(
            mounts,
            [crate::docker_engine::bind(
                "/daemon/work.snapshots/git-source",
                TARGET,
                true
            )]
        );
        let source = primary.with_extension("snapshots").join("git-source");
        assert_eq!(run(&source, &["rev-parse", "head"]), head);
        assert!(!primary.join("git-source").exists());
    }

    #[test]
    fn optional_history_does_not_displace_task_files() {
        use crate::{docker_engine::WorkspaceBindPaths, projects::ReadOnlySources};
        let dir = tempfile::tempdir().unwrap();
        let (primary, _, _, _) = fixture(dir.path());
        let mut tree = aq_node_git::NodeGit::open(&primary).unwrap();
        let mapping = WorkspaceBindPaths {
            worker_root: dir.path().to_owned(),
            daemon_root: dir.path().to_owned(),
        };
        let mut sources = ReadOnlySources::default();
        tree.grant.optional_history = true;
        std::fs::write(
            primary.with_extension("grant.json"),
            serde_json::to_vec(&tree).unwrap(),
        )
        .unwrap();
        let left = sources
            .stage(&primary, 100, Some(&mapping), Some(tree.attempt))
            .unwrap();
        assert!(
            left > 100,
            "legacy workspace ceiling no longer displaces optional history"
        );
        assert!(sources.has_history());
        crate::projects::LaunchTrees::collect(&primary, 1).unwrap();
    }

    #[test]
    fn requested_branch_is_pinned_and_cannot_escape_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (primary, _, _, other) = fixture(dir.path());
        let mut tree = aq_node_git::NodeGit::open(&primary).unwrap();
        let pin = aq_node_git::BranchPin {
            head: other.clone(),
            retention_handle: uuid::Uuid::new_v4(),
        };
        let record = primary.with_extension("grant.json");
        for alias in [
            "main",
            "requested/../outside",
            "requested/.git/config",
            "requested/bad.lock",
            "requested/*",
        ] {
            tree.grant.branches = [(alias.into(), pin.clone())].into();
            std::fs::write(&record, serde_json::to_vec(&tree).unwrap()).unwrap();
            assert!(stage(&primary, tree.attempt, dir.path(), 1 << 20).is_err());
        }
        tree.grant.branches = [("requested/release/a".into(), pin)].into();
        std::fs::write(&record, serde_json::to_vec(&tree).unwrap()).unwrap();
        let (source, _) = stage(&primary, tree.attempt, dir.path(), 1 << 20).unwrap();
        assert_eq!(run(&source, &["rev-parse", "requested/release/a"]), other);
        assert!(!run(&source, &["for-each-ref", "--format=%(refname)"]).contains("unrelated"));
    }

    #[test]
    fn source_pins_exact_refs_and_history_without_node_authority_or_unreachable_objects() {
        let dir = tempfile::tempdir().unwrap();
        let (primary, head, base, hidden) = fixture(dir.path());
        let (source, left) =
            stage(&primary, uuid::Uuid::from_u128(3), dir.path(), 1 << 20).unwrap();
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(run(&source, &["rev-parse", "head"]), head);
        assert_eq!(run(&source, &["rev-parse", "base"]), base);
        let refs = run(&source, &["for-each-ref", "--format=%(refname)"]);
        assert_eq!(refs, "refs/heads/base\nrefs/heads/head");
        assert_eq!(run(&source, &["rev-list", "--count", "head"]), "2");
        assert_eq!(
            run(&source, &["diff", "base", "head", "--stat"]),
            "file | 2 +-\n 1 file changed, 1 insertion(+), 1 deletion(-)"
        );
        assert!(run(&source, &["remote"]).is_empty());
        assert!(!source.join("objects/info/alternates").exists());
        assert!(!source.join("hooks").exists());
        assert!(
            !git(&source)
                .args(["cat-file", "-e", &hidden])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            !git(&source)
                .args(["push"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let entries = crate::workspace::collect_tree(&source, 1 << 20).unwrap();
        assert_eq!(
            left,
            crate::projects::after_tree(1 << 20, &entries).unwrap()
        );
        assert!(left < (1 << 20) - 200);
        assert!(
            crate::workspace::collect_tree(&primary, 1 << 20)
                .unwrap()
                .iter()
                .all(|e| !e.path().starts_with(".git"))
        );
    }

    #[test]
    fn verifier_can_clone_the_pins_but_cannot_push_into_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let (primary, head, base, _) = fixture(dir.path());
        let (source, _) = stage(&primary, uuid::Uuid::from_u128(3), dir.path(), 1 << 20).unwrap();
        run(
            dir.path(),
            &["clone", "--no-local", "git-source", "verifier"],
        );
        let checkout = dir.path().join("verifier");
        assert_eq!(run(&checkout, &["rev-parse", "HEAD"]), head);
        assert_eq!(run(&checkout, &["rev-parse", "origin/base"]), base);
        assert!(!checkout.join(".git/objects/info/alternates").exists());
        let push = Command::new("git")
            .current_dir(&checkout)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .args(["push", "origin", "HEAD:refs/heads/write-probe"])
            .output()
            .unwrap();
        assert!(!push.status.success());
        let stderr = String::from_utf8_lossy(&push.stderr);
        assert!(stderr.contains("deny updating a hidden ref"), "{stderr}");
        assert_eq!(
            run(&source, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/base\nrefs/heads/head"
        );
    }

    #[test]
    fn source_refuses_oversize_symbolic_missing_and_wrong_attempt_pins() {
        let dir = tempfile::tempdir().unwrap();
        let (primary, head, base, _) = fixture(dir.path());
        let repository = primary.join(".git");
        let error = entries(
            &repository,
            &head,
            &base,
            None,
            None,
            &Default::default(),
            200,
        )
        .unwrap_err();
        assert!(error.to_string().contains("copy bound"), "{error:#}");
        assert!(
            entries(
                &repository,
                "HEAD",
                &base,
                None,
                None,
                &Default::default(),
                1 << 20
            )
            .is_err()
        );
        assert!(
            entries(
                &repository,
                &"0".repeat(40),
                &base,
                None,
                None,
                &Default::default(),
                1 << 20
            )
            .is_err()
        );
        assert!(stage(&primary, uuid::Uuid::from_u128(4), dir.path(), 1 << 20).is_err());
        assert!(!dir.path().join("git-source").exists());
        let (source, _) = stage(&primary, uuid::Uuid::from_u128(3), dir.path(), 1 << 20).unwrap();
        let bytes = (1 << 20)
            - crate::projects::after_tree(
                1 << 20,
                &crate::workspace::collect_tree(&source, 1 << 20).unwrap(),
            )
            .unwrap();
        let another = tempfile::tempdir().unwrap();
        assert!(
            stage(
                &primary,
                uuid::Uuid::from_u128(3),
                another.path(),
                bytes - 1
            )
            .is_err()
        );
    }

    #[test]
    fn source_refuses_history_cut_off_by_a_shallow_node_repository() {
        let dir = tempfile::tempdir().unwrap();
        let (primary, head, _, _) = fixture(dir.path());
        let record = primary.with_extension("grant.json");
        let mut tree: aq_node_git::Worktree =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        tree.grant.base = head.clone();
        std::fs::write(&record, serde_json::to_vec(&tree).unwrap()).unwrap();
        std::fs::write(primary.join(".git/shallow"), format!("{head}\n")).unwrap();
        let error = stage(&primary, uuid::Uuid::from_u128(3), dir.path(), 1 << 20).unwrap_err();
        assert!(
            error.to_string().contains("missing required history"),
            "{error:#}"
        );
    }
}
