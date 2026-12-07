use super::*;
use std::fs::File;

impl Node {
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
            for entry in workspaces::load(&primary)?.workspaces {
                let sibling =
                    NodeGit::open(&workspaces::checkout_path(&primary, entry.project_id))?;
                ensure!(
                    sibling.attempt == attempt && sibling.grant == entry.git,
                    "sibling checkout differs from the stopped attempt's source"
                );
                git.retain_tree(&sibling)?;
            }
            Ok(())
        })
        .await
    }
}

impl NodeGit {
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

    fn retain_link(&self, repo: &Path, path: &Path) -> Result<()> {
        let admin = PathBuf::from(self.ok(path, &["rev-parse", "--absolute-git-dir"], None)?);
        let worktrees = repo.canonicalize()?.join("worktrees");
        ensure!(
            path.canonicalize()? == path
                && admin.canonicalize()? == admin
                && admin.parent() == Some(worktrees.as_path())
                && Path::new(std::fs::read_to_string(admin.join("gitdir"))?.trim())
                    == path.join(".git"),
            "linked checkout metadata differs from its recorded path and repository"
        );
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
        File::open(admin)?.sync_all()?;
        File::open(worktrees)?.sync_all()?;
        Ok(())
    }
}
