//! Shared stopped-sandbox salvage fixture for journal and recovery scenarios.
use super::*;
use crate::backend::{CreateRequest, FakeBackend, Ownership, PlacementBackend, TemplateDigest};
use crate::native::result::history::ResultHistory;

const CONTAINER_ID: &str = "test-container-id";

/// Keeps the same stopped sandbox and staging identity across recovery retries.
pub(crate) struct StoppedArchive {
    backend: FakeBackend,
    sandbox: SandboxIdentity,
    sandboxes: Vec<SandboxIdentity>,
}

impl StoppedArchive {
    pub(crate) async fn new(h: &ResultHistory) -> Self {
        let aq_session_protocol::SessionIdentity::Remote {
            node_id,
            boot_id,
            attempt_id,
            ..
        } = h.scope.binding.launch.session
        else {
            panic!("remote result scope required");
        };
        let mut backend = FakeBackend::default();
        let template = TemplateDigest::parse(format!("sha256:{}", "1".repeat(64))).unwrap();
        let owner = Ownership {
            node_id,
            boot_id,
            attempt_id,
        };
        let request = CreateRequest::new(owner, template, 1 << 40, vec![]);
        let sandbox = backend.create(&request).await.unwrap();
        let material = crate::backend::PrivateMaterial::new(b"fixture".to_vec());
        backend
            .deliver_private_material(&sandbox, material)
            .await
            .unwrap();
        backend.start_runner(&sandbox).await.unwrap();
        let running = stopped_sandboxes(&mut backend, node_id, attempt_id).await;
        assert!(running.unwrap().is_empty() && backend.stop(&sandbox).await.is_confirmed());
        let other = stopped_sandboxes(&mut backend, node_id, Uuid::new_v4()).await;
        assert!(other.unwrap().is_empty());
        let sandboxes = stopped_sandboxes(&mut backend, node_id, attempt_id)
            .await
            .unwrap();
        if driver::staging::phase(&h.scope.workspace.path, &sandbox, Some(CONTAINER_ID)).is_err() {
            driver::staging::record(
                &h.scope.workspace.path,
                &sandbox,
                CONTAINER_ID,
                driver::staging::Phase::Started,
            )
            .unwrap();
        }

        Self {
            backend,
            sandbox,
            sandboxes,
        }
    }

    pub(crate) async fn claim(
        &mut self,
        h: &ResultHistory,
        archive: impl AsyncFnOnce(&SandboxIdentity) -> Result<Vec<TreeEntry>>,
    ) -> Result<Result<local::Submission, &'static str>> {
        let restart = (aq_protocol::HandoffReason::Restart, None);
        let result =
            salvage_claim(h, restart, (&self.sandboxes, Some(CONTAINER_ID)), archive).await;
        let retained = self.backend.inspect(&self.sandbox).await.unwrap();
        assert_eq!(retained.sandbox, self.sandbox);
        assert_eq!(retained.state, SandboxState::Stopped);
        result
    }
}

pub(crate) async fn claim_archive(
    h: &ResultHistory,
    archive: impl AsyncFnOnce(&SandboxIdentity) -> Result<Vec<TreeEntry>>,
) -> Result<Result<local::Submission, &'static str>> {
    StoppedArchive::new(h).await.claim(h, archive).await
}
