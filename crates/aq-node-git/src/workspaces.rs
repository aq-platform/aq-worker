//! Frozen project grants and result receipts, held only on the trusted node.
use super::*;
use std::collections::BTreeSet;
mod sources;
pub use sources::{
    LFS_FEATURE, LfsEntry, LfsManifest, LfsSource, ManifestRequest, ManifestTransport,
    PinSourceReceipt, PinUpdateAuthorization, PinUpdateEnvelope, PinUpdateJournal, PinUpdatePhase,
    SUBMODULE_FEATURE, SUBMODULE_PIN_UPDATE_FEATURE, SUBMODULE_PIN_UPDATE_OPERATION,
    ScopedLfsManifest, SourceAuthorization, SourceIdentity, SourceRevisionChanged,
    SubmodulePinUpdatePayload, SubmoduleSource, VerifiedWorkspaceSources, WorkspaceSourceRequest,
};
#[cfg(test)]
mod bundle_tests;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workspaces {
    pub workspaces: Vec<Project>,
    #[serde(default)]
    pub services: Vec<Service>,
    /// Expose the primary attempt's frozen Git history in docker-local.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only_git: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_lfs_v1: Option<LfsSource>,
    /// At most one server-authorized child-first submodule pin transition (`A -> C`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodule_pin_update_v1: Option<PinUpdateEnvelope>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub project_id: Uuid,
    pub project_revision: u64,
    pub binding_generation: u64,
    pub access: Access,
    pub checkout_head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfs_v1: Option<LfsSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodule_v1: Option<SubmoduleSource>,
    #[serde(flatten)]
    pub git: Grant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "service", rename_all = "snake_case")]
pub enum Service {
    Postgres,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    project_id: Uuid,
    repository_id: Uuid,
    result: Checkpoint,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Checkpoint {
    Unchanged { head: String },
    Pushed { head: String },
    Conflict { head: Option<String> },
}

impl Workspaces {
    pub fn has_resources(&self) -> bool {
        self.primary_lfs_v1.is_some()
            || self.submodule_pin_update_v1.is_some()
            || self.read_only_git
            || !self.workspaces.is_empty()
            || !self.services.is_empty()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.workspaces.len() <= 16 && self.services.len() <= 1,
            "workspace grant bound"
        );
        let mut projects = BTreeSet::new();
        let mut repositories = BTreeSet::new();
        if let Some(lfs) = &self.primary_lfs_v1 {
            lfs.validate()?;
            repositories.insert(lfs.repository_id);
        }
        for project in &self.workspaces {
            let grant = &project.git;
            grant.validate()?;
            ensure!(
                !project.project_id.is_nil()
                    && !grant.repository_id.is_nil()
                    && project.project_revision > 0
                    && project.binding_generation > 0
                    && projects.insert(project.project_id)
                    && repositories.insert(grant.repository_id)
                    && grant.endpoint == project_endpoint(project.project_id, grant.repository_id)
                    && !grant.update_from_main
                    && (project.access == Access::Write || grant.lease.is_none())
                    && grant.lease.as_deref().unwrap_or(&grant.base) == project.checkout_head,
                "sibling workspace scope differs from exact grant",
            );
            if let Some(lfs) = &project.lfs_v1 {
                lfs.validate_for(&project.source_identity())?;
            }
            if let Some(child) = &project.submodule_v1 {
                child.validate()?;
                let updating = self
                    .submodule_pin_update_v1
                    .as_ref()
                    .filter(|u| u.targets(child));
                match updating {
                    Some(update) => {
                        ensure!(
                            project.access == Access::Read
                                && child.gitlink_oid == update.payload.old_oid
                                && project.checkout_head == update.payload.delivered_oid
                                && project.git.repository_id == update.payload.child_repository_id
                                && project.binding_generation
                                    == update.payload.child_binding_generation,
                            "submodule pin update child differs from authorized transition"
                        );
                    }
                    None => {
                        ensure!(
                            project.access == Access::Read
                                && child.gitlink_oid == project.checkout_head,
                            "submodule child differs from read-only pinned grant"
                        );
                    }
                }
            }
        }
        self.validate_destinations()?;
        Ok(())
    }
}

pub(crate) fn project_endpoint(project: Uuid, repository: Uuid) -> String {
    format!("/v1/git/workspaces/{project}/{repository}")
}

pub(crate) fn scoped_endpoint(value: &str, repository: Uuid) -> bool {
    let Some(relative) = value.strip_prefix("/v1/git/workspaces/") else {
        return false;
    };
    let Some((project, _)) = relative.split_once('/') else {
        return false;
    };
    Uuid::parse_str(project)
        .is_ok_and(|id| !id.is_nil() && value == project_endpoint(id, repository))
}

pub(crate) fn write_record(path: &Path, value: &impl Serialize) -> Result<()> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)?;
    std::fs::File::open(path.parent().context("workspace record parent")?)?.sync_all()?;
    Ok(())
}

fn plan_path(primary: &Path) -> PathBuf {
    primary.with_extension("workspaces.json")
}

/// The verified identity of a primary restored from an authenticated retained
/// bundle (no node worktree, no grant record). Held beside the primary on the
/// trusted node only. It names the exact read-only source the children join;
/// it never carries or implies write authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundlePrimary {
    pub attempt: Uuid,
    pub source: SourceIdentity,
}

fn bundle_primary_path(primary: &Path) -> PathBuf {
    primary.with_extension("bundle-source.json")
}

/// The bundle primary's record, if the primary was restored from a bundle.
pub fn load_bundle_primary(primary: &Path) -> Result<Option<BundlePrimary>> {
    let bytes = match std::fs::read(bundle_primary_path(primary)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(bytes.len() <= 4_096, "bundle primary record too large");
    let record: BundlePrimary = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("invalid bundle primary record"))?;
    record.source.validate()?;
    Ok(Some(record))
}

/// The primary's repository as the trusted node knows it: its node worktree
/// record, else its verified bundle source. Never the plan's declaration.
pub fn primary_repository(primary: &Path) -> Option<Uuid> {
    match NodeGit::open(primary) {
        Ok(tree) => Some(tree.grant.repository_id),
        Err(_) => load_bundle_primary(primary)
            .ok()
            .flatten()
            .map(|b| b.source.repository_id),
    }
}

pub fn checkout_path(primary: &Path, project: Uuid) -> PathBuf {
    primary.with_extension("projects").join(project.to_string())
}

pub fn readonly_path(primary: &Path, project: Uuid) -> PathBuf {
    primary
        .with_extension("snapshots")
        .join(project.to_string())
}

pub fn sandbox_path(project: Uuid) -> String {
    format!("/aq/projects/{project}")
}

pub fn load(primary: &Path) -> Result<Workspaces> {
    let bytes = match std::fs::read(plan_path(primary)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Workspaces::default());
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(bytes.len() <= 32_768, "sibling workspace plan too large");
    let plan: Workspaces =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid workspace plan"))?;
    plan.validate()?;
    Ok(plan)
}

impl Node {
    pub async fn workspace_grant(&self, attempt: Uuid, remaining: Duration) -> Result<Workspaces> {
        self.remote
            .workspaces(attempt, remaining.min(self.git.limits.command_timeout))
            .await
    }
    pub async fn start_siblings(
        &self,
        attempt: Uuid,
        primary: &Path,
        remaining: Duration,
        required: bool,
    ) -> Result<()> {
        let deadline = Instant::now() + remaining;
        let plan = self.workspace_grant(attempt, remaining).await?;
        ensure!(
            required == plan.has_resources(),
            "workspace_required_mismatch: supplemental workspace response differs from sealed offer",
        );
        self.start_sibling_plan(attempt, primary, plan, false, deadline)
            .await
    }
    /// Records the verified identity of a primary restored from an
    /// authenticated bundle (`source`: the launch's repository, binding
    /// generation and exact commit), after checking the actual checkout is at
    /// that commit. A record from an earlier boot must be identical.
    pub async fn record_bundle_primary(
        &self,
        attempt: Uuid,
        primary: &Path,
        source: SourceIdentity,
    ) -> Result<()> {
        let (git, primary) = (self.git.clone(), primary.to_owned());
        blocking(move || {
            source.validate()?;
            ensure!(
                !record(&primary).exists(),
                "bundle primary cannot also be a node worktree"
            );
            let head = git
                .inspect_source_git(&primary, &["rev-parse", "HEAD"], None)
                .map_err(|_| anyhow::anyhow!("bundle primary checkout is not a Git checkout"))?;
            if head != source.checkout_head {
                return Err(SourceRevisionChanged {
                    approved: source,
                    checkout_head: head,
                }
                .into());
            }
            let wanted = BundlePrimary { attempt, source };
            match load_bundle_primary(&primary)? {
                Some(saved) => ensure!(
                    saved == wanted,
                    "bundle primary identity differs from the recorded source"
                ),
                None => write_record(&bundle_primary_path(&primary), &wanted)?,
            }
            Ok(())
        })
        .await
    }
    /// [`Node::start_siblings`] for a primary restored from an authenticated
    /// bundle: its children are joined to `source`, the identity the launch
    /// and bundle receipt verified, never to a grant the bundle cannot supply.
    pub async fn start_bundle_siblings(
        &self,
        attempt: Uuid,
        primary: &Path,
        source: SourceIdentity,
        remaining: Duration,
        required: bool,
    ) -> Result<()> {
        let deadline = Instant::now() + remaining;
        let plan = self.workspace_grant(attempt, remaining).await?;
        ensure!(
            required == plan.has_resources(),
            "workspace_required_mismatch: supplemental workspace response differs from sealed offer",
        );
        // Only children join the primary's identity; any other plan keeps the
        // ordinary bundle-home behaviour (services, history, plain siblings).
        if plan.has_children() {
            self.record_bundle_primary(attempt, primary, source.clone())
                .await?;
            plan.validate_for_primary(&source)?;
        }
        self.start_sibling_plan(attempt, primary, plan, false, deadline)
            .await
    }
    pub(crate) async fn start_sibling_plan(
        &self,
        attempt: Uuid,
        primary: &Path,
        plan: Workspaces,
        lfs: bool,
        deadline: Instant,
    ) -> Result<()> {
        if let Some(update) = &plan.submodule_pin_update_v1 {
            ensure!(
                update.attempt_id == attempt,
                "submodule pin update attempt differs from current attempt"
            );
        }
        // The primary may be a parent: only its authorized direct children
        // (exact path and gitlink OID) may appear as gitlinks in its tree.
        let bundle = load_bundle_primary(primary)?;
        if let Some(bundle) = &bundle {
            ensure!(
                bundle.attempt == attempt && !record(primary).exists(),
                "bundle primary record differs from current attempt"
            );
        }
        let primary_repository = if !lfs && record(primary).is_file() {
            let (git, primary, plan) = (self.git.clone(), primary.to_owned(), plan.clone());
            Some(
                blocking(move || {
                    let repository = NodeGit::open(&primary)?.grant.repository_id;
                    git.require_authorized_checkout(&primary, &plan.children_of(repository))?;
                    Ok(repository)
                })
                .await?,
            )
        } else if let Some(bundle) = &bundle {
            // A bundle primary: its actual HEAD, literal gitlinks, .gitmodules
            // blob and paths must be exactly the authorized children of the
            // verified source. LFS sources are validated by their own gate.
            let (git, path, plan) = (self.git.clone(), primary.to_owned(), plan.clone());
            let source = bundle.source.clone();
            blocking(move || {
                let head = git.inspect_source_git(&path, &["rev-parse", "HEAD"], None)?;
                ensure!(
                    head == source.checkout_head,
                    "bundle primary checkout differs from its verified commit"
                );
                let children = plan.children_of(source.repository_id);
                match lfs {
                    true => git.require_authorized_submodules(&path, &children),
                    false => git.require_authorized_checkout(&path, &children),
                }
            })
            .await?;
            Some(bundle.source.repository_id)
        } else {
            None
        };
        if !plan.has_resources() {
            ensure!(load(primary)? == plan, "sealed workspace plan disappeared");
            return Ok(());
        }
        if lfs {
            plan.require_hydration_supported()?;
        } else {
            plan.require_supported()?;
        }
        let (git, remote, primary) = (self.git.clone(), self.remote.clone(), primary.to_owned());
        blocking(move || {
            let path = plan_path(&primary);
            if path.exists() {
                ensure!(
                    load(&primary)? == plan,
                    "sealed sibling workspace plan changed"
                );
            } else {
                write_record(&path, &plan)?;
            }
            let updated_child = plan.submodule_pin_update_v1.as_ref().and_then(|u| {
                plan.workspaces
                    .iter()
                    .find(|p| p.submodule_v1.as_ref().is_some_and(|c| u.targets(c)))
                    .map(|p| p.project_id)
            });
            for entry in &plan.workspaces {
                if Some(entry.project_id) == updated_child {
                    continue;
                }
                let path = checkout_path(&primary, entry.project_id);
                // A read-only child is exactly its gitlink commit: a cold store
                // restores it from the authorized exact bundle.
                let tree = match (entry.access, &entry.submodule_v1) {
                    (Access::Read, Some(_)) => {
                        git.start_exact(&remote, &entry.git, attempt, &path)?
                    }
                    _ => git.start(&remote, &entry.git, attempt, &path)?,
                };
                ensure!(
                    tree.start == entry.checkout_head,
                    "sibling worktree revision differs"
                );
            }
            if lfs {
                for entry in &plan.workspaces {
                    if let Some(child) = &entry.submodule_v1 {
                        ensure!(
                            plan.workspaces
                                .iter()
                                .any(|p| p.git.repository_id == child.parent_repository_id)
                                || primary_repository.is_none()
                                || primary_repository == Some(child.parent_repository_id),
                            "submodule parent not authorized"
                        );
                    }
                }
            } else {
                // Each child is its own exact checkout at the gitlink OID, joined
                // only to a writable sibling or the primary that records it. Its own
                // LFS rules or gitlinks (nesting) are unsupported.
                for entry in &plan.workspaces {
                    if Some(entry.project_id) == updated_child {
                        continue;
                    }
                    let path = checkout_path(&primary, entry.project_id);
                    git.require_authorized_checkout(
                        &path,
                        &plan.children_of(entry.git.repository_id),
                    )?;
                    if let Some(child) = &entry.submodule_v1 {
                        ensure!(
                            plan.workspaces
                                .iter()
                                .any(|p| p.git.repository_id == child.parent_repository_id)
                                || primary_repository == Some(child.parent_repository_id),
                            "submodule parent not authorized"
                        );
                    }
                }
            }
            if let Some(update) = &plan.submodule_pin_update_v1 {
                let authority = pin_update::DeadlinePinAuthority {
                    expected: update,
                    deadline,
                };
                git.apply_pin_update(&remote, &primary, &plan, update, &authority)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn finish_siblings(
        &self,
        attempt: Uuid,
        primary: &Path,
        author: Option<GitAuthor>,
    ) -> Result<()> {
        self.finish_siblings_with_checkpoint(attempt, primary, author, None)
            .await
    }
    pub async fn finish_siblings_with_checkpoint(
        &self,
        attempt: Uuid,
        primary: &Path,
        author: Option<GitAuthor>,
        checkpoint_operation: Option<Uuid>,
    ) -> Result<()> {
        let plan = load(primary)?;
        let outputs: Vec<_> = plan
            .workspaces
            .iter()
            .filter(|entry| entry.access == Access::Write)
            .cloned()
            .collect();
        if outputs.is_empty() {
            return Ok(());
        }
        let (git, remote, primary) = (self.git.clone(), self.remote.clone(), primary.to_owned());
        let outputs = blocking(move || {
            let identity_path = primary.with_extension("workspace-result-operation.json");
            if identity_path.is_file() {
                let saved: Option<Uuid> = serde_json::from_slice(&std::fs::read(&identity_path)?)?;
                ensure!(
                    saved == checkpoint_operation,
                    "stored workspace result checkpoint differs"
                );
            } else {
                write_record(&identity_path, &checkpoint_operation)?;
            }
            let path = primary.with_extension("workspace-results.json");
            if path.is_file() {
                let saved: Vec<Output> = serde_json::from_slice(&std::fs::read(&path)?)?;
                ensure!(
                    saved.len() == outputs.len()
                        && saved.iter().zip(&outputs).all(|(result, entry)| {
                            result.project_id == entry.project_id
                                && result.repository_id == entry.git.repository_id
                        }),
                    "stored workspace results differ from approved projects"
                );
                return Ok(saved);
            }
            let mut results = Vec::with_capacity(outputs.len());
            let message = format!("AQ attempt {attempt}");
            for entry in outputs {
                ensure!(
                    entry.access == Access::Write && entry.submodule_v1.is_none(),
                    "read-only source cannot be uploaded as a writable one"
                );
                let tree = NodeGit::open(&checkout_path(&primary, entry.project_id))?;
                ensure!(
                    tree.attempt == attempt
                        && tree.start == entry.checkout_head
                        && tree.grant == entry.git
                        && tree.repository == git.repository(entry.git.repository_id),
                    "sibling checkout authority differs"
                );
                // Freeze each repository independently before staging or pushing. A
                // restarted sibling must not absorb edits made after a failed upload.
                let frozen_path = tree.path.with_extension("workspace-checkpoint.json");
                let source = entry.source_identity();
                let commit = if frozen_path.is_file() {
                    let saved: (Option<Uuid>, SourceIdentity, String) =
                        serde_json::from_slice(&std::fs::read(&frozen_path)?)?;
                    ensure!(
                        saved.0 == checkpoint_operation && saved.1 == source && oid(&saved.2),
                        "stored sibling checkpoint identity differs"
                    );
                    saved.2
                } else {
                    let pins = gitlinks::protected_source(&primary, entry.git.repository_id)?;
                    let commit = git
                        .commit_protected(
                            &tree.path,
                            &pins,
                            &message,
                            author.as_ref().map(GitAuthor::identity),
                        )?
                        .trim()
                        .to_owned();
                    write_record(&frozen_path, &(checkpoint_operation, &source, &commit))?;
                    commit
                };
                git.retain_lfs_range(
                    &remote,
                    &tree,
                    commit.trim(),
                    checkpoint_operation,
                    Some(entry.source_identity()),
                    entry.access,
                )?;
                let result = if commit.trim() == tree.start {
                    Checkpoint::Unchanged { head: tree.start }
                } else if git.task_ref_at(&remote, &tree, commit.trim())? {
                    Checkpoint::Pushed {
                        head: commit.trim().to_owned(),
                    }
                } else {
                    let lease = format!(
                        "--force-with-lease={}:{}",
                        tree.grant.task_ref,
                        tree.grant.lease.as_deref().unwrap_or_default()
                    );
                    match git.push(
                        &remote,
                        (&tree).into(),
                        &lease,
                        &tree.grant.task_ref,
                        commit.trim().to_owned(),
                    )? {
                        Pushed::Pushed { commit, .. } => Checkpoint::Pushed { head: commit },
                        Pushed::Conflict => Checkpoint::Conflict { head: None },
                    }
                };
                results.push(Output {
                    project_id: entry.project_id,
                    repository_id: entry.git.repository_id,
                    result,
                });
            }
            write_record(&path, &results)?;
            Ok(results)
        })
        .await?;
        self.remote
            .workspace_result(
                attempt,
                &outputs,
                checkpoint_operation,
                self.git.limits.command_timeout,
            )
            .await
    }

    pub async fn end_siblings(&self, primary: &Path) -> Result<()> {
        let plan = load(primary)?;
        if !plan.has_resources() {
            return Ok(());
        }
        let mut retained = false;
        for entry in plan.workspaces {
            let path = checkout_path(primary, entry.project_id);
            if path.with_extension("lfs-journal.json").exists() {
                retained = true;
                continue;
            }
            if record(&path).is_file() {
                self.end(path).await?;
            }
        }
        if retained {
            return Ok(());
        }
        for path in [
            primary.with_extension("projects"),
            primary.with_extension("snapshots"),
        ] {
            if path.is_dir() {
                std::fs::remove_dir_all(path)?;
            }
        }
        for path in [
            plan_path(primary),
            bundle_primary_path(primary),
            pin_update::journal_path(primary),
            primary.with_extension("workspace-results.json"),
            primary.with_extension("workspace-result-operation.json"),
        ] {
            if path.is_file() {
                std::fs::remove_file(path)?;
            }
        }
        Ok(())
    }
}
