//! Shared stopped-sandbox salvage fixture for journal and recovery scenarios.
use super::*;
use crate::backend::{CreateRequest, FakeBackend, Ownership, PlacementBackend, TemplateDigest};
use crate::native::result::history::{ResultHistory, StorageStage};
use aq_agent_client::completion::storage::{ChannelStorage, RetainedSubmissionError};
use std::{fs, os::unix::fs::PermissionsExt};

const CONTAINER_ID: &str = "test-container-id";

pub(super) fn salvage_workspace() -> (tempfile::TempDir, ResultHistory) {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let work = dir.path().join("work");
    fs::create_dir(&work).unwrap();
    let kept = work.join("kept.txt");
    fs::write(&kept, b"base").unwrap();
    // Match the fake archive's mode so the host umask cannot add a change.
    fs::set_permissions(&kept, fs::Permissions::from_mode(0o644)).unwrap();
    let mut h = crate::native::result::tests::history();
    h.scope.workspace.path = work;
    h.scope.root = dir.path().join("empty-outbox");
    let storage = ChannelStorage::create(&h.scope.root, &h.scope.workspace.path).unwrap();
    h.scope.storage = StorageStage::Ready {
        pins: storage.pins().clone(),
        recorded_revision: h.scope.recorded_revision + 1,
    };
    (dir, h)
}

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
    ) -> Result<Result<local::Submission, Hold>> {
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
) -> Result<Result<local::Submission, Hold>> {
    StoppedArchive::new(h).await.claim(h, archive).await
}

#[tokio::test]
async fn salvage_retries_a_busy_writer_and_replays_the_exact_submission() {
    let (_dir, mut h) = salvage_workspace();
    let (_channel, original) = crate::native::result::tests::pending_submission(&mut h);
    let spool = h.scope.root.join(local::SUBMISSIONS_DIRECTORY);
    let pending = spool.join(local::SUBMISSION_FILE);
    let original_bytes = fs::read(&pending).unwrap();
    let writer = fs::File::open(spool.join(local::WRITER_LOCK_FILE)).unwrap();
    fs2::FileExt::try_lock_exclusive(&writer).unwrap();
    let mut stopped = StoppedArchive::new(&h).await;
    for _ in 0..4 {
        let Err(error) = stopped.claim(&h, refuse_archive).await else {
            panic!("a busy writer must leave salvage pending");
        };
        assert!(matches!(
            error.downcast_ref::<RetainedSubmissionError>(),
            Some(RetainedSubmissionError::WriterBusy)
        ));
        assert_eq!(error.to_string(), "result outbox writer lock is busy");
        assert!(fs::read(&pending).unwrap() == original_bytes);
        assert!(!h.scope.root.join(local::ACK_FILE).exists());
        assert!(h.claim.is_none() && h.report.is_none());
    }
    fs2::FileExt::unlock(&writer).unwrap();
    for _ in 0..2 {
        let replay = stopped
            .claim(&h, async |_| Ok(vec![]))
            .await
            .unwrap()
            .unwrap();
        assert!(replay == original);
        assert!(local::encode(&replay).unwrap() == original_bytes);
    }
}

#[tokio::test]
async fn salvage_holds_missing_or_replaced_outbox_custody() {
    let (_dir, mut h) = salvage_workspace();
    let (channel, original) = crate::native::result::tests::pending_submission(&mut h);
    let mut stopped = StoppedArchive::new(&h).await;
    let root = &h.scope.root;
    let spool = root.join(local::SUBMISSIONS_DIRECTORY);
    let writer = spool.join(local::WRITER_LOCK_FILE);
    let moved = channel.path().join("retained-original");
    for member in [root, &spool, &writer] {
        fs::rename(member, &moved).unwrap();
        assert_outbox_hold(&mut stopped, &h, "result_outbox_custody_unverified").await;
        fs::rename(&moved, member).unwrap();
    }
    fs::rename(root, &moved).unwrap();
    let replacement = ChannelStorage::create(root, &h.scope.workspace.path).unwrap();
    assert_outbox_hold(&mut stopped, &h, "result_outbox_custody_unverified").await;
    drop(replacement);
    fs::remove_dir_all(root).unwrap();
    fs::rename(&moved, root).unwrap();
    let pending = spool.join(local::SUBMISSION_FILE);
    assert!(fs::read(&pending).unwrap() == local::encode(&original).unwrap());

    h.scope.storage = StorageStage::Creating;
    assert_outbox_hold(&mut stopped, &h, "result_outbox_custody_unverified").await;
}

#[tokio::test]
async fn salvage_holds_invalid_outboxes_and_orphan_acknowledgments() {
    let (_dir, mut h) = salvage_workspace();
    let (_channel, original) = crate::native::result::tests::pending_submission(&mut h);
    let mut stopped = StoppedArchive::new(&h).await;
    let pending = h
        .scope
        .root
        .join(local::SUBMISSIONS_DIRECTORY)
        .join(local::SUBMISSION_FILE);
    let mut noncanonical = local::encode(&original).unwrap();
    noncanonical.push(b'\n');
    let mut foreign = original;
    foreign.binding.nonce = Uuid::new_v4();
    for (bytes, why) in [
        (vec![], "result_outbox_invalid"),
        (b"{".to_vec(), "result_outbox_invalid"),
        (noncanonical, "result_outbox_invalid"),
        (
            local::encode(&foreign).unwrap(),
            "result_outbox_custody_unverified",
        ),
    ] {
        fs::write(&pending, &bytes).unwrap();
        assert_outbox_hold(&mut stopped, &h, why).await;
        assert!(fs::read(&pending).unwrap() == bytes);
    }
    fs::remove_file(&pending).unwrap();
    for name in [local::ACK_FILE, "ack.pending"] {
        let ack = h.scope.root.join(name);
        fs::write(&ack, b"ack projection").unwrap();
        fs::set_permissions(&ack, fs::Permissions::from_mode(0o400)).unwrap();
        assert_outbox_hold(&mut stopped, &h, "result_outbox_custody_unverified").await;
        fs::remove_file(ack).unwrap();
    }
}

#[tokio::test]
async fn salvage_filters_credentials_from_a_pending_conclusion() {
    let (_dir, mut h) = salvage_workspace();
    let (_channel, mut original) = crate::native::result::tests::pending_submission(&mut h);
    let mut stopped = StoppedArchive::new(&h).await;
    let pending = h
        .scope
        .root
        .join(local::SUBMISSIONS_DIRECTORY)
        .join(local::SUBMISSION_FILE);
    for private in [
        format!("token=aqa_{}", "x".repeat(40)),
        format!("export T=sk-ant-oat01-{}", "Ab_9-".repeat(8)),
    ] {
        original.conclusion = local::Conclusion::new(private.clone()).unwrap();
        let bytes = local::encode(&original).unwrap();
        fs::write(&pending, &bytes).unwrap();
        let claim = stopped
            .claim(&h, async |_| Ok(vec![]))
            .await
            .unwrap()
            .unwrap();
        assert!(
            claim
                .conclusion
                .as_str()
                .starts_with("Handoff (node restart)")
        );
        assert!(!claim.conclusion.as_str().contains(&private));
        assert!(fs::read(&pending).unwrap() == bytes);
    }
}

/// Owner cancellation does not authorize copying a shaped entry, even when a
/// pending result already exists. Both trees are checked before either is applied.
#[tokio::test]
async fn owner_cancel_quarantine_preserves_both_trees_and_pending_result() {
    use driver::projects::{ProjectTree, apply, refuse_credentials};

    // These are synthetic shapes, assembled only in temporary test state.
    for (prefix, tail) in [("aqa_", 32), ("sk|ant|", 20)] {
        let shape = format!("{}{}", prefix.replace('|', "-"), "x".repeat(tail));
        let shaped = [
            TreeEntry::File {
                path: "fixture.txt".into(),
                mode: 0o644,
                data: shape.as_bytes().to_vec(),
            },
            TreeEntry::File {
                path: shape.clone(),
                mode: 0o644,
                data: b"harmless contents".to_vec(),
            },
            TreeEntry::Symlink {
                path: "fixture-link".into(),
                target: shape,
            },
        ];
        for entry in shaped {
            for in_sibling in [false, true] {
                let (_dir, mut h) = salvage_workspace();
                let (_channel, original) = crate::native::result::tests::pending_submission(&mut h);
                let pending = h
                    .scope
                    .root
                    .join(local::SUBMISSIONS_DIRECTORY)
                    .join(local::SUBMISSION_FILE);
                let pending_bytes = fs::read(&pending).unwrap();
                let sibling = tempfile::tempdir().unwrap();
                fs::write(sibling.path().join("kept.txt"), b"sibling base").unwrap();
                let changed = TreeEntry::File {
                    path: "kept.txt".into(),
                    mode: 0o644,
                    data: b"sandbox edit".to_vec(),
                };
                let mut primary = vec![changed.clone()];
                let mut siblings = vec![ProjectTree {
                    project: Uuid::new_v4(),
                    path: sibling.path().to_owned(),
                    target: "/aq/projects/fixture".into(),
                    entries: vec![changed],
                }];
                if in_sibling {
                    siblings[0].entries.push(entry.clone());
                } else {
                    primary.push(entry.clone());
                }
                let mut stopped = StoppedArchive::new(&h).await;
                for _ in 0..2 {
                    let archive = async |_: &SandboxIdentity| {
                        refuse_credentials(&primary, &siblings)?;
                        apply(&siblings)?;
                        Ok(primary.clone())
                    };
                    let held = salvage_claim(
                        &h,
                        (aq_protocol::HandoffReason::OwnerStop, None),
                        (&stopped.sandboxes, Some(CONTAINER_ID)),
                        archive,
                    )
                    .await
                    .unwrap();
                    assert_eq!(held.err(), Some(("credential_in_workspace", None)));
                    assert_eq!(
                        fs::read(h.scope.workspace.path.join("kept.txt")).unwrap(),
                        b"base"
                    );
                    assert_eq!(
                        fs::read(sibling.path().join("kept.txt")).unwrap(),
                        b"sibling base"
                    );
                    assert_eq!(fs::read_dir(&h.scope.workspace.path).unwrap().count(), 1);
                    assert_eq!(fs::read_dir(sibling.path()).unwrap().count(), 1);
                    assert!(fs::read(&pending).unwrap() == pending_bytes);
                    assert!(!h.scope.root.join(local::ACK_FILE).exists());
                    assert!(h.claim.is_none() && h.report.is_none());
                    let retained = stopped.backend.inspect(&stopped.sandbox).await.unwrap();
                    assert_eq!(retained.sandbox, stopped.sandbox);
                    assert_eq!(retained.state, SandboxState::Stopped);
                }
                // A clean synthetic tree can recover the exact pending result;
                // cancellation itself never grants an exception to the guard.
                primary.truncate(1);
                siblings[0].entries.truncate(1);
                let recovered = salvage_claim(
                    &h,
                    (aq_protocol::HandoffReason::OwnerStop, None),
                    (&stopped.sandboxes, Some(CONTAINER_ID)),
                    async |_| {
                        refuse_credentials(&primary, &siblings)?;
                        apply(&siblings)?;
                        Ok(primary.clone())
                    },
                )
                .await
                .unwrap()
                .unwrap();
                assert!(recovered == original);
                assert_eq!(
                    fs::read(h.scope.workspace.path.join("kept.txt")).unwrap(),
                    b"sandbox edit"
                );
                assert_eq!(
                    fs::read(sibling.path().join("kept.txt")).unwrap(),
                    b"sandbox edit"
                );
                assert!(fs::read(&pending).unwrap() == pending_bytes);
            }
        }
    }
}

async fn assert_outbox_hold(stopped: &mut StoppedArchive, h: &ResultHistory, why: &'static str) {
    let held = stopped.claim(h, refuse_archive).await.unwrap();
    assert_eq!(held.err(), Some((why, None)));
    assert!(h.claim.is_none() && h.report.is_none());
}

async fn refuse_archive(_: &SandboxIdentity) -> Result<Vec<TreeEntry>> {
    panic!("outbox recovery cannot read the sandbox archive until custody is verified")
}

#[tokio::test]
async fn streamed_large_recovery_replays_pending_result_without_another_attempt() {
    use aq_sandbox_archive::{tar::spool, workspace};
    let (dir, mut history) = salvage_workspace();
    let (_channel, original) = crate::native::result::tests::pending_submission(&mut history);
    let source = dir.path().join("stopped-tree");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("kept.txt"), b"edited").unwrap();
    fs::write(source.join("large.bin"), vec![b'z'; 256 * 1024]).unwrap();
    let captured = workspace::collect_streamed(&source).unwrap();
    let archive = spool::archive("work", &captured, &|_| 0).unwrap();
    let mut stopped = StoppedArchive::new(&history).await;
    let work = &history.scope.workspace.path;
    fs::write(work.join("deleted"), b"gone").unwrap();
    for retry in 0..2 {
        let entries = spool::read(archive.reopen().unwrap(), true, Some("work")).unwrap();
        if retry == 1 {
            assert!(workspace::sync_tree(work, &entries).unwrap().is_empty());
        }
        let replay = stopped
            .claim(&history, async |_| Ok(entries))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replay, original);
        assert!(!work.join("deleted").exists());
        assert_eq!(fs::read(work.join("kept.txt")).unwrap(), b"edited");
        let current = workspace::collect_streamed(work).unwrap();
        for (a, b) in captured.iter().zip(&current) {
            assert!(spool::same(a, b));
        }
        assert!(history.claim.is_none() && history.report.is_none());
    }
}
