//! Native-only source collection and actual Git ownership. No Prepare gate.
use super::*;
use crate::native::journal::SourceDownload;
use crate::source::{GitClient, Workspace};
use aq_worker_protocol::TransferManifest;
#[path = "hydration/download.rs"]
mod download;
#[path = "hydration/receipts.rs"]
mod receipts;
use receipts::SourceReceipts;
use serde_json::{Value, json};
#[path = "hydration/files.rs"]
pub(crate) mod files;
/// Fresh local source proof. Prepare must join it with the original inputs.
pub struct HydratedWorkspace {
    workspace: Workspace,
    manifest: TransferManifest,
    attempt: Uuid,
    binding: aq_session_protocol::LaunchBinding,
    observed_ns: u64,
    deadline_ns: u64,
    /// None for a worktree of the node's repository.
    _stage_owner: Option<Arc<files::Staging>>,
    git: GitClient,
    _lfs: Option<aq_node_git::lfs::HydratedLfsSources>,
}
impl HydratedWorkspace {
    pub(super) fn revalidate(&self, journal: &Journal) -> Result<()> {
        self.revalidate_until(journal, self.deadline_ns)
    }
    // The durable execution owner supplies its own deadline and rechecks local Git.
    pub(super) fn revalidate_execution(&self, journal: &Journal, deadline: u64) -> Result<()> {
        self.revalidate_until(journal, deadline)
    }
    fn revalidate_until(&self, journal: &Journal, deadline: u64) -> Result<()> {
        ensure!(boot_ns()? < deadline, "native source proof expired");
        let a = journal
            .state()
            .attempts
            .get(&self.attempt)
            .context("source attempt absent")?;
        let s = a.source.as_ref().context("source owner absent")?;
        ensure!(
            aq_node_git::workspaces::load(&self.workspace.path)?.has_resources()
                == a.reservation.workspace_required,
            "workspace_required_mismatch: frozen supplemental checkout absent or changed",
        );
        ensure!(
            self.binding == a.reservation.offer.offered.offer.binding
                && s.manifest.as_ref() == Some(&self.manifest),
            "source join association"
        );
        if let Some(plan) = &s.workspace_grant {
            ensure!(
                aq_node_git::workspaces::load(&self.workspace.path)? == *plan,
                "source workspace grant differs from durable original"
            );
            plan.require_hydration_supported()?;
            aq_node_git::pin_update::require_applied(&self.workspace.path, plan)?;
            if plan.required_features().contains("lfs_v1") {
                self._lfs
                    .as_ref()
                    .context("LFS hydration proof absent")?
                    .revalidate(&self.workspace.path)?;
            }
        }
        let Some(stage) = &self._stage_owner else {
            ensure!(
                s.worktree_path() == Some(&self.workspace.path) && self.workspace.path.is_dir(),
                "source worktree absent"
            );
            return Ok(());
        };
        stage.verify(&self.manifest)?;
        let retention = self.git.exchange(
            &s.operations
                .get("retention")
                .context("retention intent absent")?
                .request,
        )?;
        let inspect = self.git.exchange(
            &s.operations
                .get("workspace")
                .context("workspace intent absent")?
                .request,
        )?;
        let imported = s
            .operations
            .get("import")
            .and_then(|o| o.result.as_ref())
            .context("import receipt absent")?;
        let created = s
            .operations
            .get("create")
            .and_then(|o| o.result.as_ref())
            .context("workspace receipt absent")?;
        ensure!(
            serde_json::to_value(&self.workspace)?
                == serde_json::to_value(serde_json::from_value::<Workspace>(created.clone())?)?,
            "workspace owner changed"
        );
        SourceReceipts {
            imported,
            created,
            retention: &retention,
            inspect: &inspect,
        }
        .verify(&self.git, s)?;
        ensure!(boot_ns()? < deadline, "source join expired");
        Ok(())
    }
    pub(super) fn git(&self) -> &GitClient {
        &self.git
    }
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }
    pub fn attempt_id(&self) -> Uuid {
        self.attempt
    }
    pub fn binding(&self) -> &aq_session_protocol::LaunchBinding {
        &self.binding
    }
    pub fn observed_ns(&self) -> u64 {
        self.observed_ns
    }
    pub fn deadline_ns(&self) -> u64 {
        self.deadline_ns
    }
    pub fn manifest(&self) -> &TransferManifest {
        &self.manifest
    }
}
/// The commit the attempt's checkout starts from: the task branch head its
/// grant leases, or the grant's base when the branch does not exist yet. The
/// source plan recorded at `begin_source` carries no grant on a first
/// hydration, so it cannot name a leased head.
fn checkout_head(grant: &aq_node_git::Grant) -> &str {
    grant.lease.as_deref().unwrap_or(&grant.base)
}
impl InputPipeline {
    #[cfg(test)]
    pub(crate) async fn test_reserve_lfs_bytes(&self, id: Uuid, bytes: u64) -> Result<()> {
        self.storage(move |owner| owner.journal.reserve_lfs_bytes(id, bytes))
            .await
    }
    input_entries! { hydrate_source_context(spec: VerifiedArtifact, git: GitClient) -> HydratedWorkspace {
        hydrate_source: Legacy(Preparation),
        hydrate_source_phase: Phase(super::Phase),
        hydrate_source_refresh: Refresh(super::Refresh)
    } }
    async fn hydrate_source_context(
        &self,
        InputAttempt { id, preparation }: InputAttempt,
        spec: VerifiedArtifact,
        git: GitClient,
    ) -> Result<HydratedWorkspace> {
        let attempt = SourceHydration {
            pipeline: self,
            id,
            preparation,
            git,
        };
        attempt.collect(spec).await
    }
}

struct SourceHydration<'a> {
    pipeline: &'a InputPipeline,
    id: Uuid,
    preparation: InputContext,
    git: GitClient,
}
impl SourceHydration<'_> {
    async fn storage<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let id = self.id;
        let observed = self.preparation.clone();
        self.pipeline
            .storage(move |owner| {
                observed.check(&owner.journal, id)?;
                action(&mut owner.journal)
            })
            .await
    }
    async fn collect(self, spec: VerifiedArtifact) -> Result<HydratedWorkspace> {
        let _bulk = self
            .pipeline
            .bulk_slots
            .clone()
            .try_acquire_owned()
            .context("native source bulk lane overloaded")?;
        let id = self.id;
        let local = self.git.clone();
        let plan = self
            .storage(move |journal| journal.begin_source(id, &spec, &local))
            .await?;
        let deadline = plan
            .preparation
            .deadline_ns()
            .min(self.preparation.deadline_ns());
        let workspace_required = self
            .storage(move |journal| {
                Ok(journal.state().attempts[&id].reservation.workspace_required)
            })
            .await?;
        ensure!(
            !workspace_required || self.git.node.is_some(),
            "workspace_required: supplemental task resources need node Git configured",
        );
        let grant = self.grant(deadline).await?;
        if let Some(current) = &grant {
            ensure!(plan.ranges == 0, "git grant differs from source plan");
            plan.grant_task(current)
                .context("git grant differs from source plan")?;
        }
        ensure!(
            plan.git_grant
                .as_ref()
                .is_none_or(|original| grant.as_ref() == Some(original)),
            "recorded node worktree requires a git grant matching the original"
        );
        if let Some(original) = grant.clone() {
            self.storage(move |journal| journal.source_git_grant(id, original))
                .await?;
        }
        if let Some(node) = &self.git.node {
            let remaining = deadline
                .checked_sub(boot_ns()?)
                .context("source preparation expired")?;
            let supplemental = node
                .workspace_grant(id, std::time::Duration::from_nanos(remaining))
                .await?;
            self.storage(move |journal| journal.source_workspace_grant(id, supplemental))
                .await?;
        }
        let client = self.pipeline.client.fetch_until(deadline);
        let (manifest, maximum_range) = client
            .source_status_with_range(
                self.preparation.binding(),
                plan.admission(),
                plan.manifest.as_ref(),
            )
            .await?;
        let copy = manifest.clone();
        self.storage(move |journal| journal.source_manifest(id, copy, maximum_range))
            .await?;
        if let (Some(node), Some(grant)) = (&self.git.node, grant) {
            let head = checkout_head(&grant).to_owned();
            let workspace = self.checkout((node, grant), &plan, &manifest).await?;
            let lfs = self
                .prepare_lfs(
                    node,
                    &workspace,
                    (&plan, &head),
                    &manifest,
                    deadline,
                    workspace_required,
                )
                .await?;
            let observed_ns = boot_ns()?;
            ensure!(observed_ns < deadline, "native source proof expired");
            return Ok(HydratedWorkspace {
                workspace,
                manifest,
                attempt: id,
                binding: self.preparation.binding().clone(),
                observed_ns,
                deadline_ns: deadline,
                _stage_owner: None,
                _lfs: lfs,
                git: self.git,
            });
        }
        ensure!(
            plan.worktree_path().is_none(),
            "recorded node worktree requires a git grant"
        );
        let stage = self.open_stage(&plan, &manifest).await?;
        self.download((&client, deadline), &manifest, &stage)
            .await?;
        let reserve = self.lfs_reservation();
        let project_id = plan.admission().project_id;
        let mut hydrated = self.complete_bundle(manifest, stage).await?;
        if let Some(node) = hydrated.git.node.clone() {
            // No node Git grant: the primary is the authenticated retained
            // bundle. Its children join the identity the launch and bundle
            // receipts verified (repository, binding generation, exact commit).
            let source = &hydrated.manifest.source;
            let source = aq_node_git::workspaces::SourceIdentity {
                repository_id: source.repository_id,
                binding_generation: source.binding_generation,
                checkout_head: source.base.hex.clone(),
            };
            hydrated._lfs = start_bundle_siblings(
                &node,
                aq_node_git::lfs::LfsPreparation {
                    attempt: id,
                    project_id,
                    primary: hydrated.workspace.path.clone(),
                    source,
                    remaining: std::time::Duration::ZERO,
                    required: workspace_required,
                },
                deadline,
                reserve,
            )
            .await?;
        }
        Ok(hydrated)
    }
    /// Reserves native disk for LFS objects under this attempt's input owner.
    fn lfs_reservation(
        &self,
    ) -> impl FnOnce(&aq_node_git::lfs::LfsUsage) -> Result<()> + Send + 'static {
        let id = self.id;
        let owned = self.pipeline.owned.clone();
        let storage_slots = self.pipeline.storage_slots.clone();
        let observed = self.preparation.clone();
        move |usage| {
            let extra = usage.required_disk_bytes(0)?;
            tracing::info!(attempt_id=%id, unique_cache_bytes=usage.unique_cache_bytes,
                working_bytes=usage.working_bytes, sandbox_expansion_bytes=usage.sandbox_expansion_bytes,
                "native LFS disk reservation");
            let _permit = storage_slots
                .try_acquire_owned()
                .context("native input storage lane overloaded")?;
            let mut owner = owned
                .lock()
                .map_err(|_| anyhow::anyhow!("native input storage poisoned"))?;
            observed.check(&owner.journal, id)?;
            owner.journal.reserve_lfs_bytes(id, extra)
        }
    }
    async fn prepare_lfs(
        &self,
        node: &aq_node_git::Node,
        workspace: &Workspace,
        (plan, checkout_head): (&SourceDownload, &str),
        manifest: &TransferManifest,
        deadline: u64,
        required: bool,
    ) -> Result<Option<aq_node_git::lfs::HydratedLfsSources>> {
        node.prepare_workspace_sources(
            aq_node_git::lfs::LfsPreparation {
                attempt: self.id,
                project_id: plan.admission().project_id,
                primary: workspace.path.clone(),
                source: aq_node_git::workspaces::SourceIdentity {
                    repository_id: manifest.source.repository_id,
                    binding_generation: manifest.source.binding_generation,
                    checkout_head: checkout_head.to_owned(),
                },
                remaining: std::time::Duration::from_nanos(
                    deadline
                        .checked_sub(boot_ns()?)
                        .context("LFS preparation expired")?,
                ),
                required,
            },
            self.lfs_reservation(),
        )
        .await
    }
    async fn grant(&self, deadline: u64) -> Result<Option<aq_node_git::Grant>> {
        let Some(node) = &self.git.node else {
            return Ok(None);
        };
        let remaining = deadline
            .checked_sub(boot_ns()?)
            .context("source preparation expired")?;
        node.grant(self.id, std::time::Duration::from_nanos(remaining))
            .await
    }
    async fn checkout(
        &self,
        checkout: (&aq_node_git::Node, aq_node_git::Grant),
        plan: &SourceDownload,
        manifest: &TransferManifest,
    ) -> Result<Workspace> {
        let (node, grant) = checkout;
        let id = self.id;
        plan.grant_task(&grant)
            .context("git grant differs from source plan")?;
        ensure!(
            plan.ranges == 0
                && grant.repository_id == manifest.source.repository_id
                && grant.base == manifest.source.base.hex,
            "git grant differs from source plan"
        );
        let path = self.git.root().join("worktrees").join(id.to_string());
        let author = self
            .pipeline
            .storage(move |owner| {
                Ok(owner.journal.state().attempts[&id]
                    .reservation
                    .git_author
                    .clone())
            })
            .await?;
        node.start_as(id, path.clone(), grant, author).await?;
        let worktree = path.clone();
        self.storage(move |journal| journal.source_worktree(id, worktree))
            .await?;
        Ok(Workspace {
            workspace_id: id,
            generation: 1,
            path,
        })
    }
}

async fn start_bundle_siblings(
    node: &aq_node_git::Node,
    mut request: aq_node_git::lfs::LfsPreparation,
    deadline: u64,
    reserve: impl FnOnce(&aq_node_git::lfs::LfsUsage) -> Result<()> + Send + 'static,
) -> Result<Option<aq_node_git::lfs::HydratedLfsSources>> {
    request.remaining = std::time::Duration::from_nanos(
        deadline
            .checked_sub(boot_ns()?)
            .context("sibling workspace preparation expired")?,
    );
    let lfs = node
        .prepare_bundle_workspace_sources(request, reserve)
        .await?;
    ensure!(
        boot_ns()? < deadline,
        "sibling workspace preparation expired"
    );
    Ok(lfs)
}

#[cfg(test)]
mod checkout_head_tests {
    #[test]
    fn a_leased_task_branch_is_the_lfs_checkout_head() {
        let mut grant = aq_node_git::Grant {
            endpoint: "/v1/git/r".into(),
            repository_id: uuid::Uuid::from_u128(1),
            base: "b".repeat(40),
            task_ref: "refs/heads/aq/t".into(),
            lease: None,
            update_from_main: false,
            allow_merge: false,
            optional_history: false,
            branches: Default::default(),
        };
        assert_eq!(super::checkout_head(&grant), "b".repeat(40));
        grant.lease = Some("c".repeat(40));
        assert_eq!(super::checkout_head(&grant), "c".repeat(40));
    }
}
