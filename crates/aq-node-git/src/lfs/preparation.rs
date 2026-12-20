//! Native preparation keeps cache leases alive through sandbox placement.
use super::*;
use crate::workspaces::{SourceIdentity, WorkspaceSourceRequest};

pub struct LfsPreparation {
    pub attempt: Uuid,
    pub project_id: Uuid,
    pub primary: PathBuf,
    pub source: SourceIdentity,
    pub remaining: Duration,
    pub required: bool,
}
impl Node {
    pub async fn prepare_workspace_sources(
        &self,
        request: LfsPreparation,
        reserve: impl FnOnce(&LfsUsage) -> Result<()> + Send + 'static,
    ) -> Result<Option<HydratedLfsSources>> {
        let LfsPreparation {
            attempt,
            project_id,
            primary,
            source,
            remaining,
            required,
        } = request;
        let deadline = std::time::Instant::now()
            .checked_add(remaining)
            .context("LFS deadline overflow")?;
        let plan = self.workspace_grant(attempt, remaining).await?;
        ensure!(
            required == plan.has_resources(),
            "workspace_required_mismatch: source plan differs"
        );
        if !plan.required_features().contains("lfs_v1") {
            self.start_siblings(attempt, &primary, remaining, required)
                .await?;
            return Ok(None);
        }
        plan.validate_for_project(project_id, &source)?;
        plan.require_hydration_supported()?;
        let grant = self
            .grant(attempt, remaining)
            .await?
            .context("LFS primary grant absent")?;
        ensure!(
            grant.repository_id == source.repository_id
                && grant.lease.as_ref().unwrap_or(&grant.base) == &source.checkout_head,
            "LFS primary grant identity differs"
        );
        self.start_sibling_plan(attempt, &primary, plan.clone(), true, deadline)
            .await?;
        let transport = crate::transport::lfs::LfsTransport {
            remote: self.remote.clone(),
            attempt,
            plan: plan.clone(),
            grant,
            deadline,
            runtime: tokio::runtime::Handle::current(),
        };
        let git = self.git.clone();
        blocking(move || {
            git.hydrate_workspace_sources_with_budget(
                WorkspaceSourceRequest {
                    attempt,
                    project_id,
                    primary: &primary,
                    source: &source,
                    plan: &plan,
                },
                &transport,
                &transport,
                &transport,
                reserve,
            )
            .map(Some)
        })
        .await
    }
}
