//! Retain all LFS objects referenced anywhere in a frozen candidate range.
use super::*;
use crate::transport::lfs::{CandidateWrite, DigestSize};
use crate::workspaces::SourceIdentity;
use std::collections::BTreeMap;

impl NodeGit {
    pub(crate) fn retain_lfs_range(
        &self,
        remote: &Remote,
        tree: &Worktree,
        head: &str,
        operation: Option<Uuid>,
        source: Option<SourceIdentity>,
    ) -> Result<()> {
        let mut commits = self
            .ok(
                &tree.path,
                &["rev-list", &format!("{}..{head}", tree.start)],
                None,
            )?
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        commits.push(tree.start.clone());
        let mut objects = BTreeMap::new();
        for commit in commits {
            let listing = self.ok(&tree.path, &["ls-tree", "-r", "-z", &commit], None)?;
            let mut lfs = false;
            for record in listing.split('\0').filter(|r| !r.is_empty()) {
                let (metadata, path) = record
                    .split_once('\t')
                    .context("invalid candidate Git tree")?;
                if path.rsplit('/').next() != Some(".gitattributes") {
                    continue;
                }
                let fields = metadata.split_whitespace().collect::<Vec<_>>();
                if fields.len() == 3 && fields[1] == "blob" {
                    let attributes = self.ok(&tree.path, &["cat-file", "blob", fields[2]], None)?;
                    lfs |= attributes
                        .lines()
                        .filter(|line| !line.trim_start().starts_with('#'))
                        .any(|line| {
                            line.split_whitespace()
                                .skip(1)
                                .any(|attr| attr == "filter=lfs")
                        });
                }
            }
            if !lfs {
                continue;
            }
            for record in listing.split('\0').filter(|r| !r.is_empty()) {
                let (metadata, _) = record
                    .split_once('\t')
                    .context("invalid candidate Git tree")?;
                let fields = metadata.split_whitespace().collect::<Vec<_>>();
                if fields.len() != 3 || fields[1] != "blob" {
                    continue;
                }
                let size = self
                    .ok(&tree.path, &["cat-file", "-s", fields[2]], None)?
                    .trim()
                    .parse::<u64>()?;
                if size > 1024 {
                    continue;
                }
                let bytes = self.ok(&tree.path, &["cat-file", "blob", fields[2]], None)?;
                let Some(rest) =
                    bytes.strip_prefix("version https://git-lfs.github.com/spec/v1\noid sha256:")
                else {
                    continue;
                };
                let (digest, size) = rest
                    .split_once("\nsize ")
                    .context("invalid candidate LFS pointer")?;
                let size = size.trim().parse::<u64>()?;
                objects::object_path(&tree.repository, digest)?;
                ensure!(
                    objects
                        .insert(digest.to_owned(), size)
                        .is_none_or(|old| old == size),
                    "ambiguous candidate LFS object"
                );
            }
        }
        if objects.is_empty() {
            return Ok(());
        }
        let source = source.context("LFS candidate requires original source identity")?;
        let request = CandidateWrite {
            attempt: tree.attempt,
            source,
            checkpoint_operation: operation
                .context("LFS candidate requires original checkpoint operation")?,
            candidate_base: tree.start.clone(),
            candidate_head: head.into(),
            objects: objects
                .into_iter()
                .map(|(sha256, size)| DigestSize { sha256, size })
                .collect(),
        };
        // This record is outside the checkout. It never substitutes for renewed
        // peer authority: retries repeat the exchange with identical identities.
        remote.retain_lfs_candidate(&request, &tree.repository, self.limits.command_timeout)?;
        crate::workspaces::write_record(&tree.path.with_extension("lfs-result.json"), &request)
    }
}
