//! Release only an explicitly refused admission, never an uncertain execution.
use super::*;
use crate::source::{GitAction, GitClient, Workspace};

impl InputPipeline {
    pub(crate) async fn release_admission_race(&self, id: Uuid, git: GitClient) -> Result<()> {
        let state = self.snapshot().await?;
        let Some(a) = state.attempts.get(&id) else {
            return Ok(());
        };
        ensure!(
            a.initial_grant.is_none()
                && a.phase_execution.is_none()
                && a.refresh_execution.is_none()
                && a.native_host.is_none()
                && a.result.is_none(),
            "admission race cannot release execution history"
        );
        self.retained
            .lock()
            .map_err(|_| anyhow::anyhow!("retained admission owner poisoned"))?
            .drop_refused_inputs(id);
        if let Some(source) = &a.source {
            if let Some(path) = &source.worktree {
                source.checkout_task(id)?;
                let node = git
                    .node
                    .as_ref()
                    .context("admission worktree owner absent")?;
                node.end_siblings(path).await?;
                node.end(path.clone()).await?;
            } else {
                let source = source.clone();
                let git = git.clone();
                let reservation = a.reservation.clone();
                self.storage(move |_| {
                    if let Some(created) = source.operations.get("create").and_then(|o| o.result.as_ref()) {
                        let workspace: Workspace = serde_json::from_value(created.clone())?;
                        git.validate_workspace(&workspace)?;
                        git.exchange(&GitAction::Retire {
                            workspace_id: workspace.workspace_id,
                            generation: workspace.generation,
                            head: source.binding()?.base.clone(),
                        }.request(source.binding()?, reservation.reservation_operation_id))?;
                    }
                    if let Some(imported) = source.operations.get("import").and_then(|o| o.result.as_ref()) {
                        let handle: Uuid = serde_json::from_value(imported["retention_handle"].clone())?;
                        let current = git.query(source.binding()?, "retention.inspect", serde_json::json!({"handle_id":handle,"limit":1}))?;
                        if current["state"] == "active" {
                            git.exchange(&GitAction::Release {
                                handle_id: handle,
                                generation: current["generation"].as_u64().context("retention generation absent")?,
                                refs: serde_json::from_value(current["refs"].clone())?,
                            }.request(source.binding()?, reservation.accept_operation_id))?;
                        }
                    }
                    if let Some(manifest) = &source.manifest {
                        let marker = serde_json::to_vec(&serde_json::json!({
                            "schema_version":1,"attempt":id,"spec":source.spec_artifact,"manifest":manifest
                        }))?;
                        hydration::files::Staging::open(git.root(), manifest, &marker)?.release_admission_race()?;
                    }
                    Ok(())
                }).await?;
            }
        }
        let retained = self.retained.clone();
        let launch = self.launch.clone();
        self.storage(move |owner| {
            let mut retained = retained
                .lock()
                .map_err(|_| anyhow::anyhow!("retained admission owner poisoned"))?;
            if let Some(a) = owner.journal.state().attempts.get(&id) {
                for download in a.material_downloads.values() {
                    if let Some(receipt) = download.receipt()? {
                        owner.materials.release_admission_race(&receipt)?;
                    }
                }
            }
            // Persist release before freeing either process-local admission membership.
            owner.journal.release_admission_race(id)?;
            retained.release_admission_race(id);
            launch.release_admission_race(id)?;
            Ok(())
        })
        .await
    }
}
