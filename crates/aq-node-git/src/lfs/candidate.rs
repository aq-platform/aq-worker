//! Effective attribute recomputation, pointer inventories and candidate LFS retention.
use super::*;
use crate::transport::lfs::{CandidateWrite, DigestSize};
use crate::workspaces::{Access, LfsEntry, LfsManifest, SourceIdentity};
use std::collections::{BTreeMap, BTreeSet};

/// Verified pointer inventory for a candidate commit range (`base..head`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LfsRangeInventory {
    pub tip: LfsManifest,
    pub commits: Vec<(String, LfsManifest)>,
    pub objects: Vec<DigestSize>,
}

/// Parse a strict canonical Git LFS v1 pointer blob.
pub(crate) fn parse_lfs_pointer(bytes: &str) -> Result<(String, u64)> {
    let rest = bytes
        .strip_prefix("version https://git-lfs.github.com/spec/v1\noid sha256:")
        .context("invalid LFS pointer header")?;
    let (digest, rest) = rest
        .split_once("\nsize ")
        .context("invalid LFS pointer digest or size")?;
    let raw_size = rest
        .strip_suffix('\n')
        .context("invalid LFS pointer trailing newline")?;
    ensure!(objects::digest_shape(digest), "invalid LFS pointer SHA-256");
    let size: u64 = raw_size.parse().context("invalid LFS pointer size")?;
    ensure!(
        size > 0 && size.to_string() == raw_size,
        "invalid LFS pointer size"
    );
    let canonical =
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {size}\n");
    ensure!(bytes == canonical, "non-canonical LFS pointer");
    Ok((digest.to_owned(), size))
}

impl NodeGit {
    /// Recompute effective `.gitattributes` and the exact LFS pointer inventory
    /// for a single committed tree, rejecting malformed or unexpected pointers.
    pub fn inspect_commit_lfs(&self, dir: &Path, commit: &str) -> Result<LfsManifest> {
        ensure!(oid(commit), "invalid commit for LFS inspection");
        let listing = self.run(dir, &["ls-tree", "-r", "-l", "-z", commit], None)?;
        ensure!(
            listing.ok,
            "git ls-tree failed for LFS inspection of {commit}"
        );
        struct Blob<'a> {
            mode: &'a str,
            oid: &'a str,
            size: u64,
            path: &'a str,
        }
        let mut blobs = Vec::new();
        let mut has_attributes = false;
        for record in listing.stdout.split('\0').filter(|r| !r.is_empty()) {
            let (metadata, path) = record
                .split_once('\t')
                .context("invalid candidate Git tree")?;
            let fields: Vec<_> = metadata.split_whitespace().collect();
            if fields.len() != 4 || fields[1] != "blob" {
                continue;
            }
            let size = fields[3]
                .parse::<u64>()
                .context("invalid candidate Git blob size")?;
            if path == ".gitattributes" || path.ends_with("/.gitattributes") {
                has_attributes = true;
            }
            blobs.push(Blob {
                mode: fields[0],
                oid: fields[2],
                size,
                path,
            });
        }
        if blobs.is_empty() {
            return Ok(LfsManifest {
                entries: Vec::new(),
            });
        }
        let mut lfs_paths = BTreeSet::new();
        if has_attributes {
            let mut stdin = Vec::new();
            for blob in &blobs {
                stdin.extend_from_slice(blob.path.as_bytes());
                stdin.push(0);
            }
            let source_arg = format!("--source={commit}");
            let attrs = self.run_with_stdin(
                dir,
                &["check-attr", &source_arg, "--stdin", "-z", "filter"],
                &stdin,
            )?;
            ensure!(
                attrs.ok,
                "git check-attr failed for LFS inspection of {commit}"
            );
            let mut parts = attrs.stdout.split('\0');
            while let Some(path) = parts.next() {
                if path.is_empty() {
                    break;
                }
                let attr = parts.next().context("invalid git check-attr output")?;
                let value = parts.next().context("invalid git check-attr output")?;
                ensure!(attr == "filter", "unexpected git check-attr attribute");
                if value == "lfs" {
                    lfs_paths.insert(path.to_owned());
                }
            }
        }
        let mut entries = Vec::new();
        for blob in &blobs {
            if !lfs_paths.contains(blob.path) {
                continue;
            }
            if blob.size == 0 {
                // Git LFS stores 0-byte files as empty blobs rather than pointers.
                continue;
            }
            ensure!(
                blob.size <= 1024,
                "invalid LFS pointer at {} in {commit}: blob exceeds pointer bound",
                blob.path
            );
            let raw = self.run(dir, &["cat-file", "blob", blob.oid], None)?;
            ensure!(raw.ok, "git cat-file failed for {} in {commit}", blob.path);
            let (sha256, size) = parse_lfs_pointer(&raw.stdout)
                .with_context(|| format!("invalid LFS pointer at {} in {commit}", blob.path))?;
            ensure!(
                matches!(blob.mode, "100644" | "100755"),
                "invalid LFS file mode {} at {} in {commit}",
                blob.mode,
                blob.path
            );
            entries.push(LfsEntry {
                path: blob.path.to_owned(),
                mode: blob.mode.to_owned(),
                blob_oid: blob.oid.to_owned(),
                sha256,
                size,
            });
        }
        // Reject stray or unhydrated LFS pointers left at non-LFS paths.
        let grep = self.run(
            dir,
            &[
                "grep",
                "-l",
                "-F",
                "-z",
                "version https://git-lfs.github.com/spec/v1",
                commit,
            ],
            None,
        )?;
        ensure!(
            grep.ok || grep.code == Some(1),
            "git grep failed for LFS inspection of {commit}"
        );
        if grep.ok {
            let prefix = format!("{commit}:");
            let mut by_path: BTreeMap<&str, &Blob<'_>> = BTreeMap::new();
            for blob in &blobs {
                by_path.insert(blob.path, blob);
            }
            for matched in grep.stdout.split('\0').filter(|r| !r.is_empty()) {
                let path = matched.strip_prefix(&prefix).unwrap_or(matched);
                if lfs_paths.contains(path) {
                    continue;
                }
                let Some(blob) = by_path.get(path) else {
                    continue;
                };
                if blob.size > 1024 {
                    continue;
                }
                let raw = self.run(dir, &["cat-file", "blob", blob.oid], None)?;
                ensure!(raw.ok, "git cat-file failed for {path} in {commit}");
                ensure!(
                    !raw.stdout
                        .starts_with("version https://git-lfs.github.com/spec/v1\n"),
                    "unexpected LFS pointer at non-LFS path {path} in {commit}"
                );
            }
        }
        let manifest = LfsManifest { entries };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Recompute effective attributes, pointer inventories and required objects
    /// across every new commit in `base..head`, including intermediate assets
    /// reverted at the tip. Verifies cached bytes for every newly introduced object.
    pub fn collect_lfs_range(
        &self,
        dir: &Path,
        repository: &Path,
        base: &str,
        head: &str,
    ) -> Result<LfsRangeInventory> {
        ensure!(oid(base) && oid(head), "invalid candidate LFS commit range");
        let base_manifest = self.inspect_commit_lfs(dir, base)?;
        if head == base {
            return Ok(LfsRangeInventory {
                tip: base_manifest,
                commits: Vec::new(),
                objects: Vec::new(),
            });
        }
        let new_commits: Vec<String> = self
            .ok(dir, &["rev-list", &format!("{base}..{head}")], None)?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        let base_digests: BTreeSet<&str> = base_manifest
            .entries
            .iter()
            .map(|e| e.sha256.as_str())
            .collect();
        let mut commits = Vec::with_capacity(new_commits.len());
        let mut objects = BTreeMap::new();
        for commit in new_commits {
            let manifest = self.inspect_commit_lfs(dir, &commit)?;
            for entry in &manifest.entries {
                let path = objects::object_path(repository, &entry.sha256)?;
                if !base_digests.contains(entry.sha256.as_str()) {
                    objects::verified_file(&path, &entry.sha256, entry.size).with_context(
                        || {
                            format!(
                                "missing or corrupt cached LFS object {} for {}",
                                entry.sha256, entry.path
                            )
                        },
                    )?;
                }
                ensure!(
                    objects
                        .insert(entry.sha256.clone(), entry.size)
                        .is_none_or(|old| old == entry.size),
                    "ambiguous candidate LFS object"
                );
            }
            commits.push((commit, manifest));
        }
        for entry in &base_manifest.entries {
            objects::object_path(repository, &entry.sha256)?;
            ensure!(
                objects
                    .insert(entry.sha256.clone(), entry.size)
                    .is_none_or(|old| old == entry.size),
                "ambiguous candidate LFS object"
            );
        }
        let tip = commits
            .iter()
            .find(|(commit, _)| commit == head)
            .map(|(_, manifest)| manifest.clone())
            .unwrap_or(base_manifest);
        let objects = objects
            .into_iter()
            .map(|(sha256, size)| DigestSize { sha256, size })
            .collect();
        Ok(LfsRangeInventory {
            tip,
            commits,
            objects,
        })
    }

    pub(crate) fn retain_lfs_range(
        &self,
        remote: &Remote,
        tree: &Worktree,
        head: &str,
        operation: Option<Uuid>,
        source: Option<SourceIdentity>,
        access: Access,
    ) -> Result<()> {
        ensure!(
            access == Access::Write,
            "read-only source cannot be uploaded as a writable one"
        );
        let plan_root = if tree.grant.endpoint.starts_with("/v1/git/workspaces/") {
            tree.path
                .parent()
                .map(|p| p.with_extension(""))
                .unwrap_or_else(|| tree.path.clone())
        } else {
            tree.path.clone()
        };
        let plan = crate::workspaces::load(&plan_root)?;
        if let Some(project) = plan
            .workspaces
            .iter()
            .find(|p| p.git.repository_id == tree.grant.repository_id)
        {
            ensure!(
                project.access == Access::Write && project.submodule_v1.is_none(),
                "read-only source cannot be uploaded as a writable one"
            );
        }
        let range = self.collect_lfs_range(&tree.path, &tree.repository, &tree.start, head)?;
        if range.objects.is_empty() {
            return Ok(());
        }
        let source = source.context("LFS candidate requires original source identity")?;
        source.validate()?;
        ensure!(
            source.repository_id == tree.grant.repository_id && source.checkout_head == tree.start,
            "LFS candidate source differs from checkout"
        );
        let digests: BTreeSet<String> = range.objects.iter().map(|o| o.sha256.clone()).collect();
        objects::pin_pending(&tree.repository, tree.attempt, &digests)?;
        let request = CandidateWrite {
            attempt: tree.attempt,
            source,
            checkpoint_operation: operation
                .context("LFS candidate requires original checkpoint operation")?,
            candidate_base: tree.start.clone(),
            candidate_head: head.into(),
            objects: range.objects,
        };
        let journal = tree.path.with_extension("lfs-journal.json");
        let receipt = tree.path.with_extension("lfs-result.json");
        crate::transport::lfs::CandidateUploadJournal::prepare(&request, &journal)?;
        ensure!(
            self.run(
                &tree.path,
                &["merge-base", "--is-ancestor", &tree.start, head],
                None
            )?
            .ok,
            "LFS candidate does not descend from granted base"
        );
        // These records live outside the checkout. Retries reconcile peer state
        // with the exact original checkpoint identity before sending any bytes.
        // The transfer ref and prerequisite freeze exactly the range already journaled
        // by the result owner. Keep the bundle outside the task checkout for retries.
        let transfer_ref = format!("refs/aq-git/transfers/{}", request.transfer_id());
        self.ok(&tree.path, &["update-ref", &transfer_ref, head], None)?;
        let bundle = tree.path.with_extension("lfs-transfer.bundle");
        if !bundle.exists() {
            let temp =
                tempfile::NamedTempFile::new_in(tree.path.parent().context("checkout parent")?)?;
            self.ok(
                &tree.path,
                &[
                    "bundle",
                    "create",
                    temp.path().to_str().context("bundle path")?,
                    &transfer_ref,
                    &format!("^{}", tree.start),
                ],
                None,
            )?;
            temp.as_file().sync_all()?;
            temp.persist(&bundle)?;
        }
        ensure!(
            self.ok(
                &tree.path,
                &[
                    "bundle",
                    "list-heads",
                    bundle.to_str().context("bundle path")?
                ],
                None
            )?
            .trim()
                == format!("{head} {transfer_ref}"),
            "stored LFS bundle range differs"
        );
        remote.retain_lfs_candidate(
            &request,
            &tree.repository,
            &bundle,
            &journal,
            &receipt,
            self.limits.command_timeout,
        )
    }
}
