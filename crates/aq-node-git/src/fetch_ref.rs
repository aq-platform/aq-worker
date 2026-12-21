//! `POST /v1/agent/workspace/fetch` (aq-agent-channel): the agent has the node
//! fetch current `main`, or a task branch `aq/<task>` of the same project, from
//! central aq-git while the attempt runs. The fetch goes to the grant's own
//! repository under the attempt's scope, so the server serves only that project.
//! The worktree record keeps the fetched commit, so a recorded merge of `main`
//! (or of `requested/aq/<task>`) has it as its second parent.
use super::*;

/// The node refused the fetch before recording anything.
#[derive(Debug)]
pub struct FetchRefused(pub String);
impl std::fmt::Display for FetchRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for FetchRefused {}

/// The name a fetched branch has in `/aq/git-source` and as a merge field:
/// `main`, or `requested/aq/<task>` for `aq/<task>`. Anything else is refused.
pub fn fetched_alias(reference: &str) -> Option<String> {
    if reference == "main" {
        return Some(reference.into());
    }
    valid_task_ref(&format!("refs/heads/{reference}")).then(|| format!("requested/{reference}"))
}

impl NodeGit {
    /// Fetches `reference` (see [`fetched_alias`]) for the attempt's worktree
    /// at `path`, hands `(alias, commit)` to `publish` (the sandbox's view),
    /// then records the commit as the merge target of that alias. Only an
    /// attempt that may record merges fetches.
    pub fn fetch_ref(
        &self,
        remote: &Remote,
        path: &Path,
        reference: &str,
        publish: impl FnOnce(&str, &str) -> Result<()>,
    ) -> Result<String> {
        let refused = |why: String| anyhow::Error::from(FetchRefused(why));
        let alias = fetched_alias(reference)
            .ok_or_else(|| refused("ref must be main or aq/<task-id>".into()))?;
        let mut worktree = Self::open(path)?;
        let grant = &worktree.grant;
        if !grant.allow_merge || grant.endpoint != endpoint(grant.repository_id) {
            return Err(refused(
                "this attempt has no Git history to fetch into".into(),
            ));
        }
        let tracking = format!("{TRACKING}{reference}");
        let commit = {
            let _lock = self.lock(grant.repository_id)?;
            let repo = &worktree.repository;
            let via = self.via(
                repo,
                remote,
                Scope::Attempt(worktree.attempt),
                &grant.endpoint,
            )?;
            let refspec = format!("+refs/heads/{reference}:{tracking}");
            let out =
                self.fetch_with(repo, via, &grant.endpoint, &refspec, &[], None, &|| false)?;
            if !out.ok && out.stderr.contains("couldn't find remote ref") {
                return Err(refused(format!("this project has no branch {reference}")));
            }
            seed::fetched_ok(&out, via)?;
            let object = format!("{tracking}^{{commit}}");
            self.ok(repo, &["rev-parse", "--verify", &object], None)?
                .trim()
                .to_owned()
        };
        ensure!(oid(&commit), "the fetched branch is not a commit");
        publish(&alias, &commit)?;
        match reference {
            "main" => worktree.main = Some(commit.clone()),
            _ => drop(worktree.fetched.insert(alias, commit.clone())),
        }
        std::fs::write(record(path), serde_json::to_vec(&worktree)?)?;
        Ok(commit)
    }
}
