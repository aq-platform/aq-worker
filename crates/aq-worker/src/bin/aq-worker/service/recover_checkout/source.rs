use super::*;
use aq_node_service::ManagedCheckout;
use aq_worker::{
    native::{
        journal::Attempt,
        result::history::{ResultHistory, ScopeRecord},
    },
    source::GitClient,
};
use aq_worker_protocol::{
    SourceBinding,
    retained_git::{Checkpoint, PendingGitOperation, Workspace},
};
use serde_json::{Value, json};

pub(super) enum Source {
    Linked,
    Managed(ManagedSource),
}

#[derive(Clone)]
pub(super) struct ManagedSource {
    workspace: Workspace,
    binding: SourceBinding,
    allocation: Value,
}

impl Source {
    pub(super) fn recorded(root: &Path, attempt: &Attempt, scope: &ScopeRecord) -> Result<Self> {
        let offer = &attempt.reservation.offer.offered.offer;
        let source = attempt.source.as_ref().context("source scope absent")?;
        ensure!(
            scope.binding.launch == offer.binding
                && source.root == root
                && scope.managed_root == root
                && &scope.source == source.binding()?,
            "checkout differs from the original source binding or slot generation"
        );
        let workspace = &scope.workspace;
        if let Some(path) = &source.worktree {
            let id = offer.binding.attempt_id;
            ensure!(
                path == &workspace.path
                    && *path == root.join("worktrees").join(id.to_string())
                    && workspace.workspace_id == id
                    && workspace.generation == 1,
                "linked checkout differs from the recorded source"
            );
            return Ok(Self::Linked);
        }
        let allocation = source
            .operations
            .get("workspace")
            .and_then(|op| op.result.as_ref())
            .context("recorded workspace inspection absent")?;
        let create = source
            .operations
            .get("create")
            .context("recorded workspace creation absent")?;
        Ok(Self::Managed(ManagedSource::recorded(
            root,
            workspace,
            &scope.source,
            create,
            allocation,
        )?))
    }

    pub(super) async fn verify(
        &self,
        git: &GitClient,
        history: &ResultHistory,
        task: Uuid,
        head: &str,
    ) -> Result<Option<ManagedCheckout>> {
        let scope = &history.scope;
        match self {
            Self::Linked => {
                git.node
                    .as_ref()
                    .context("node Git required for the linked checkout")?
                    .verify_checkout(
                        scope.binding.launch.attempt_id,
                        scope.workspace.path.clone(),
                        scope.source.repository_id,
                        format!("refs/heads/aq/{task}"),
                        head.to_owned(),
                    )
                    .await?;
                Ok(None)
            }
            Self::Managed(source) => {
                let source = source.clone();
                let git = git.clone();
                let checkpoint = history.source.checkpoint.clone();
                let head = head.to_owned();
                let verified = tokio::task::spawn_blocking(move || {
                    source.verify(&git, checkpoint.as_ref(), &head)
                })
                .await??;
                Ok(Some(verified))
            }
        }
    }
}

impl ManagedSource {
    pub(super) fn recorded(
        root: &Path,
        workspace: &Workspace,
        binding: &SourceBinding,
        create: &PendingGitOperation,
        inspection: &Value,
    ) -> Result<Self> {
        let created = create
            .result
            .as_ref()
            .context("workspace creation receipt absent")?;
        ensure!(
            inspection.get("workspace") == Some(created)
                && created["allocating_operation"] == json!(create.operation_id)
                && inspection["head"] == json!(binding.base)
                && inspection["clean"] == true,
            "recorded workspace inspection differs from its admitted allocation"
        );
        ensure!(
            workspace.path
                == root
                    .join("workspaces")
                    .join(workspace.workspace_id.to_string())
                && created["workspace_id"] == json!(workspace.workspace_id)
                && created["generation"] == workspace.generation
                && created["path"] == json!(workspace.path)
                && created["repository_id"] == json!(binding.repository_id)
                && created["binding_generation"] == binding.binding_generation
                && created["base"] == binding.base.hex
                && created["lifecycle"] == "active",
            "managed checkout differs from the recorded source"
        );
        Ok(Self {
            workspace: workspace.clone(),
            binding: binding.clone(),
            allocation: created.clone(),
        })
    }

    pub(super) fn verify(
        &self,
        git: &GitClient,
        checkpoint: Option<&Checkpoint>,
        head: &str,
    ) -> Result<ManagedCheckout> {
        let mut workspace = self.workspace.clone();
        let mut allocation = self.allocation.clone();
        let mut expected = self.binding.base.clone();
        expected.hex = head.to_owned();
        if let Some(checkpoint) = checkpoint {
            // Only a completed checkpoint in this result journal can explain a newer generation.
            ensure!(
                workspace.workspace_id == checkpoint.workspace_id
                    && checkpoint.workspace_generation >= workspace.generation
                    && checkpoint.source == expected,
                "stopped checkpoint differs from the retained workspace generation or head"
            );
            workspace.generation = checkpoint.workspace_generation;
            allocation["generation"] = json!(workspace.generation);
            allocation["last_checkpoint"] = json!(checkpoint.retention_handle);
        }
        git.verify_retained_workspace(&self.binding, &workspace, &allocation, &expected)?;
        Ok(ManagedCheckout {
            workspace_id: workspace.workspace_id,
            repository_id: self.binding.repository_id,
        })
    }
}
