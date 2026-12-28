//! Verify the captured work files against Git's merge of the trusted parents.
//! Neither the sandbox's Git index nor its commits cross this boundary.
use super::*;

#[derive(Debug)]
pub struct MergeRefused(pub(crate) String);
impl std::fmt::Display for MergeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for MergeRefused {}

/// A recording failed. If an update may have taken effect, includes the result
/// of re-reading the local recording ref. `landed` is absent only when that
/// confirmation failed. Publication to the
/// task branch remains the background pusher's responsibility.
#[derive(Debug)]
pub struct RecordFailure {
    pub cause: &'static str,
    pub commit: Option<String>,
    pub head: Option<String>,
    pub landed: Option<bool>,
}
impl RecordFailure {
    pub(super) fn before_ref(cause: &'static str) -> Self {
        Self {
            cause,
            commit: None,
            head: None,
            landed: Some(false),
        }
    }
}
impl std::fmt::Display for RecordFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "workspace recording failed: {}", self.cause)
    }
}
impl std::error::Error for RecordFailure {}

impl NodeGit {
    pub(super) fn record_failure(
        &self,
        path: &Path,
        cause: &'static str,
        commit: Option<&str>,
    ) -> RecordFailure {
        let head = self
            .ok(path, &["rev-parse", "--verify", "HEAD"], None)
            .ok()
            .filter(|head| oid(head));
        RecordFailure {
            cause,
            landed: commit.and_then(|commit| head.as_deref().map(|head| head == commit)),
            commit: commit.map(str::to_owned),
            head,
        }
    }

    pub(super) fn merged_snapshot(
        &self,
        path: &Path,
        (head, target): (&str, &str),
        snapshot: &str,
        message: &str,
        author: Option<(&str, &str)>,
        via: Option<Via<'_>>,
    ) -> Result<String> {
        // The first call can succeed before the channel loses its reply.
        let ancestor = self.run(path, &["merge-base", "--is-ancestor", target, head], via)?;
        if ancestor.ok {
            if snapshot != head {
                return Err(MergeRefused(
                    "Branch already integrated. Record further edits separately.".into(),
                )
                .into());
            }
            return Ok(head.to_owned());
        }
        ensure!(ancestor.code == Some(1), "could not verify merge ancestry");
        // merge-tree may need an ancestor blob absent from a blobless cache.
        // Lazy fetches must carry the same grant and endpoint as the attempt.
        let plan = self
            .run(
                path,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    "--no-messages",
                    "-z",
                    head,
                    target,
                ],
                via,
            )
            .context(RecordFailure::before_ref("merge_tree_failed"))?;
        let mut records = plan.stdout.split_terminator('\0');
        let expected = records
            .next()
            .filter(|tree| oid(tree))
            .ok_or_else(|| RecordFailure::before_ref("merge_tree_failed"))?;
        let conflicts: Vec<_> = records.collect();
        if plan.code != Some(i32::from(!conflicts.is_empty())) {
            return Err(RecordFailure::before_ref("merge_tree_failed").into());
        }

        // Clean paths must exactly match the merge. Only a resolution of a
        // conflicted path can differ. Literal exclusions keep paths as data.
        let omit: Vec<_> = conflicts
            .iter()
            .map(|path| format!(":(exclude,top,literal){path}"))
            .collect();
        let mut diff = vec![
            "diff",
            "--exit-code",
            "--no-renames",
            "--name-only",
            expected,
            snapshot,
            "--",
        ];
        diff.extend(omit.iter().map(String::as_str));
        let changed = self.run(path, &diff, via)?;
        if changed.code == Some(1) {
            return Err(MergeRefused(format!("Copy the resolved merge to /aq/work and commit other edits separately. Unexpected changes in {}",changed.stdout.trim_end())).into());
        }
        ensure!(changed.ok, "could not verify merged files");
        if !conflicts.is_empty() {
            // --check reports new merge markers. Disable unrelated whitespace rules.
            let markers = self.run(
                path,
                &[
                    "-c",
                    "core.whitespace=-blank-at-eol,-blank-at-eof,-space-before-tab",
                    "diff",
                    "--check",
                    head,
                    snapshot,
                ],
                via,
            )?;
            if !markers.ok {
                return Err(MergeRefused(format!(
                    "Resolve conflict markers before recording: {conflicts:?}"
                ))
                .into());
            }
        }

        let tree = self.ok(path, &["rev-parse", &format!("{snapshot}^{{tree}}")], via)?;
        self.ok_as(
            path,
            &[
                "-c",
                "core.fsync=all",
                "commit-tree",
                &tree,
                "-p",
                head,
                "-p",
                target,
                "-m",
                message,
            ],
            via,
            author,
        )
    }
}
