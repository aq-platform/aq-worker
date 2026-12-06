//! Intermediate history in an aq-git allocated workspace. aq-git still owns
//! the allocation and the stopped checkpoint that makes its objects exportable.
use super::*;
use std::io::{Seek as _, Write as _};

const RECORDED: &str = "refs/aq/recorded";
const MISSING: &str = "0000000000000000000000000000000000000000";

/// The packaged native runtime exposes its pinned Git as /usr/bin/git.
pub fn available(workspace: &Path) -> Option<&'static Path> {
    workspace
        .join(".git/aq-git-owner.json")
        .is_file()
        .then_some(())?;
    [
        "/opt/aq-git-runtime/bin/git",
        "/opt/git/bin/git",
        "/usr/bin/git",
    ]
    .into_iter()
    .map(Path::new)
    .find(|git| git.is_file())
}

/// Attach retained history if the managed Git executable is available.
pub(super) fn adopt_recorded_head(workspace: &Path, base: &str, head: String) -> Result<String> {
    if let Some(executable) = available(workspace) {
        return ManagedGit::new(executable).adopt(workspace, base, &head);
    }
    ensure!(
        !workspace.join(".git").join(RECORDED).try_exists()?,
        "Git required to attach the recorded history"
    );
    Ok(head)
}

pub struct ManagedGit(NodeGit);

impl ManagedGit {
    pub fn new(executable: &Path) -> Self {
        Self(NodeGit::new(
            executable.into(),
            PathBuf::new(),
            ("AQ Worker".into(), "worker@invalid".into()),
            Limits {
                command_timeout: Duration::from_secs(30),
                fetch_stall_timeout: Duration::ZERO,
                seed_step: DEFAULT_SEED_STEP,
                push_attempts: 0,
                retry_delay: Duration::ZERO,
            },
        ))
    }

    fn recorded(&self, workspace: &Path) -> Result<Option<String>> {
        let out = self.0.run(
            workspace,
            &["show-ref", "--verify", "--quiet", RECORDED],
            None,
        )?;
        match out.code {
            Some(1) => Ok(None),
            Some(0) => self
                .0
                .ok(workspace, &["rev-parse", "--verify", RECORDED], None)
                .map(Some),
            _ => bail!("could not inspect the managed recording ref"),
        }
    }

    /// Prepare a commit in a private checkout using the allocated repository's
    /// objects as alternates. Fetch only local objects back, without touching
    /// the original tree, index, HEAD or refs. The caller may still refuse it.
    pub fn snapshot(
        &self,
        workspace: &Path,
        base: &str,
        message: &str,
        author: Option<&GitAuthor>,
        fill: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<ManagedCommit> {
        ensure!(oid(base), "invalid managed base");
        let recorded = self.recorded(workspace)?;
        let parent = recorded.as_deref().unwrap_or(base);
        ensure!(oid(parent), "invalid managed recording ref");
        self.0.ok(
            workspace,
            &["merge-base", "--is-ancestor", base, parent],
            None,
        )?;
        let scratch = tempfile::tempdir_in(workspace.parent().context("workspace parent")?)?;
        let dir = scratch.path().join("tree");
        let source = workspace.to_str().context("workspace path UTF-8")?;
        let target = dir.to_str().context("snapshot path UTF-8")?;
        self.0.ok(
            workspace,
            &[
                "-c",
                "protocol.file.allow=always",
                "clone",
                "--quiet",
                "--shared",
                "--no-checkout",
                "--no-tags",
                "--",
                source,
                target,
            ],
            None,
        )?;
        // Seed the index, including files tracked despite ignore rules.
        self.0.ok(&dir, &["read-tree", parent], None)?;
        fill(&dir)?;
        self.0.ok(&dir, &["add", "--all", "--", "."], None)?;
        let tree = self.0.ok(&dir, &["write-tree"], None)?;
        let old_tree = self
            .0
            .ok(&dir, &["rev-parse", &format!("{parent}^{{tree}}")], None)?;
        let mut commit = parent.to_owned();
        if tree != old_tree {
            // aq-git checks the tip's attributes on export. Keep a transient
            // attributes change or embedded repository out of its ancestors too.
            self.0
                .ok(
                    &dir,
                    &[
                        "diff-tree",
                        "--quiet",
                        "-r",
                        &old_tree,
                        &tree,
                        "--",
                        ":(glob)**/.gitattributes",
                    ],
                    None,
                )
                .context("managed recording cannot change Git attributes")?;
            commit = self.0.ok_as(
                &dir,
                &["commit-tree", &tree, "-p", parent, "-m", message],
                None,
                author.map(GitAuthor::identity),
            )?;
            self.0.ok(&dir, &["update-ref", RECORDED, &commit], None)?;
            self.0.ok(
                workspace,
                &[
                    "-c",
                    "core.fsync=all",
                    "-c",
                    "protocol.file.allow=always",
                    "fetch",
                    "--no-auto-maintenance",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--",
                    target,
                    RECORDED,
                ],
                None,
            )?;
        }
        Ok(ManagedCommit { recorded, commit })
    }

    /// Retain the snapshot under a private ref even if the HTTP reply is lost.
    /// The next snapshot of the same tree returns the same commit.
    pub fn retain(&self, workspace: &Path, base: &str, pending: ManagedCommit) -> Result<String> {
        ensure!(oid(base), "invalid managed base");
        let ManagedCommit { recorded, commit } = pending;
        let previous = recorded.as_deref().unwrap_or(MISSING);
        let mut commands = format!("option no-deref\nverify HEAD {base}\n");
        if commit != recorded.as_deref().unwrap_or(base) {
            commands.push_str(&format!(
                "option no-deref\nupdate {RECORDED} {commit} {previous}\n"
            ));
        } else {
            commands.push_str(&format!("option no-deref\nverify {RECORDED} {previous}\n"));
        }
        self.update(workspace, &commands)?;
        Ok(commit)
    }

    /// Once the writer is stopped, attach the recorded history to the HEAD
    /// that aq-git will checkpoint. Repeatable until that checkpoint advances it.
    pub fn adopt(&self, workspace: &Path, base: &str, head: &str) -> Result<String> {
        let Some(recorded) = self.recorded(workspace)? else {
            return Ok(head.into());
        };
        ensure!(
            oid(base) && oid(head) && oid(&recorded),
            "invalid managed history"
        );
        ensure!(
            head == base || head == recorded,
            "managed checkout HEAD changed"
        );
        self.0.ok(
            workspace,
            &["merge-base", "--is-ancestor", base, &recorded],
            None,
        )?;
        self.update(workspace, &format!(
            "option no-deref\nverify {RECORDED} {recorded}\noption no-deref\nupdate HEAD {recorded} {head}\n",
        ))?;
        Ok(recorded)
    }

    fn update(&self, workspace: &Path, commands: &str) -> Result<()> {
        let mut input = tempfile::tempfile()?;
        input.write_all(commands.as_bytes())?;
        input.rewind()?;
        let mut cmd = self.0.command(
            workspace,
            &["-c", "core.fsync=all", "update-ref", "--stdin"],
            None,
            None,
        );
        cmd.stdin(input);
        ensure!(
            self.0.exec(cmd, None)?.ok,
            "managed recording ref or HEAD moved"
        );
        Ok(())
    }
}

pub struct ManagedCommit {
    recorded: Option<String>,
    commit: String,
}
