//! The trusted Git client hydrates pointers; sandbox placement receives plain files.
use super::*;
use crate::workspaces::{LfsManifest, SourceIdentity};
use crate::workspaces::{
    ManifestTransport, SourceAuthorization, WorkspaceSourceRequest, checkout_path,
};
use objects::{VerifiedObjects, verified_file};
use std::os::unix::fs::MetadataExt;

/// Keeps every source's objects pinned through sandbox placement. This is local
/// evidence; the execution owner still checks its grant and operation receipts.
pub struct HydratedLfsSources {
    pub usage: LfsUsage,
    pub sources: crate::workspaces::VerifiedWorkspaceSources,
    _objects: Vec<VerifiedObjects>,
    git: NodeGit,
}

impl HydratedLfsSources {
    /// Recheck bytes immediately before a prepared workspace can enter a sandbox.
    pub fn revalidate(&self, primary: &Path) -> Result<()> {
        ensure!(
            crate::workspaces::load(primary)? == self.sources.plan,
            "LFS prepared plan changed"
        );
        for (identity, path) in std::iter::once((self.sources.primary.clone(), primary.to_owned()))
            .chain(
                self.sources
                    .plan
                    .workspaces
                    .iter()
                    .map(|p| (p.source_identity(), checkout_path(primary, p.project_id))),
            )
        {
            self.git
                .source_attempt(&path, &identity, self.sources.attempt)?;
            self.git.source_working_tree(
                &path,
                self.sources.inventories.get(&identity.repository_id),
                self.sources.plan.pin_update_for(identity.repository_id),
            )?;
        }
        for lease in &self._objects {
            let manifest = self
                .sources
                .inventories
                .get(&lease.source.repository_id)
                .context("LFS inventory missing")?;
            lease.verify(manifest)?;
            let path = if lease.source == self.sources.primary {
                primary.to_owned()
            } else {
                let project = self
                    .sources
                    .plan
                    .workspaces
                    .iter()
                    .find(|p| p.source_identity() == lease.source)
                    .context("LFS source identity missing")?;
                checkout_path(primary, project.project_id)
            };
            let tree = NodeGit::open(&path)?;
            ensure!(
                tree.attempt == self.sources.attempt && tree.start == lease.source.checkout_head,
                "LFS prepared checkout changed"
            );
            for entry in &manifest.entries {
                verify_hydrated_entry(&path, entry)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LfsUsage {
    pub unique_cache_bytes: u64,
    pub working_bytes: u64,
    pub sandbox_expansion_bytes: u64,
}

impl LfsUsage {
    /// Add to the existing ordinary-Git disk requirement, including read-only
    /// workspaces. Working and sandbox copies are charged per inventory path.
    pub fn required_disk_bytes(&self, ordinary_git_bytes: u64) -> Result<u64> {
        [
            self.unique_cache_bytes,
            self.working_bytes,
            self.sandbox_expansion_bytes,
        ]
        .into_iter()
        .try_fold(ordinary_git_bytes, |n, size| {
            n.checked_add(size).context("LFS capacity overflow")
        })
    }
}

fn destination(root: &Path, entry: &crate::workspaces::LfsEntry) -> Result<PathBuf> {
    let mut path = root.to_owned();
    let components: Vec<_> = entry.path.split('/').collect();
    for (i, component) in components.iter().enumerate() {
        path.push(component);
        let metadata = std::fs::symlink_metadata(&path).context("LFS destination missing")?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "LFS destination traverses a symlink"
        );
        if i + 1 == components.len() {
            ensure!(
                metadata.is_file() && metadata.nlink() == 1,
                "LFS destination is aliased or not a regular file"
            );
        } else {
            ensure!(
                metadata.is_dir(),
                "LFS destination parent is not a directory"
            );
        }
    }
    Ok(path)
}

pub(crate) fn verify_hydrated_entry(
    root: &Path,
    entry: &crate::workspaces::LfsEntry,
) -> Result<()> {
    let file = verified_file(&destination(root, entry)?, &entry.sha256, entry.size)?;
    ensure!(
        (file.metadata()?.mode() & 0o100 != 0) == (entry.mode == "100755"),
        "LFS destination mode differs from inventory"
    );
    Ok(())
}

impl NodeGit {
    /// Authenticate inventories for the exact checkouts, hydrate primary and
    /// sibling assets, and retain all cache leases for the copy's lifetime.
    pub fn hydrate_authorized_workspace_sources(
        &self,
        request: WorkspaceSourceRequest<'_>,
        manifests: &impl ManifestTransport,
        transport: &impl objects::ObjectTransport,
        authority: &impl SourceAuthorization,
    ) -> Result<HydratedLfsSources> {
        self.hydrate_workspace_sources_with_budget(request, manifests, transport, authority, |_| {
            Ok(())
        })
    }

    pub fn hydrate_workspace_sources_with_budget(
        &self,
        request: WorkspaceSourceRequest<'_>,
        manifests: &impl ManifestTransport,
        transport: &impl objects::ObjectTransport,
        authority: &impl SourceAuthorization,
        reserve: impl FnOnce(&LfsUsage) -> Result<()>,
    ) -> Result<HydratedLfsSources> {
        let sources = self.verify_authorized_workspace_sources(
            WorkspaceSourceRequest {
                attempt: request.attempt,
                project_id: request.project_id,
                primary: request.primary,
                source: request.source,
                plan: request.plan,
            },
            manifests,
            authority,
        )?;
        let mut forecast = LfsUsage::default();
        for manifest in sources.inventories.values() {
            let mut unique = std::collections::BTreeMap::new();
            for entry in &manifest.entries {
                unique.insert(&entry.sha256, entry.size);
                forecast.working_bytes = forecast
                    .working_bytes
                    .checked_add(entry.size)
                    .context("LFS working byte overflow")?;
            }
            for size in unique.values() {
                forecast.unique_cache_bytes = forecast
                    .unique_cache_bytes
                    .checked_add(*size)
                    .context("LFS cache byte overflow")?;
            }
        }
        forecast.sandbox_expansion_bytes = forecast.working_bytes;
        reserve(&forecast)?;
        let mut leases = Vec::new();
        let mut usage = LfsUsage::default();
        for (identity, path) in
            std::iter::once((request.source.clone(), request.primary.to_owned())).chain(
                request.plan.workspaces.iter().map(|p| {
                    (
                        p.source_identity(),
                        checkout_path(request.primary, p.project_id),
                    )
                }),
            )
        {
            let Some(manifest) = sources.inventories.get(&identity.repository_id) else {
                continue;
            };
            authority
                .check_current(&request)
                .map_err(|_| anyhow::anyhow!("workspace source authorization is not current"))?;
            let lease = objects::acquire(
                &self.repository(identity.repository_id),
                request.attempt,
                &identity,
                manifest,
                transport,
            )?;
            let charge = self.hydrate_lfs_checkout(&path, &identity, manifest, &lease)?;
            usage.unique_cache_bytes = usage
                .unique_cache_bytes
                .checked_add(charge.unique_cache_bytes)
                .context("LFS cache byte overflow")?;
            usage.working_bytes = usage
                .working_bytes
                .checked_add(charge.working_bytes)
                .context("LFS working byte overflow")?;
            usage.sandbox_expansion_bytes = usage
                .sandbox_expansion_bytes
                .checked_add(charge.sandbox_expansion_bytes)
                .context("LFS sandbox byte overflow")?;
            leases.push(lease);
        }
        // A later source transfer must not invalidate an earlier checkout's
        // evidence. Recheck every identity and file before returning the proof.
        for (identity, path) in
            std::iter::once((request.source.clone(), request.primary.to_owned())).chain(
                request.plan.workspaces.iter().map(|p| {
                    (
                        p.source_identity(),
                        checkout_path(request.primary, p.project_id),
                    )
                }),
            )
        {
            self.source_attempt(&path, &identity, request.attempt)?;
            let manifest = sources.inventories.get(&identity.repository_id);
            self.source_working_tree(
                &path,
                manifest,
                request.plan.pin_update_for(identity.repository_id),
            )?;
            if let Some(manifest) = manifest {
                for entry in &manifest.entries {
                    verify_hydrated_entry(&path, entry)?;
                }
            }
        }
        authority
            .check_current(&request)
            .map_err(|_| anyhow::anyhow!("workspace source authorization is not current"))?;
        Ok(HydratedLfsSources {
            usage,
            sources,
            _objects: leases,
            git: self.clone(),
        })
    }

    /// Call only after inventory authentication and current source authorization.
    /// Keep `objects` alive through the copy into the sandbox. This helper never
    /// replaces unapproved edits and never uses hardlinks or upstream downloads.
    pub fn hydrate_lfs_checkout(
        &self,
        path: &Path,
        source: &SourceIdentity,
        manifest: &LfsManifest,
        objects: &VerifiedObjects,
    ) -> Result<LfsUsage> {
        self.verify_lfs_checkout(path, source, manifest)?;
        ensure!(
            objects.source == *source && NodeGit::open(path)?.attempt == objects.attempt,
            "LFS object lease source or attempt differs"
        );
        ensure!(
            objects.repository == self.repository(source.repository_id),
            "LFS cache belongs to another repository"
        );
        objects.verify(manifest)?;
        self.offline_lfs_version()?;
        for entry in &manifest.entries {
            let target = destination(path, entry)?;
            let pointer = format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
                entry.sha256, entry.size
            );
            // Read at most a pointer's length. Large edits are never buffered.
            use std::io::Read as _;
            let mut bytes = Vec::new();
            std::fs::File::open(&target)?
                .take(pointer.len() as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes != pointer.as_bytes() {
                verified_file(&target, &entry.sha256, entry.size)
                    .context("LFS destination contains unpublished changes")?;
            }
        }
        self.ok(
            path,
            &["lfs", "fsck", "--objects", "--pointers", "HEAD"],
            None,
        )
        .context("offline LFS fsck failed")?;
        self.ok(path, &["lfs", "checkout"], None)
            .context("offline LFS checkout failed")?;
        let mut working_bytes = 0u64;
        for entry in &manifest.entries {
            let target = destination(path, entry)?;
            verify_hydrated_entry(path, entry)
                .context("LFS checkout left missing, corrupt or pointer data")?;
            let metadata = std::fs::metadata(&target)?;
            let cached =
                std::fs::metadata(objects::object_path(&objects.repository, &entry.sha256)?)?;
            ensure!(
                (metadata.dev(), metadata.ino()) != (cached.dev(), cached.ino()),
                "LFS worktree aliases cache"
            );
            working_bytes = working_bytes
                .checked_add(entry.size)
                .context("LFS working byte overflow")?;
        }
        Ok(LfsUsage {
            unique_cache_bytes: objects.unique_bytes()?,
            working_bytes,
            sandbox_expansion_bytes: working_bytes,
        })
    }
}
