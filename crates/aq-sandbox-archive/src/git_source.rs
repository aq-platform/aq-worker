//! An offline, attempt-private Git source. Never mount the node's repository.
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub const TARGET: &str = "/aq/git-source";
pub const NOTE: &str = "\nThis attempt has an offline, read-only Git source at /aq/git-source. Its only refs are refs/heads/head (the exact attempt start) and refs/heads/base (the frozen grant base), with their complete ancestry. Use `git -c safe.directory=/aq/git-source --git-dir=/aq/git-source diff base head` or use `git -c safe.directory=/aq/git-source clone --no-local /aq/git-source /tmp/verifier` for a verifier checkout. It has no remote, credentials or push authority. It is outside /aq/work and is discarded with the attempt.\n";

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

/// Build only the objects reachable from the two full commit IDs. No refs,
/// alternates, hooks, remotes or configuration are copied from the node.
/// Read at most the remaining copy budget plus one byte before killing an
/// oversized pack producer; neither a full pack nor its output is unbounded.
fn entries(
    repository: &Path,
    head: &str,
    base: &str,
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
        ("refs/heads/head", format!("{head}\n")),
        ("refs/heads/base", format!("{base}\n")),
    ] {
        entries.push(TreeEntry::File {
            path: path.into(),
            mode: 0o444,
            data: content.into_bytes(),
        });
    }
    let remaining = crate::projects::after_tree(limit, &entries)?;
    for pin in [head, base] {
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
    }
    let mut child = git(repository)
        .args(["pack-objects", "--stdout", "--revs"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start pinned Git pack")?;
    let result = (|| -> Result<Vec<u8>> {
        writeln!(
            child.stdin.take().context("Git pack stdin")?,
            "{head}\n{base}"
        )?;
        let mut pack = Vec::new();
        child
            .stdout
            .take()
            .context("Git pack stdout")?
            .take(remaining.saturating_add(1))
            .read_to_end(&mut pack)?;
        ensure!(
            pack.len() as u64 <= remaining,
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
    entries.push(TreeEntry::File {
        path: "objects/pack/source.pack".into(),
        mode: 0o444,
        data: pack,
    });
    Ok(entries)
}

/// Stage beneath the driver's private directory, which its launch owner removes.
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
    let entries = entries(&tree.repository, &tree.start, &tree.grant.base, limit)?;
    let snapshot = private.join("git-source");
    std::fs::create_dir(&snapshot)?;
    for dir in ["refs", "refs/heads", "objects", "objects/pack"] {
        std::fs::create_dir(snapshot.join(dir))?;
    }
    for entry in entries {
        if let crate::tar::TreeEntry::File { path, data, .. } = entry {
            std::fs::write(snapshot.join(path), data)?;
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
    let entries = crate::workspace::collect_tree(&snapshot, limit)?;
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
        let error = entries(&repository, &head, &base, 200).unwrap_err();
        assert!(error.to_string().contains("copy bound"), "{error:#}");
        assert!(entries(&repository, "HEAD", &base, 1 << 20).is_err());
        assert!(entries(&repository, &"0".repeat(40), &base, 1 << 20).is_err());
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
