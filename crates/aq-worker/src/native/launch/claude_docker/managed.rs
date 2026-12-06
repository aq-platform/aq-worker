use super::*;
use crate::{
    native::preparation::HydratedWorkspace,
    source::{GitClient, Workspace},
};
use aq_node_git::managed::ManagedGit;
use aq_sandbox_archive::{tar::TreeEntry, workspace};
use aq_worker_protocol::{SourceBinding, git_author::GitAuthor};
use std::sync::Weak;
use zeroize::Zeroizing;

#[derive(Clone)]
pub(super) enum SnapshotSource {
    Worktree(Arc<aq_node_git::Node>),
    Managed(Arc<ManagedRecording>),
}

pub(super) struct ManagedRecording {
    git: GitClient,
    executable: &'static Path,
    binding: SourceBinding,
    workspace: Workspace,
    root: RootGuard,
    allocation: serde_json::Value,
    entry: Weak<Entry>,
    tokens: Vec<Zeroizing<Vec<u8>>>,
}

#[derive(Debug)]
pub(super) struct Refused;
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("managed snapshot content refused")
    }
}
impl std::error::Error for Refused {}

impl SnapshotSource {
    pub(super) fn limit(&self, max: u64) -> u64 {
        match self {
            Self::Worktree(_) => max,
            Self::Managed(recording) => max.min(recording.git.workspace_byte_limit()),
        }
    }

    pub(super) fn select(
        input: &HydratedWorkspace,
        allocation: Option<serde_json::Value>,
        entry: &Arc<Entry>,
        launch: &HarnessLaunch,
    ) -> Result<Option<(Self, bool)>> {
        let git = input.git().clone();
        let workspace = input.workspace().clone();
        let Some(allocation) = allocation else {
            return Ok(git.node.map(|node| (Self::Worktree(node), false)));
        };
        let Some(executable) = aq_node_git::managed::available(&workspace.path) else {
            return Ok(None);
        };
        let tokens = if launch.harness.is_claude() {
            vec![launch.token.clone()]
        } else {
            aq_handoff_note::harness::codex_login_tokens(&launch.token)?
        };
        let root = RootGuard::open(&workspace.path, None)?;
        Ok(Some((
            Self::Managed(Arc::new(ManagedRecording {
                git,
                executable,
                binding: input.manifest().source.clone(),
                workspace,
                root,
                allocation,
                entry: Arc::downgrade(entry),
                tokens,
            })),
            true,
        )))
    }
}

impl ManagedRecording {
    pub(super) async fn record(
        self: Arc<Self>,
        entries: Vec<TreeEntry>,
        message: String,
        author: Option<GitAuthor>,
        guard: aq_agent_channel::CheckpointGuard,
    ) -> Result<String> {
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let tokens = self.tokens.iter().map(|token| token.as_slice()).collect();
            let secrets = aq_handoff_note::Secrets::of_tokens(tokens, []);
            if workspace::token_leak(&entries, message.as_bytes(), &secrets).is_some()
                || entries.iter().any(|entry| {
                    entry
                        .path()
                        .split('/')
                        .skip(1)
                        .any(|component| component.eq_ignore_ascii_case(".git"))
                })
            {
                return Err(Refused.into());
            }
            workspace::check_tree(&entries)?;
            self.verify_base()?;
            let base = &self.binding.base.hex;
            let path = &self.workspace.path;
            let git = ManagedGit::new(self.executable);
            let pending = git.snapshot(path, base, &message, author.as_ref(), |scratch| {
                workspace::sync_tree(scratch, &entries).map(drop)
            })?;
            self.verify_base()?;
            let entry = self
                .entry
                .upgrade()
                .context("managed snapshot lost its launch owner")?;
            // Stop takes the same lock when it closes the channel, before it
            // can produce the stopped proof that enables source capture.
            let physical = lock(&entry.physical)?;
            ensure!(
                !entry.stop.load(Ordering::SeqCst)
                    && matches!(physical.outcome, Outcome::Running)
                    && physical
                        .channel
                        .as_ref()
                        .is_some_and(|channel| !channel.is_closed()),
                "managed snapshot launch stopped before recording"
            );
            git.retain(path, base, pending)
        })
        .await?
    }

    fn verify_base(&self) -> Result<()> {
        self.root.verify()?;
        let head = self
            .git
            .checkpoint_head(&self.binding, &self.workspace, &self.allocation)?;
        ensure!(
            head == self.binding.base,
            "managed snapshot workspace HEAD changed"
        );
        Ok(())
    }
}
