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

impl NodeGit {
    pub(super) fn merged_snapshot(
        &self,
        path: &Path,
        head: &str,
        target: &str,
        snapshot: &str,
        message: &str,
        author: Option<(&str, &str)>,
    ) -> Result<String> {
        // The first call can succeed before the channel loses its reply.
        let ancestor = self.run(path, &["merge-base", "--is-ancestor", target, head], None)?;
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
        let plan = self.run(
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
            None,
        )?;
        let mut records = plan.stdout.split_terminator('\0');
        let expected = records.next().context("missing merge tree")?;
        let conflicts: Vec<_> = records.collect();
        ensure!(
            oid(expected) && plan.code == Some(i32::from(!conflicts.is_empty())),
            "cannot calculate merge tree"
        );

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
        let changed = self.run(path, &diff, None)?;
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
                None,
            )?;
            if !markers.ok {
                return Err(MergeRefused(format!(
                    "Resolve conflict markers before recording: {conflicts:?}"
                ))
                .into());
            }
        }

        let tree = self.ok(path, &["rev-parse", &format!("{snapshot}^{{tree}}")], None)?;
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
            None,
            author,
        )
    }
}
