//! Immutable source identities. Inventories are transferred separately from grants.
use super::*;
use sha2::{Digest as _, Sha256};

pub const LFS_FEATURE: &str = "lfs_v1";
pub const SUBMODULE_FEATURE: &str = "submodule_v1";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceIdentity {
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub checkout_head: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LfsSource {
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub checkout_head: String,
    pub manifest_sha256: String,
    pub manifest_size: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmoduleSource {
    pub parent_repository_id: Uuid,
    pub parent_commit: String,
    pub modules_blob_oid: String,
    pub path: String,
    pub gitlink_oid: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LfsManifest {
    pub entries: Vec<LfsEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LfsEntry {
    pub path: String,
    pub mode: String,
    pub blob_oid: String,
    pub sha256: String,
    pub size: u64,
}

/// The authenticated transfer owner must bind *all* these fields. No endpoint
/// is inferred here: the source exchange implementation owns its wire contract.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManifestRequest {
    pub attempt: Uuid,
    pub source: LfsSource,
}
pub trait ManifestTransport {
    /// Return immutable bytes authenticated for this request, bounded by size.
    fn fetch(&self, request: &ManifestRequest) -> Result<Vec<u8>>;
}

fn sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path
            .bytes()
            .any(|b| b.is_ascii_control() || b"\\:".contains(&b))
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.eq_ignore_ascii_case(".git"))
}

fn disjoint<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    let mut seen = BTreeSet::new();
    for path in paths {
        if !safe_path(path) || !seen.insert(path) {
            return false;
        }
    }
    // Check every component prefix, not just adjacent names (a-b can sort
    // between a and a/file).
    seen.iter()
        .all(|p| p.match_indices('/').all(|(i, _)| !seen.contains(&p[..i])))
}

impl SourceIdentity {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.repository_id.is_nil() && self.binding_generation > 0 && oid(&self.checkout_head),
            "invalid source identity"
        );
        Ok(())
    }
}
impl LfsSource {
    pub fn identity(&self) -> SourceIdentity {
        SourceIdentity {
            repository_id: self.repository_id,
            binding_generation: self.binding_generation,
            checkout_head: self.checkout_head.clone(),
        }
    }
    pub fn validate(&self) -> Result<()> {
        self.identity().validate()?;
        ensure!(
            sha256(&self.manifest_sha256) && self.manifest_size > 0,
            "invalid LFS manifest descriptor"
        );
        Ok(())
    }
    pub fn validate_for(&self, source: &SourceIdentity) -> Result<()> {
        self.validate()?;
        source.validate()?;
        ensure!(
            self.identity() == *source,
            "LFS manifest source identity differs"
        );
        Ok(())
    }
    pub fn fetch_manifest(
        &self,
        attempt: Uuid,
        source: &SourceIdentity,
        transport: &impl ManifestTransport,
    ) -> Result<LfsManifest> {
        self.validate_for(source)?;
        ensure!(!attempt.is_nil(), "invalid manifest attempt");
        let bytes = transport
            .fetch(&ManifestRequest {
                attempt,
                source: self.clone(),
            })
            .map_err(|_| anyhow::anyhow!("authenticated LFS manifest transfer failed"))?;
        self.verify_manifest(&bytes)
    }
    pub fn verify_manifest(&self, bytes: &[u8]) -> Result<LfsManifest> {
        self.validate()?;
        ensure!(
            bytes.len() as u64 == self.manifest_size
                && format!("{:x}", Sha256::digest(bytes)) == self.manifest_sha256,
            "LFS manifest bytes differ from approved inventory"
        );
        let manifest: LfsManifest =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid LFS inventory"))?;
        manifest.validate()?;
        Ok(manifest)
    }
}
impl LfsManifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            disjoint(self.entries.iter().map(|e| e.path.as_str())),
            "unsafe or overlapping LFS destinations"
        );
        for entry in &self.entries {
            ensure!(
                matches!(entry.mode.as_str(), "100644" | "100755")
                    && oid(&entry.blob_oid)
                    && sha256(&entry.sha256),
                "invalid LFS inventory entry"
            );
        }
        Ok(())
    }
}
impl SubmoduleSource {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.parent_repository_id.is_nil()
                && oid(&self.parent_commit)
                && oid(&self.modules_blob_oid)
                && oid(&self.gitlink_oid)
                && safe_path(&self.path),
            "invalid submodule descriptor"
        );
        Ok(())
    }
}
impl Project {
    pub fn source_identity(&self) -> SourceIdentity {
        SourceIdentity {
            repository_id: self.git.repository_id,
            binding_generation: self.binding_generation,
            checkout_head: self.checkout_head.clone(),
        }
    }
}
impl Workspaces {
    pub(super) fn validate_destinations(&self) -> Result<()> {
        let mut parents = std::collections::BTreeMap::<Uuid, Vec<&str>>::new();
        for project in &self.workspaces {
            if let Some(child) = &project.submodule_v1 {
                ensure!(
                    child.parent_repository_id != project.git.repository_id,
                    "submodule cannot be its own parent"
                );
                if let Some(parent) = self
                    .workspaces
                    .iter()
                    .find(|p| p.git.repository_id == child.parent_repository_id)
                {
                    ensure!(
                        parent.access == Access::Write
                            && parent.submodule_v1.is_none()
                            && parent.checkout_head == child.parent_commit,
                        "submodule parent differs from writable pinned grant"
                    );
                }
                parents
                    .entry(child.parent_repository_id)
                    .or_default()
                    .push(&child.path);
            }
        }
        for paths in parents.values() {
            ensure!(
                disjoint(paths.iter().copied()),
                "overlapping submodule destinations"
            );
        }
        for project in &self.workspaces {
            if let Some(child) = &project.submodule_v1 {
                ensure!(
                    self.workspaces.iter().all(|p| p
                        .submodule_v1
                        .as_ref()
                        .is_none_or(|c| c.parent_repository_id != project.git.repository_id)),
                    "nested submodule grants are unsupported"
                );
                child.validate()?;
            }
        }
        Ok(())
    }
    /// Join the supplemental grant to the trusted primary admission. workspaces[]
    /// contains siblings only, so its membership must never stand in for primary.
    pub fn validate_for_primary(&self, primary: &SourceIdentity) -> Result<()> {
        self.validate()?;
        primary.validate()?;
        if let Some(lfs) = &self.primary_lfs_v1 {
            lfs.validate_for(primary)?;
        }
        for project in &self.workspaces {
            ensure!(
                project.git.repository_id != primary.repository_id,
                "primary repository repeated as sibling"
            );
            if let Some(child) = &project.submodule_v1 {
                let parent = self
                    .workspaces
                    .iter()
                    .find(|p| p.git.repository_id == child.parent_repository_id);
                ensure!(
                    parent.is_some()
                        || (child.parent_repository_id == primary.repository_id
                            && child.parent_commit == primary.checkout_head),
                    "submodule parent not authorized"
                );
            }
        }
        Ok(())
    }
    /// Keep independent identifiers available to the negotiation owner, without
    /// advertising either until hydration and placement are implemented.
    pub fn required_features(&self) -> BTreeSet<&'static str> {
        let mut features = BTreeSet::new();
        if self.primary_lfs_v1.is_some() || self.workspaces.iter().any(|p| p.lfs_v1.is_some()) {
            features.insert(LFS_FEATURE);
        }
        if self.workspaces.iter().any(|p| p.submodule_v1.is_some()) {
            features.insert(SUBMODULE_FEATURE);
        }
        features
    }
    pub fn require_supported(&self) -> Result<()> {
        ensure!(
            self.required_features().is_empty(),
            "unsupported workspace source hydration (lfs_v1/submodule_v1)"
        );
        Ok(())
    }
}

impl NodeGit {
    fn inspect_source_git(
        &self,
        path: &Path,
        args: &[&str],
        via: Option<Via<'_>>,
    ) -> Result<String> {
        self.ok(path, args, via)
            .map_err(|_| anyhow::anyhow!("trusted source Git inspection failed"))
    }
    fn source_blob(&self, path: &Path, oid: &str) -> Result<String> {
        let output = self
            .run(path, &["cat-file", "blob", oid], None)
            .map_err(|_| anyhow::anyhow!("trusted source Git inspection failed"))?;
        ensure!(output.ok, "trusted source Git inspection failed");
        Ok(output.stdout)
    }
    fn source_head(&self, path: &Path, source: &SourceIdentity) -> Result<()> {
        source.validate()?;
        let tree = NodeGit::open(path)
            .map_err(|_| anyhow::anyhow!("trusted source checkout record unavailable"))?;
        ensure!(
            tree.grant.repository_id == source.repository_id
                && tree.repository == self.repository(source.repository_id)
                && self.inspect_source_git(path, &["rev-parse", "HEAD"], None)?
                    == source.checkout_head,
            "trusted checkout differs from approved source"
        );
        self.verified_link(&tree.repository, path)
            .map_err(|_| anyhow::anyhow!("trusted source checkout link differs"))?;
        Ok(())
    }
    /// Verify inventory against committed pointer blobs, never worktree claims.
    pub fn verify_lfs_checkout(
        &self,
        path: &Path,
        source: &SourceIdentity,
        manifest: &LfsManifest,
    ) -> Result<()> {
        self.source_head(path, source)?;
        manifest.validate()?;
        let tree = self.inspect_source_git(path, &["ls-tree", "-r", "-z", "HEAD"], None)?;
        let mut found = BTreeSet::new();
        for record in tree.split('\0').filter(|r| !r.is_empty()) {
            let (metadata, file) = record.split_once('\t').context("invalid Git tree record")?;
            let fields: Vec<_> = metadata.split(' ').collect();
            ensure!(fields.len() == 3, "invalid Git tree metadata");
            if fields[1] != "blob" {
                continue;
            }
            // LFS pointers are small. Avoid reading ordinary large Git blobs.
            let size: u64 = self
                .inspect_source_git(path, &["cat-file", "-s", fields[2]], None)?
                .parse()?;
            let entry = manifest.entries.iter().find(|e| e.path == file);
            if size > 1024 {
                ensure!(entry.is_none(), "LFS entry is not a Git pointer");
                continue;
            }
            let blob = self.source_blob(path, fields[2])?;
            let pointer = blob.starts_with("version https://git-lfs.github.com/spec/v1\n");
            if let Some(entry) = entry {
                let expected = format!(
                    "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
                    entry.sha256, entry.size
                );
                ensure!(
                    blob == expected && entry.mode == fields[0] && entry.blob_oid == fields[2],
                    "LFS inventory differs from committed pointer"
                );
                found.insert(file);
            } else {
                ensure!(!pointer, "LFS pointer missing from inventory");
            }
        }
        ensure!(
            found.len() == manifest.entries.len(),
            "LFS inventory destination absent from checkout"
        );
        Ok(())
    }
    pub fn verify_submodule_checkout(
        &self,
        parent: &Path,
        source: &SourceIdentity,
        child: &SubmoduleSource,
    ) -> Result<()> {
        self.source_head(parent, source)?;
        child.validate()?;
        ensure!(
            child.parent_repository_id == source.repository_id
                && child.parent_commit == source.checkout_head,
            "submodule parent source differs"
        );
        let tree = self.inspect_source_git(parent, &["ls-tree", "-r", "-z", "HEAD"], None)?;
        let modules = format!("100644 blob {}\t.gitmodules", child.modules_blob_oid);
        let gitlink = format!("160000 commit {}\t{}", child.gitlink_oid, child.path);
        ensure!(
            tree.split('\0').any(|r| r == modules) && tree.split('\0').any(|r| r == gitlink),
            "submodule metadata or gitlink differs from authorized tree"
        );
        let paths = self
            .inspect_source_git(
                parent,
                &[
                    "config",
                    "--null",
                    "--blob",
                    &child.modules_blob_oid,
                    "--get-regexp",
                    "^submodule\\..*\\.path$",
                ],
                None,
            )
            .map_err(|_| anyhow::anyhow!("invalid committed submodule declarations"))?;
        let mut destinations = Vec::new();
        let mut modules = BTreeSet::new();
        for record in paths.split('\0').filter(|r| !r.is_empty()) {
            let (module, path) = record
                .split_once('\n')
                .context("invalid submodule path declaration")?;
            ensure!(
                modules.insert(module),
                "ambiguous committed submodule declaration"
            );
            destinations.push(path);
        }
        ensure!(
            disjoint(destinations.iter().copied()) && destinations.contains(&child.path.as_str()),
            "ambiguous or missing committed submodule path"
        );
        Ok(())
    }
    /// Detect unsupported requirements in the actual post-merge tree too. This
    /// gate runs even for a plain supplemental response and preserves the tree.
    pub fn require_supported_checkout(&self, path: &Path) -> Result<()> {
        let tree = self.inspect_source_git(path, &["ls-tree", "-r", "-z", "HEAD"], None)?;
        for record in tree.split('\0').filter(|r| !r.is_empty()) {
            let (metadata, file) = record.split_once('\t').context("invalid Git tree record")?;
            let fields: Vec<_> = metadata.split(' ').collect();
            ensure!(fields.len() == 3, "invalid Git tree metadata");
            ensure!(
                fields[0] != "160000",
                "unsupported workspace source hydration (submodule_v1)"
            );
            if file.rsplit('/').next() == Some(".gitattributes") && fields[1] == "blob" {
                let attributes =
                    self.inspect_source_git(path, &["cat-file", "blob", fields[2]], None)?;
                ensure!(
                    !attributes
                        .lines()
                        .filter(|l| !l.trim_start().starts_with('#'))
                        .any(|l| l.split_whitespace().skip(1).any(|a| a == "filter=lfs")),
                    "unsupported workspace source hydration (lfs_v1)"
                );
            }
        }
        Ok(())
    }
}
