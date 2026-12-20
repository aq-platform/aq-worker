//! Immutable source identities. Inventories are transferred separately from grants.
use super::*;
use sha2::{Digest as _, Sha256};

pub const LFS_FEATURE: &str = "lfs_v1";
pub const SUBMODULE_FEATURE: &str = "submodule_v1";
pub const SUBMODULE_PIN_UPDATE_FEATURE: &str = "submodule_pin_update_v1";
pub const SUBMODULE_PIN_UPDATE_OPERATION: &str = "submodule.pin_update";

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

/// Scoped payload for an authorized child-first submodule pin update (`A -> C`).
/// Peers must agree on every field; `.gitmodules` and the declaration supply no authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmodulePinUpdatePayload {
    pub parent_repository_id: Uuid,
    pub parent_commit: String,
    pub modules_blob_oid: String,
    pub path: String,
    pub old_oid: String,
    pub child_repository_id: Uuid,
    pub child_binding_generation: u64,
    pub delivered_oid: String,
    pub delivery_receipt_id: Uuid,
}

/// Server-authorized operation envelope for a single child-first submodule pin update.
/// A deserialized envelope or receipt ID alone carries no authority: the execution
/// owner must verify current authority and receipt trust before applying or mounting `C`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinUpdateEnvelope {
    pub schema_version: u32,
    pub operation: String,
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub parent_binding_generation: u64,
    pub payload: SubmodulePinUpdatePayload,
}

/// Source receipt retained for either the original pin `A` or the protected delivered commit `C`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinSourceReceipt {
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub commit_oid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_receipt_id: Option<Uuid>,
}

/// Durable progress phase of a trusted submodule pin transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinUpdatePhase {
    /// Authorized child commit `C` has been fetched and verified; parent index not yet updated.
    ChildFetched,
    /// Trusted `git update-index --cacheinfo 160000,<C>,<path>` applied and verified.
    IndexUpdated,
}

/// Durable journal record beside the primary checkout (`<primary>.pin-update.json`).
/// Preserves both source receipts (`A` and `C`) while either revision can be restored.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinUpdateJournal {
    pub envelope: PinUpdateEnvelope,
    pub child_project_id: Uuid,
    pub phase: PinUpdatePhase,
    pub original_pin_receipt: PinSourceReceipt,
    pub delivered_pin_receipt: PinSourceReceipt,
}

/// Execution-owner verification for a pin update transition. Must validate
/// current authority (not expired), matching operation identity, and that
/// `delivery_receipt_id` is a trusted protected delivery receipt for
/// `(child_repository_id, child_binding_generation, delivered_oid)`.
pub trait PinUpdateAuthorization {
    fn check_current(&self, request: &PinUpdateEnvelope) -> Result<()>;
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

/// Inputs supplied by trusted source preparation, never by the sandbox. The
/// supplemental plan is joined to the primary's own admission, not its siblings.
pub struct WorkspaceSourceRequest<'a> {
    pub attempt: Uuid,
    pub project_id: Uuid,
    pub primary: &'a Path,
    pub source: &'a SourceIdentity,
    pub plan: &'a Workspaces,
}

/// The execution owner checks its current grant/operation receipts and deadline.
/// A journal snapshot or a matching checkout is not renewed authority. This
/// interface adds no wire protocol and must not infer authority from manifests.
pub trait SourceAuthorization {
    fn check_current(&self, request: &WorkspaceSourceRequest<'_>) -> Result<()>;
}

/// Typed inputs for the hydration/placement owner. Deliberately neither durable
/// nor cloneable: restoring identities must go through current authorization and
/// byte/tree verification again. This alone is not permission to launch; the
/// execution owner still applies its existing operation receipts and launch gate.
pub struct VerifiedWorkspaceSources {
    pub attempt: Uuid,
    pub primary: SourceIdentity,
    pub plan: Workspaces,
    pub inventories: std::collections::BTreeMap<Uuid, LfsManifest>,
}

/// Trusted checkout evidence for the source-preparation owner. It carries no
/// authority: a current authenticated assignment must approve the new revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceRevisionChanged {
    pub approved: SourceIdentity,
    pub checkout_head: String,
}
impl std::fmt::Display for SourceRevisionChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("source revision changed; refresh through trusted source preparation")
    }
}
impl std::error::Error for SourceRevisionChanged {}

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
        let scoped: ScopedLfsManifest =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid LFS inventory"))?;
        ensure!(
            scoped.repository_id == self.repository_id
                && scoped.binding_generation == self.binding_generation
                && scoped.checkout_head == self.checkout_head,
            "LFS manifest scope differs"
        );
        let manifest = LfsManifest {
            entries: scoped.entries,
        };
        manifest.validate()?;
        Ok(manifest)
    }
}
/// Exact hashed manifest returned by the authenticated workspace route.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedLfsManifest {
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub checkout_head: String,
    pub entries: Vec<LfsEntry>,
}
impl ScopedLfsManifest {
    pub fn new(source: &SourceIdentity, manifest: &LfsManifest) -> Self {
        Self {
            repository_id: source.repository_id,
            binding_generation: source.binding_generation,
            checkout_head: source.checkout_head.clone(),
            entries: manifest.entries.clone(),
        }
    }
}
impl LfsManifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            disjoint(self.entries.iter().map(|e| e.path.as_str())),
            "unsafe or overlapping LFS destinations"
        );
        let mut sizes = std::collections::BTreeMap::new();
        for entry in &self.entries {
            ensure!(
                matches!(entry.mode.as_str(), "100644" | "100755")
                    && oid(&entry.blob_oid)
                    && sha256(&entry.sha256),
                "invalid LFS inventory entry"
            );
            ensure!(
                sizes
                    .insert(&entry.sha256, entry.size)
                    .is_none_or(|size| size == entry.size),
                "ambiguous LFS object length"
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
impl SubmodulePinUpdatePayload {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.parent_repository_id.is_nil()
                && oid(&self.parent_commit)
                && oid(&self.modules_blob_oid)
                && safe_path(&self.path)
                && oid(&self.old_oid)
                && !self.child_repository_id.is_nil()
                && self.child_repository_id != self.parent_repository_id
                && self.child_binding_generation > 0
                && oid(&self.delivered_oid)
                && self.old_oid != self.delivered_oid
                && !self.delivery_receipt_id.is_nil(),
            "invalid submodule pin update payload"
        );
        Ok(())
    }
    pub fn child_source(&self) -> SourceIdentity {
        SourceIdentity {
            repository_id: self.child_repository_id,
            binding_generation: self.child_binding_generation,
            checkout_head: self.delivered_oid.clone(),
        }
    }
}
impl PinUpdateEnvelope {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1
                && self.operation == SUBMODULE_PIN_UPDATE_OPERATION
                && !self.operation_id.is_nil()
                && !self.attempt_id.is_nil()
                && self.parent_binding_generation > 0,
            "invalid submodule pin update envelope"
        );
        self.payload.validate()
    }
    pub fn parent_source(&self) -> SourceIdentity {
        SourceIdentity {
            repository_id: self.payload.parent_repository_id,
            binding_generation: self.parent_binding_generation,
            checkout_head: self.payload.parent_commit.clone(),
        }
    }
    pub fn child_source(&self) -> SourceIdentity {
        self.payload.child_source()
    }
    pub fn targets(&self, child: &SubmoduleSource) -> bool {
        child.parent_repository_id == self.payload.parent_repository_id
            && child.path == self.payload.path
    }
}
impl PinSourceReceipt {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.repository_id.is_nil()
                && self.binding_generation > 0
                && oid(&self.commit_oid)
                && self.delivery_receipt_id.is_none_or(|id| !id.is_nil()),
            "invalid pin source receipt"
        );
        Ok(())
    }
}
impl PinUpdateJournal {
    pub fn validate(&self) -> Result<()> {
        self.envelope.validate()?;
        self.original_pin_receipt.validate()?;
        self.delivered_pin_receipt.validate()?;
        ensure!(
            !self.child_project_id.is_nil()
                && self.original_pin_receipt.repository_id
                    == self.envelope.payload.child_repository_id
                && self.original_pin_receipt.binding_generation
                    == self.envelope.payload.child_binding_generation
                && self.original_pin_receipt.commit_oid == self.envelope.payload.old_oid
                && self.original_pin_receipt.delivery_receipt_id.is_none()
                && self.delivered_pin_receipt.repository_id
                    == self.envelope.payload.child_repository_id
                && self.delivered_pin_receipt.binding_generation
                    == self.envelope.payload.child_binding_generation
                && self.delivered_pin_receipt.commit_oid == self.envelope.payload.delivered_oid
                && self.delivered_pin_receipt.delivery_receipt_id
                    == Some(self.envelope.payload.delivery_receipt_id),
            "pin update journal differs from its envelope receipts"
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
        if let Some(update) = &self.submodule_pin_update_v1 {
            update.validate()?;
            let mut matched = 0usize;
            for project in &self.workspaces {
                let Some(child) = &project.submodule_v1 else {
                    continue;
                };
                if update.targets(child) {
                    ensure!(
                        project.access == Access::Read
                            && child.parent_commit == update.payload.parent_commit
                            && child.modules_blob_oid == update.payload.modules_blob_oid
                            && child.gitlink_oid == update.payload.old_oid
                            && project.git.repository_id == update.payload.child_repository_id
                            && project.binding_generation
                                == update.payload.child_binding_generation
                            && project.checkout_head == update.payload.delivered_oid
                            && project.git.base == update.payload.delivered_oid
                            && project.git.lease.is_none(),
                        "submodule pin update differs from child grant"
                    );
                    matched += 1;
                }
            }
            ensure!(
                matched == 1,
                "submodule pin update must match exactly one read-only child"
            );
            if let Some(parent) = self
                .workspaces
                .iter()
                .find(|p| p.git.repository_id == update.payload.parent_repository_id)
            {
                ensure!(
                    parent.access == Access::Write
                        && parent.submodule_v1.is_none()
                        && parent.binding_generation == update.parent_binding_generation
                        && parent.checkout_head == update.payload.parent_commit,
                    "submodule pin update parent differs from writable pinned grant"
                );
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
        if let Some(update) = &self.submodule_pin_update_v1 {
            let sibling_parent = self
                .workspaces
                .iter()
                .find(|p| p.git.repository_id == update.payload.parent_repository_id);
            ensure!(
                sibling_parent.is_some() || update.parent_source() == *primary,
                "submodule pin update parent source differs from authorized primary"
            );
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
    /// Native admission also knows the primary project. It cannot be repeated
    /// as a sibling under another repository or binding.
    pub fn validate_for_project(&self, project: Uuid, primary: &SourceIdentity) -> Result<()> {
        self.validate_for_primary(primary)?;
        ensure!(
            !project.is_nil() && self.workspaces.iter().all(|p| p.project_id != project),
            "primary project repeated as sibling"
        );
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
        if self.submodule_pin_update_v1.is_some() {
            features.insert(SUBMODULE_FEATURE);
            features.insert(SUBMODULE_PIN_UPDATE_FEATURE);
        }
        features
    }
    /// The authorized pin update targeting `parent`, if any.
    pub fn pin_update_for(&self, parent: Uuid) -> Option<&PinUpdateEnvelope> {
        self.submodule_pin_update_v1
            .as_ref()
            .filter(|u| u.payload.parent_repository_id == parent)
    }
    /// Trusted native preparation hydrates LFS; Docker places authorized children.
    /// Source authentication and exact checkout validation are separate gates.
    pub fn require_hydration_supported(&self) -> Result<()> {
        self.validate()
    }
    /// Legacy preparation refuses sources requiring LFS hydration.
    pub fn require_supported(&self) -> Result<()> {
        ensure!(
            !self.required_features().contains(LFS_FEATURE),
            "unsupported workspace source hydration (lfs_v1)"
        );
        Ok(())
    }
    /// The authorized direct children whose gitlinks live in `parent`.
    pub fn children_of(&self, parent: Uuid) -> Vec<&SubmoduleSource> {
        self.workspaces
            .iter()
            .filter_map(|p| p.submodule_v1.as_ref())
            .filter(|c| c.parent_repository_id == parent)
            .collect()
    }
    pub fn has_children(&self) -> bool {
        self.workspaces.iter().any(|p| p.submodule_v1.is_some())
    }
}

impl NodeGit {
    /// Validate a current assignment around potentially slow source transfer.
    /// Callers must keep the ordinary execution gate: capabilities remain off
    /// until production hydration and placement have been integrated.
    pub fn verify_authorized_workspace_sources(
        &self,
        request: WorkspaceSourceRequest<'_>,
        transport: &impl ManifestTransport,
        authority: &impl SourceAuthorization,
    ) -> Result<VerifiedWorkspaceSources> {
        let current = || {
            authority
                .check_current(&request)
                .map_err(|_| anyhow::anyhow!("workspace source authorization is not current"))
        };
        current()?;
        request
            .plan
            .validate_for_project(request.project_id, request.source)?;
        let inventories = self.verify_workspace_sources(
            request.attempt,
            request.primary,
            request.source,
            request.plan,
            transport,
        )?;
        // Neither renewal nor return-from-review can change the authorized
        // identity while inventories are in flight. Recheck trees as well: a
        // transfer cannot turn an earlier checkout observation into a new pin.
        self.source_attempt(request.primary, request.source, request.attempt)?;
        self.source_working_tree(
            request.primary,
            inventories.get(&request.source.repository_id),
            request.plan.pin_update_for(request.source.repository_id),
        )?;
        for project in &request.plan.workspaces {
            self.source_attempt(
                &checkout_path(request.primary, project.project_id),
                &project.source_identity(),
                request.attempt,
            )?;
            self.source_working_tree(
                &checkout_path(request.primary, project.project_id),
                inventories.get(&project.git.repository_id),
                request.plan.pin_update_for(project.git.repository_id),
            )?;
        }
        current()?;
        Ok(VerifiedWorkspaceSources {
            attempt: request.attempt,
            primary: request.source.clone(),
            plan: request.plan.clone(),
            inventories,
        })
    }
    /// Join a freshly authorized plan to the actual trusted checkouts. This is
    /// preparation evidence only: it neither renews a lease nor permits launch.
    /// The caller supplies the primary identity from trusted source admission,
    /// including a refreshed exact revision after update_from_main.
    pub fn verify_workspace_sources(
        &self,
        attempt: Uuid,
        primary: &Path,
        source: &SourceIdentity,
        plan: &Workspaces,
        transport: &impl ManifestTransport,
    ) -> Result<std::collections::BTreeMap<Uuid, LfsManifest>> {
        ensure!(!attempt.is_nil(), "invalid source attempt");
        plan.validate_for_primary(source)?;
        // Check every identity before any transfer. A retained checkout alone
        // cannot supply a new binding generation or a new authorized revision.
        self.source_attempt(primary, source, attempt)?;
        for project in &plan.workspaces {
            let path = checkout_path(primary, project.project_id);
            self.source_attempt(&path, &project.source_identity(), attempt)?;
            let tree = NodeGit::open(&path)
                .map_err(|_| anyhow::anyhow!("trusted source checkout record unavailable"))?;
            ensure!(tree.grant == project.git, "sibling checkout grant differs");
        }
        let mut inventories = std::collections::BTreeMap::new();
        for (identity, path, lfs) in std::iter::once((
            source.clone(),
            primary.to_owned(),
            plan.primary_lfs_v1.as_ref(),
        ))
        .chain(plan.workspaces.iter().map(|p| {
            (
                p.source_identity(),
                checkout_path(primary, p.project_id),
                p.lfs_v1.as_ref(),
            )
        })) {
            ensure!(
                lfs.is_some() || !self.checkout_features(&path)?.contains(LFS_FEATURE),
                "checkout has unauthorized LFS requirements"
            );
            let manifest = if let Some(lfs) = lfs {
                lfs.fetch_manifest(attempt, &identity, transport)?
            } else {
                LfsManifest {
                    entries: Vec::new(),
                }
            };
            // An omitted descriptor must not hide committed LFS pointers.
            self.verify_lfs_checkout(&path, &identity, &manifest)?;
            self.source_working_tree(
                &path,
                Some(&manifest),
                plan.pin_update_for(identity.repository_id),
            )?;
            let children: Vec<_> = plan
                .workspaces
                .iter()
                .filter_map(|p| {
                    p.submodule_v1
                        .as_ref()
                        .filter(|c| c.parent_repository_id == identity.repository_id)
                })
                .collect();
            let tree = self.inspect_source_git(&path, &["ls-tree", "-r", "-z", "HEAD"], None)?;
            let gitlinks = tree
                .split('\0')
                .filter(|r| r.starts_with("160000 "))
                .count();
            ensure!(
                gitlinks == children.len(),
                "checkout has unauthorized submodule requirements"
            );
            ensure!(
                disjoint(
                    manifest
                        .entries
                        .iter()
                        .map(|e| e.path.as_str())
                        .chain(children.iter().map(|c| c.path.as_str()))
                ),
                "overlapping source destinations"
            );
            for child in children {
                self.verify_submodule_checkout(&path, &identity, child)?;
            }
            if lfs.is_some() {
                inventories.insert(identity.repository_id, manifest);
            }
        }
        Ok(inventories)
    }
    pub(crate) fn source_attempt(
        &self,
        path: &Path,
        source: &SourceIdentity,
        attempt: Uuid,
    ) -> Result<()> {
        self.source_head(path, source)?;
        let attempted = match NodeGit::open(path) {
            Ok(tree) => tree.attempt,
            Err(_) => {
                super::load_bundle_primary(path)?
                    .context("trusted source checkout record unavailable")?
                    .attempt
            }
        };
        ensure!(attempted == attempt, "trusted checkout attempt differs");
        Ok(())
    }
    pub(crate) fn source_working_tree(
        &self,
        path: &Path,
        manifest: Option<&LfsManifest>,
        pin_update: Option<&PinUpdateEnvelope>,
    ) -> Result<()> {
        let output = self
            .run(
                path,
                &[
                    // Never execute clean filters just to inspect a checkout.
                    "-c",
                    "filter.lfs.required=false",
                    "-c",
                    "filter.lfs.clean=",
                    "-c",
                    "filter.lfs.smudge=",
                    "-c",
                    "filter.lfs.process=",
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignore-submodules=none",
                ],
                None,
            )
            .map_err(|_| anyhow::anyhow!("trusted source Git inspection failed"))?;
        ensure!(output.ok, "trusted source Git inspection failed");
        if let Some(update) = pin_update
            && self.only_authorized_pin_diff(path, update)?
        {
            return Ok(());
        }
        for record in output.stdout.split('\0').filter(|r| !r.is_empty()) {
            if let Some(update) = pin_update
                && record.strip_prefix("M  ") == Some(update.payload.path.as_str())
            {
                let cached = self.inspect_source_git(
                    path,
                    &[
                        "diff",
                        "--cached",
                        "--raw",
                        "--no-abbrev",
                        "-z",
                        "--ignore-submodules=none",
                    ],
                    None,
                )?;
                let expected = format!(
                    ":160000 160000 {} {} M\0{}\0",
                    update.payload.old_oid, update.payload.delivered_oid, update.payload.path
                );
                ensure!(
                    cached == expected,
                    "trusted source checkout has unapproved changes"
                );
                continue;
            }
            let entry = record
                .strip_prefix(" M ")
                .and_then(|path| manifest.and_then(|m| m.entries.iter().find(|e| e.path == path)));
            let entry = entry.context("trusted source checkout has unapproved changes")?;
            // On restart, an already hydrated file is acceptable only if its
            // bytes still match the newly authenticated inventory. Retained
            // edits, staged changes, aliases and untracked files still fail.
            crate::lfs::verify_hydrated_entry(path, entry)
                .context("trusted source checkout has unapproved changes")?;
        }
        Ok(())
    }
    /// True only when the working tree has no untracked/unstaged edits and the
    /// index differs from HEAD solely by the authorized `old_oid -> delivered_oid`
    /// mode 160000 gitlink at `path`.
    pub(crate) fn only_authorized_pin_diff(
        &self,
        path: &Path,
        update: &PinUpdateEnvelope,
    ) -> Result<bool> {
        let unstaged = self.inspect_source_git(
            path,
            &[
                "-c",
                "filter.lfs.required=false",
                "-c",
                "filter.lfs.clean=",
                "-c",
                "filter.lfs.smudge=",
                "-c",
                "filter.lfs.process=",
                "diff",
                "--raw",
                "--no-abbrev",
                "-z",
                "--ignore-submodules=none",
            ],
            None,
        )?;
        let untracked = self.inspect_source_git(
            path,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            None,
        )?;
        if !unstaged.is_empty() || !untracked.is_empty() {
            return Ok(false);
        }
        let cached = self.inspect_source_git(
            path,
            &[
                "diff",
                "--cached",
                "--raw",
                "--no-abbrev",
                "-z",
                "--ignore-submodules=none",
            ],
            None,
        )?;
        let expected = format!(
            ":160000 160000 {} {} M\0{}\0",
            update.payload.old_oid, update.payload.delivered_oid, update.payload.path
        );
        Ok(cached == expected)
    }
    pub(crate) fn inspect_source_git(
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
        match NodeGit::open(path) {
            Ok(tree) => {
                ensure!(
                    tree.grant.repository_id == source.repository_id
                        && tree.repository == self.repository(source.repository_id),
                    "trusted checkout differs from approved source"
                );
                self.verified_link(&tree.repository, path)
                    .map_err(|_| anyhow::anyhow!("trusted source checkout link differs"))?;
            }
            // A primary restored from an authenticated bundle: only its own
            // verified identity (never a grant) stands in for the record.
            Err(_) => {
                let bundle = super::load_bundle_primary(path)?
                    .context("trusted source checkout record unavailable")?;
                ensure!(
                    bundle.source == *source,
                    "trusted checkout differs from approved source"
                );
            }
        }
        let checkout_head = self.inspect_source_git(path, &["rev-parse", "HEAD"], None)?;
        ensure!(oid(&checkout_head), "invalid trusted checkout revision");
        if checkout_head != source.checkout_head {
            return Err(SourceRevisionChanged {
                approved: source.clone(),
                checkout_head,
            }
            .into());
        }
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
        self.submodule_tree(parent, child)
    }
    /// The committed tree of `parent` HEAD records `child`'s gitlink at its
    /// literal path and declares that path exactly once in `.gitmodules`.
    fn submodule_tree(&self, parent: &Path, child: &SubmoduleSource) -> Result<()> {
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
        self.require_authorized_checkout(path, &[])
    }
    /// Refuse what this node cannot place: any LFS rule, and any gitlink other
    /// than exactly the authorized direct `children` (literal path and OID) of
    /// a parent whose HEAD is their `parent_commit`. Never changes the tree.
    pub fn require_authorized_checkout(
        &self,
        path: &Path,
        children: &[&SubmoduleSource],
    ) -> Result<()> {
        ensure!(
            !self.checkout_features(path)?.contains(LFS_FEATURE),
            "unsupported workspace source hydration (lfs_v1)"
        );
        self.require_authorized_submodules(path, children)
    }
    /// Refuse any gitlink other than exactly the authorized direct `children`
    /// (literal path and OID) of a parent whose HEAD is their `parent_commit`.
    /// Callers that allow LFS must still validate `lfs_v1` separately.
    pub(crate) fn require_authorized_submodules(
        &self,
        path: &Path,
        children: &[&SubmoduleSource],
    ) -> Result<()> {
        let tree = self.inspect_source_git(path, &["ls-tree", "-r", "-z", "HEAD"], None)?;
        let gitlinks: BTreeSet<&str> = tree
            .split('\0')
            .filter(|r| r.starts_with("160000 "))
            .collect();
        ensure!(
            gitlinks.is_empty() || !children.is_empty(),
            "unsupported workspace source hydration (submodule_v1): unauthorized gitlink"
        );
        let wanted: BTreeSet<String> = children
            .iter()
            .map(|c| format!("160000 commit {}\t{}", c.gitlink_oid, c.path))
            .collect();
        ensure!(
            gitlinks.len() == wanted.len() && gitlinks.iter().all(|g| wanted.contains(*g)),
            "submodule gitlinks differ from the authorized children"
        );
        if children.is_empty() {
            return Ok(());
        }
        let head = self.inspect_source_git(path, &["rev-parse", "HEAD"], None)?;
        for child in children {
            child.validate()?;
            ensure!(
                child.parent_commit == head,
                "submodule parent commit differs from the trusted checkout"
            );
            self.submodule_tree(path, child)?;
        }
        Ok(())
    }
    fn checkout_features(&self, path: &Path) -> Result<BTreeSet<&'static str>> {
        let mut features = BTreeSet::new();
        let tree = self.inspect_source_git(path, &["ls-tree", "-r", "-z", "HEAD"], None)?;
        for record in tree.split('\0').filter(|r| !r.is_empty()) {
            let (metadata, file) = record.split_once('\t').context("invalid Git tree record")?;
            let fields: Vec<_> = metadata.split(' ').collect();
            ensure!(fields.len() == 3, "invalid Git tree metadata");
            if fields[0] == "160000" {
                features.insert(SUBMODULE_FEATURE);
            }
            if file.rsplit('/').next() == Some(".gitattributes") && fields[1] == "blob" {
                let attributes =
                    self.inspect_source_git(path, &["cat-file", "blob", fields[2]], None)?;
                if attributes
                    .lines()
                    .filter(|l| !l.trim_start().starts_with('#'))
                    .any(|l| l.split_whitespace().skip(1).any(|a| a == "filter=lfs"))
                {
                    features.insert(LFS_FEATURE);
                }
            }
        }
        Ok(features)
    }
}

impl Node {
    /// Preparation hook for an authenticated source-transfer owner. Inventories
    /// stay in memory, outside the durable grant and sandbox-visible files.
    /// A successful verification does not enable unsupported hydration.
    pub async fn verify_workspace_sources(
        &self,
        attempt: Uuid,
        primary: PathBuf,
        source: SourceIdentity,
        plan: Workspaces,
        transport: impl ManifestTransport + Send + 'static,
    ) -> Result<std::collections::BTreeMap<Uuid, LfsManifest>> {
        let git = self.git.clone();
        blocking(move || {
            git.verify_workspace_sources(attempt, &primary, &source, &plan, &transport)
        })
        .await
    }
}
