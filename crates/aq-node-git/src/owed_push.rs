//! The source push a stopped attempt still owes its task ref (aq-server dd06277d). The node
//! service frees a slot only once nothing is owed: task 5cd7c5ec's finished, verified work was
//! discarded when its slot was freed before any checkpoint reached the task branch.
use super::*;

/// Beside a worktree (`<path>.owed-pushed`): the HEAD a settled owed push left on the task
/// ref. The worktree owes nothing more while its HEAD is that commit.
pub const OWED_PUSHED: &str = "owed-pushed";

/// Beside a worktree (`<path>.owed-kept`): the HEAD an owed push the server refused for good
/// (the attempt was superseded or settled) left kept under [`kept_ref`] in the node repository.
/// The worktree owes nothing more while its HEAD is that commit.
pub const OWED_KEPT: &str = "owed-kept";

/// Where an owed push the server refused for good keeps its commit in the node repository.
pub fn kept_ref(attempt: Uuid) -> String {
    format!("refs/aq-kept/{attempt}")
}

/// Where [`Node::keep_owed`] kept an unpushed commit: `reference` in the node repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptOwed {
    pub reference: String,
    pub commit: String,
}

impl Node {
    /// Whether the stopped attempt's worktree at `path` holds work its task ref may lack:
    /// commits beyond its start, or, when the attempt's result was `claimed` (its copy-back,
    /// secret scan included, is done), a tree not committed yet. Local only (the task ref is
    /// read by [`Node::push_owed`]). An ended worktree, a sibling's and a read-only source owe
    /// nothing, nor does a HEAD an owed push already settled.
    pub async fn owes_push(&self, path: PathBuf, attempt: Uuid, claimed: bool) -> Result<bool> {
        self.pushed(&path).await;
        let git = self.git.clone();
        blocking(move || git.owes_push(&path, attempt, claimed)).await
    }

    /// Settles what [`Node::owes_push`] found: a `claimed` tree is committed as `AQ attempt
    /// <id>` (as the result push does), then HEAD is pushed to the task ref under the
    /// attempt's lease unless it is there already (never forced), and recorded at
    /// `<path>.owed-pushed`. A refused or failed push is an error and changes nothing else:
    /// the commit stays on HEAD for the next try.
    pub async fn push_owed(
        &self,
        path: PathBuf,
        attempt: Uuid,
        claimed: bool,
        author: Option<GitAuthor>,
    ) -> Result<Pushed> {
        self.pushed(&path).await;
        let (git, remote) = (self.git.clone(), self.remote.clone());
        blocking(move || {
            let author = author.as_ref().map(GitAuthor::identity);
            git.push_owed(&remote, &path, attempt, claimed, author)
        })
        .await
    }

    /// Ends an owed push the server refused for good (its attempt no longer holds its task)
    /// without pushing: a `claimed` tree is committed as [`Node::push_owed`] commits it, and
    /// HEAD is kept under [`kept_ref`] in the node repository (which outlives the worktree),
    /// then recorded at `<path>.owed-kept`. An existing kept ref at another commit is an error.
    pub async fn keep_owed(
        &self,
        path: PathBuf,
        attempt: Uuid,
        claimed: bool,
        author: Option<GitAuthor>,
    ) -> Result<KeptOwed> {
        self.pushed(&path).await;
        let git = self.git.clone();
        blocking(move || {
            let author = author.as_ref().map(GitAuthor::identity);
            git.keep_owed(&path, attempt, claimed, author)
        })
        .await
    }
}

impl NodeGit {
    pub fn owes_push(&self, path: &Path, attempt: Uuid, claimed: bool) -> Result<bool> {
        // An ended worktree is gone along with its grant. A remaining worktree
        // without a readable grant must stay available for recovery.
        match std::fs::symlink_metadata(record(path)) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                    Err(e) => return Err(e).context("check worktree without a grant"),
                    Ok(_) => anyhow::bail!("worktree still exists but its grant is missing"),
                }
            }
            Err(e) => return Err(e).context("check worktree grant"),
        }
        let tree = Self::open(path)?;
        ensure!(
            tree.attempt == attempt,
            "worktree belongs to another attempt"
        );
        if tree.grant.endpoint != endpoint(tree.grant.repository_id) {
            return Ok(false);
        }
        if claimed && !self.ok(path, &["status", "--porcelain"], None)?.is_empty() {
            return Ok(true);
        }
        let head = self.ok(path, &["rev-parse", "HEAD"], None)?;
        if head == tree.start {
            return Ok(false);
        }
        let settled = |marker| std::fs::read_to_string(path.with_extension(marker)).ok();
        Ok(![OWED_PUSHED, OWED_KEPT]
            .into_iter()
            .any(|marker| settled(marker).as_deref().map(str::trim) == Some(head.as_str())))
    }

    pub fn keep_owed(
        &self,
        path: &Path,
        attempt: Uuid,
        claimed: bool,
        author: Option<(&str, &str)>,
    ) -> Result<KeptOwed> {
        let tree = Self::open(path)?;
        ensure!(
            tree.attempt == attempt,
            "worktree belongs to another attempt"
        );
        ensure!(
            tree.grant.endpoint == endpoint(tree.grant.repository_id),
            "a read-only or sibling source owes no push"
        );
        let head = if claimed {
            let pins = gitlinks::protected_source(path, tree.grant.repository_id)?;
            self.commit_protected(path, &pins, &format!("AQ attempt {attempt}"), author)?
        } else {
            self.ok(path, &["rev-parse", "HEAD"], None)?
        };
        let reference = kept_ref(attempt);
        {
            let _lock = self.lock(tree.grant.repository_id)?;
            let repository = &tree.repository;
            let verify = [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{reference}^{{commit}}"),
            ];
            let existing = self.run(repository, &verify, None)?;
            if existing.ok {
                let existing = existing.stdout.trim();
                ensure!(
                    existing == head,
                    "{reference} already keeps commit {existing}, not {head}"
                );
            } else {
                // Created only where absent: a kept commit is never moved.
                let update = ["-c", "core.fsync=all", "update-ref", &reference, &head, ""];
                self.ok(repository, &update, None)?;
            }
        }
        let kept = path.with_extension(OWED_KEPT);
        std::fs::write(&kept, &head)?;
        std::fs::File::open(&kept)?.sync_all()?;
        Ok(KeptOwed {
            reference,
            commit: head,
        })
    }

    pub fn push_owed(
        &self,
        remote: &Remote,
        path: &Path,
        attempt: Uuid,
        claimed: bool,
        author: Option<(&str, &str)>,
    ) -> Result<Pushed> {
        let tree = Self::open(path)?;
        ensure!(
            tree.attempt == attempt,
            "worktree belongs to another attempt"
        );
        ensure!(
            tree.grant.endpoint == endpoint(tree.grant.repository_id),
            "a read-only or sibling source owes no push"
        );
        let head = if claimed {
            let pins = gitlinks::protected_source(path, tree.grant.repository_id)?;
            self.commit_protected(path, &pins, &format!("AQ attempt {attempt}"), author)?
        } else {
            self.ok(path, &["rev-parse", "HEAD"], None)?
        };
        let pushed = if self.task_ref_at(remote, &tree, &head)? {
            Pushed::Pushed {
                task_ref: tree.grant.task_ref.clone(),
                commit: head.clone(),
            }
        } else {
            self.push_task_ref(remote, &tree, head.clone())?
        };
        let settled = path.with_extension(OWED_PUSHED);
        std::fs::write(&settled, &head)?;
        std::fs::File::open(&settled)?.sync_all()?;
        Ok(pushed)
    }
}
