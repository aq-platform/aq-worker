use super::*;
use std::fs::File;

impl Node {
    /// Older workers removed a conflicted worktree after recording its result,
    /// but pinned its exact commit in the node's shared repository.
    pub async fn push_retained_result(
        &self,
        attempt: Uuid,
        grant: Grant,
        commit: String,
    ) -> Result<(Pushed, bool)> {
        let (git, remote) = (self.git.clone(), self.remote.clone());
        blocking(move || {
            grant.validate()?;
            ensure!(
                grant.endpoint == endpoint(grant.repository_id),
                "retained result requires the original primary Git grant"
            );
            let repository = git.repository(grant.repository_id);
            let _lock = git.lock(grant.repository_id)?;
            let retained = format!("refs/aq/unpushed/{attempt}");
            ensure!(
                git.ok(
                    &repository,
                    &["rev-parse", "--verify", &format!("{retained}^{{commit}}")],
                    None
                )? == commit,
                "retained result ref differs from the recorded commit"
            );
            let changed = git.result_tree_changed(&repository, &grant.base, &commit)?;
            // The old stop path retained LFS objects before attempting the ref push.
            let pushed = git.push_task_commit(
                &remote,
                PushTarget {
                    path: &repository,
                    repository: &repository,
                    grant: &grant,
                    attempt,
                },
                commit,
            )?;
            Ok((pushed, changed))
        })
        .await
    }

    /// Keep the linked worktrees' Git metadata even after the slot directory
    /// moves. The checkout's .git file still points into the shared repository.
    pub async fn retain_checkouts(
        &self,
        attempt: Uuid,
        primary: PathBuf,
        repository: Uuid,
        task: Uuid,
    ) -> Result<()> {
        let git = self.git.clone();
        blocking(move || {
            let tree = NodeGit::open(&primary)?;
            ensure!(
                tree.attempt == attempt
                    && tree.grant.repository_id == repository
                    && tree.grant.task_ref == format!("refs/heads/aq/{task}"),
                "primary checkout differs from the stopped attempt's source"
            );
            git.retain_tree(&tree)?;
            git.retain_siblings(attempt, &primary)
        })
        .await
    }

    pub async fn retain_sibling_checkouts(&self, attempt: Uuid, primary: PathBuf) -> Result<()> {
        let git = self.git.clone();
        blocking(move || git.retain_siblings(attempt, &primary)).await
    }
}

impl NodeGit {
    fn retain_siblings(&self, attempt: Uuid, primary: &Path) -> Result<()> {
        for entry in workspaces::load(primary)?.workspaces {
            let sibling = NodeGit::open(&workspaces::checkout_path(primary, entry.project_id))?;
            ensure!(
                sibling.attempt == attempt && sibling.grant == entry.git,
                "sibling checkout differs from the stopped attempt's source"
            );
            self.retain_tree(&sibling)?;
        }
        Ok(())
    }

    fn retain_tree(&self, tree: &Worktree) -> Result<()> {
        let id = tree.grant.repository_id;
        let repo = self.repository(id);
        ensure!(repo == tree.repository, "checkout repository changed");
        let _lock = self.lock(id)?;
        self.retain_link(&repo, &tree.path)?;
        if tree.main.is_some() {
            self.retain_link(&repo, &main_view(&tree.path))?;
        }
        Ok(())
    }

    pub(super) fn verified_link(&self, repo: &Path, path: &Path) -> Result<PathBuf> {
        let dot_git = path.join(".git");
        ensure!(
            path.canonicalize()? == path && dot_git.symlink_metadata()?.is_file(),
            "linked checkout path or Git file changed"
        );
        let admin = PathBuf::from(self.ok(path, &["rev-parse", "--absolute-git-dir"], None)?);
        let repo = repo.canonicalize()?;
        ensure!(
            admin.canonicalize()? == admin
                && admin.parent() == Some(repo.join("worktrees").as_path())
                && Path::new(&self.ok(
                    path,
                    &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                    None,
                )?) == repo
                && Path::new(std::fs::read_to_string(admin.join("gitdir"))?.trim()) == dot_git,
            "linked checkout metadata differs from its recorded path and repository"
        );
        Ok(admin)
    }

    fn retain_link(&self, repo: &Path, path: &Path) -> Result<()> {
        let admin = self.verified_link(repo, path)?;
        let pin = admin.join("locked");
        if !pin.exists() {
            let target = path.to_str().context("worktree path UTF-8")?;
            self.ok(
                repo,
                &[
                    "worktree",
                    "lock",
                    "--reason",
                    "AQ terminal retention",
                    target,
                ],
                None,
            )?;
        }
        for entry in ["locked", "HEAD", "index"] {
            File::open(admin.join(entry))?.sync_all()?;
        }
        File::open(&admin)?.sync_all()?;
        File::open(admin.parent().context("linked checkout metadata parent")?)?.sync_all()?;
        Ok(())
    }
}
