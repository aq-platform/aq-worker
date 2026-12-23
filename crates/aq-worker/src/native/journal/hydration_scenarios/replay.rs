#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_native_pipeline_journals_every_external_intent_and_keeps_lost_import_id() {
    let (h, git) = checkout_fixture().await;
    git.mode.store(1, Ordering::SeqCst);
    assert!(hydrate(&h, &git.client).await.is_err());
    let first = h.pipeline().snapshot().await.unwrap();
    let imported = first.attempts[&h.id].source.as_ref().unwrap().operations["import"].clone();
    assert!(imported.result.is_none());
    assert!(
        !first.attempts[&h.id]
            .source
            .as_ref()
            .unwrap()
            .operations
            .contains_key("create")
    );
    let proof = hydrate(&h, &git.client).await.unwrap();
    assert_eq!(proof.attempt_id(), h.id);
    assert_eq!(proof.manifest().source.base.hex, "a".repeat(40));
    assert!(proof.workspace().path.exists());
    let calls = git.calls.lock().unwrap();
    let imports: Vec<_> = calls
        .iter()
        .filter(|r| r["operation"] == "artifact.import")
        .collect();
    assert_eq!(imports.len(), 2);
    assert_eq!(imports[0], imports[1]);
    assert_eq!(
        calls
            .iter()
            .filter(|r| r["operation"] == "workspace.create")
            .count(),
        1
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn historical_receipts_cannot_bypass_fresh_retention_or_head_checks() {
    let (h, git) = checkout_fixture().await;
    hydrate(&h, &git.client).await.unwrap();
    git.mode.store(2, Ordering::SeqCst);
    assert!(hydrate(&h, &git.client).await.is_err());
    git.mode.store(3, Ordering::SeqCst);
    assert!(hydrate(&h, &git.client).await.is_err());
    let state = h.pipeline().snapshot().await.unwrap();
    assert!(
        state.attempts[&h.id].source.as_ref().unwrap().operations["import"]
            .result
            .is_some()
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_range_is_exact_pending_and_format_two_is_never_upgraded() {
    let (h, git) = checkout_fixture().await;
    h.mode.store(1, Ordering::SeqCst);
    assert!(hydrate(&h, &git.client).await.is_err());
    let first = h.pipeline().snapshot().await.unwrap();
    let range = first.attempts[&h.id]
        .source
        .as_ref()
        .unwrap()
        .pending
        .clone()
        .unwrap();
    assert_eq!(range.offset, 0);
    assert_eq!(
        first.attempts[&h.id]
            .source
            .as_ref()
            .unwrap()
            .manifest_offset,
        0
    );
    h.mode.store(0, Ordering::SeqCst);
    hydrate(&h, &git.client).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("old");
    let journal = create(&root);
    drop(journal);
    rewrite(&root, |s| s.format = 2);
    let bytes = fs::read(root.join("journal.json")).unwrap();
    assert!(Journal::open(&root, identity().node_id, limits()).is_err());
    assert_eq!(fs::read(root.join("journal.json")).unwrap(), bytes);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_file_sync_and_cursor_commit_faults_reopen_old_or_matching_new_history() {
    for fault in [
        WriteFault::BeforeWrite,
        WriteFault::AfterFileSync,
        WriteFault::AfterRename,
        WriteFault::AfterDirectorySync,
    ] {
        let export = synthetic();
        let m = export.manifest.clone();
        let mut h = Inputs::new(export).await;
        let git = GitPeer::new(h.root.clone(), m.clone());
        h.mode.store(1, Ordering::SeqCst);
        assert!(hydrate(&h, &git.client).await.is_err());
        let before = h.pipeline().snapshot().await.unwrap();
        let pending = before.attempts[&h.id]
            .source
            .as_ref()
            .unwrap()
            .pending
            .clone()
            .unwrap();
        let spec = h.spec().await;
        h.pipeline().test_journal_fault(fault).await.unwrap();
        h.mode.store(0, Ordering::SeqCst);
        assert!(
            h.pipeline()
                .hydrate_source(h.id, h.preparation().clone(), spec, git.client.clone())
                .await
                .is_err()
        );
        // File sync preceded the attempted metadata commit. Its exact tail is
        // retained even when the selected journal still has the old cursor.
        let file = git
            .client
            .root()
            .join(".native-inputs")
            .join(m.artifact_id.to_string())
            .join("download/manifest.json");
        assert_eq!(
            fs::metadata(&file).unwrap().len(),
            u64::from(pending.length)
        );
        drop(h.pipeline.take());
        let mut cap = limits();
        cap.disk_bytes = 64 * 1024 * 1024 * 1024;
        let mut reopened = Journal::open(&h.root, identity().node_id, cap).unwrap();
        assert!(reopened.recovery_required());
        assert!(reopened.available().is_err());
        assert!(reopened.source_range(h.id).is_err());
        let s = reopened.state().attempts[&h.id].source.as_ref().unwrap();
        assert!(s.operations.is_empty());
        match fault {
            WriteFault::BeforeWrite | WriteFault::AfterFileSync => {
                assert_eq!(s.manifest_offset, 0);
                assert_eq!(
                    s.pending.as_ref().unwrap().operation_id,
                    pending.operation_id
                )
            }
            WriteFault::AfterRename | WriteFault::AfterDirectorySync => {
                assert_eq!(s.manifest_offset, u64::from(pending.length));
                assert!(s.pending.is_none())
            }
        }
    }
}
async fn snapshot_retrying_overload(pipeline: &InputPipeline) -> State {
    let retry = async {
        loop {
            match pipeline.snapshot().await {
                Err(e) if e.to_string().contains("storage lane overloaded") => {}
                result => break result.unwrap(),
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), retry)
        .await
        .unwrap()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_source_read_allows_control_and_async_cancellation_retains_exact_pending_range() {
    let (h, git) = checkout_fixture().await;
    h.mode.store(2, Ordering::SeqCst);
    let spec = h.spec().await;
    let pipeline = h.pipeline().clone();
    let preparation = h.preparation().clone();
    let local = git.client.clone();
    let id = h.id;
    let task =
        tokio::spawn(async move { pipeline.hydrate_source(id, preparation, spec, local).await });
    let before = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if h.range_entered.load(Ordering::SeqCst) {
                let bytes = fs::read(h.root.join("journal.json")).unwrap();
                break serde_json::from_slice::<Snapshot>(&bytes).unwrap().state;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await
        }
    })
    .await
    .unwrap();
    let record = &before.attempts[&h.id];
    let pending = record
        .source
        .as_ref()
        .unwrap()
        .pending
        .as_ref()
        .unwrap()
        .operation_id;
    let control = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        h.client.accept(
            record.acceptance.as_ref().unwrap(),
            record.reservation.deadline_ns,
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    drop(control);
    task.abort();
    assert!(matches!(task.await, Err(e) if e.is_cancelled()));
    let after = snapshot_retrying_overload(h.pipeline()).await;
    assert_eq!(after.attempts.len(), 1);
    let s = after.attempts[&h.id].source.as_ref().unwrap();
    assert_eq!(s.pending.as_ref().unwrap().operation_id, pending);
    assert_eq!(s.manifest_offset, 0);
    assert!(s.operations.is_empty());
    h.mode.store(0, Ordering::SeqCst);
    hydrate(&h, &git.client).await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_source_geometry_refuses_before_any_range_or_git_mutation() {
    let mut export = synthetic();
    export.manifest.bundle_bytes = (1u64 << 30) + (1 << 20);
    let manifest = export.manifest.clone();
    let h = Inputs::new(export).await;
    let git = GitPeer::new(h.root.clone(), manifest);
    assert!(hydrate(&h, &git.client).await.is_err());
    let state = h.pipeline().snapshot().await.unwrap();
    let s = state.attempts[&h.id].source.as_ref().unwrap();
    assert!(s.manifest.is_none() && s.pending.is_none() && s.operations.is_empty());
    assert_eq!(git.calls.lock().unwrap().len(), 1);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_native_inspection_capabilities_refuse_without_adopting_source_plan() {
    let export = synthetic();
    let manifest = export.manifest.clone();
    let h = Inputs::new(export).await;
    let git = GitPeer::profile(h.root.clone(), manifest, false);
    assert!(git.client.native_reservation_bytes().is_err());
    assert!(hydrate(&h, &git.client).await.is_err());
    let state = h.pipeline().snapshot().await.unwrap();
    assert!(state.attempts[&h.id].source.is_none());
    assert_eq!(git.calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extended_workspace_journal_restart_keeps_typed_identities_without_renewing_access() {
    use aq_node_git::workspaces::{Access, LfsSource, Project, Service, SubmoduleSource, Workspaces};
    let export = synthetic();
    let manifest = export.manifest.clone();
    let mut h = Inputs::new_count_policy_impl(export, false, 0, false, false, false, (false, true)).await;
    let git = GitPeer::new(h.root.clone(), manifest);
    // Begin the durable source plan; unsupported supplemental resources require
    // a node Git owner and cannot produce a launch proof from this socket peer.
    assert!(hydrate(&h, &git.client).await.is_err());
    let state = h.pipeline().snapshot().await.unwrap();
    let source = state.attempts[&h.id].source.as_ref().unwrap();
    let primary = source.admission();
    let original = aq_node_git::Grant {
        repository_id:primary.repository_id, endpoint:format!("/v1/git/{}", primary.repository_id),
        base:primary.resolved_object.hex.clone(), task_ref:format!("refs/heads/aq/{}", source.spec.task.task_id),
        lease:None, update_from_main:false, allow_merge: false, optional_history: false, branches: Default::default(),
    };
    let child_repository = Uuid::from_u128(22);
    let child_project = Uuid::from_u128(2);
    let descriptor = LfsSource {
        repository_id:primary.repository_id, binding_generation:primary.repository_binding_generation,
        checkout_head:primary.resolved_object.hex.clone(), manifest_sha256:"d".repeat(64),
        // Only descriptors belong in the journal, even for inventories >32 KiB.
        manifest_size:100_000,
    };
    let plan = Workspaces {
        primary_lfs_v1:Some(descriptor.clone()), read_only_git:true, services:vec![Service::Postgres],
        workspaces:vec![Project {
            project_id:child_project, project_revision:3, binding_generation:7, access:Access::Read,
            checkout_head:"b".repeat(40),
            lfs_v1:Some(LfsSource { repository_id:child_repository, binding_generation:7,
                checkout_head:"b".repeat(40), ..descriptor }),
            submodule_v1:Some(SubmoduleSource { parent_repository_id:primary.repository_id,
                parent_commit:primary.resolved_object.hex.clone(), modules_blob_oid:"c".repeat(40),
                path:"deps/shared".into(), gitlink_oid:"b".repeat(40) }),
            git:aq_node_git::Grant { repository_id:child_repository,
                endpoint:format!("/v1/git/workspaces/{child_project}/{child_repository}"),
                base:"b".repeat(40), task_ref:"refs/heads/aq/child".into(), lease:None, update_from_main:false, allow_merge: false, optional_history: false, branches: Default::default(), },
        }],
        submodule_pin_update_v1: None,
    };
    drop(h.pipeline.take());
    super::rewrite(&h.root, |state| {
        let attempt = state.attempts.get_mut(&h.id).unwrap();
        let source = attempt.source.as_mut().unwrap();
        source.git_grant = Some(original.clone());
        source.workspace_grant = Some(plan.clone());
    });
    let mut cap = limits(); cap.disk_bytes = 64 * 1024 * 1024 * 1024;
    let mut reopened = Journal::open(&h.root, identity().node_id, cap.clone()).unwrap();
    let restored = reopened.state().attempts[&h.id].source.as_ref().unwrap();
    assert_eq!(restored.git_grant.as_ref(), Some(&original));
    assert_eq!(restored.workspace_grant.as_ref(), Some(&plan));
    assert!(serde_json::to_vec(restored.workspace_grant.as_ref().unwrap()).unwrap().len() < 32768);
    assert!(reopened.recovery_required());
    assert!(reopened.source_workspace_grant(h.id, plan.clone()).is_err());
    assert!(reopened.source_git_grant(h.id, original).is_err());
    assert!(reopened.available().is_err());
    drop(reopened);
    super::rewrite(&h.root, |state| {
        let source = state.attempts.get_mut(&h.id).unwrap().source.as_mut().unwrap();
        let primary_project = source.admission().project_id;
        let sibling = &mut source.workspace_grant.as_mut().unwrap().workspaces[0];
        sibling.project_id = primary_project;
        sibling.git.endpoint = format!(
            "/v1/git/workspaces/{primary_project}/{}", sibling.git.repository_id
        );
    });
    assert!(Journal::open(&h.root, identity().node_id, cap.clone()).is_err());
    super::rewrite(&h.root, |state| {
        let source = state.attempts.get_mut(&h.id).unwrap().source.as_mut().unwrap();
        source.workspace_grant = Some(plan.clone());
        source.workspace_grant.as_mut().unwrap().primary_lfs_v1.as_mut().unwrap().binding_generation += 1;
    });
    assert!(Journal::open(&h.root, identity().node_id, cap.clone()).is_err());
    // M6: durable workspace_grant preserves an authorized submodule pin update
    // and rejects a mismatched attempt_id on journal reopen.
    let pin_update = aq_node_git::workspaces::PinUpdateEnvelope {
        schema_version: 1,
        operation: aq_node_git::workspaces::SUBMODULE_PIN_UPDATE_OPERATION.into(),
        operation_id: Uuid::from_u128(9101),
        attempt_id: h.id,
        parent_binding_generation: primary.repository_binding_generation,
        payload: aq_node_git::workspaces::SubmodulePinUpdatePayload {
            parent_repository_id: primary.repository_id,
            parent_commit: primary.resolved_object.hex.clone(),
            modules_blob_oid: "c".repeat(40),
            path: "deps/shared".into(),
            old_oid: "b".repeat(40),
            child_repository_id: child_repository,
            child_binding_generation: 7,
            delivered_oid: "e".repeat(40),
            delivery_receipt_id: Uuid::from_u128(9102),
        },
    };
    let mut pin_plan = plan.clone();
    pin_plan.primary_lfs_v1 = None;
    pin_plan.workspaces[0].lfs_v1 = None;
    pin_plan.workspaces[0].checkout_head = "e".repeat(40);
    pin_plan.workspaces[0].git.base = "e".repeat(40);
    pin_plan.submodule_pin_update_v1 = Some(pin_update);
    super::rewrite(&h.root, |state| {
        let source = state.attempts.get_mut(&h.id).unwrap().source.as_mut().unwrap();
        source.workspace_grant = Some(pin_plan.clone());
    });
    let reopened = Journal::open(&h.root, identity().node_id, cap.clone()).unwrap();
    assert_eq!(
        reopened.state().attempts[&h.id]
            .source
            .as_ref()
            .unwrap()
            .workspace_grant
            .as_ref(),
        Some(&pin_plan)
    );
    drop(reopened);
    super::rewrite(&h.root, |state| {
        let source = state.attempts.get_mut(&h.id).unwrap().source.as_mut().unwrap();
        source
            .workspace_grant
            .as_mut()
            .unwrap()
            .submodule_pin_update_v1
            .as_mut()
            .unwrap()
            .attempt_id = Uuid::from_u128(99999);
    });
    assert!(Journal::open(&h.root, identity().node_id, cap).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lfs_capacity_reservation_survives_restart_without_becoming_authority() {
    let (mut h, git) = checkout_fixture().await;
    hydrate(&h, &git.client).await.unwrap();
    let state = h.pipeline().snapshot().await.unwrap();
    let baseline = state.attempts[&h.id].reservation.disk_bytes;
    let extra = 3_145_728;
    h.pipeline().test_reserve_lfs_bytes(h.id,extra).await.unwrap();
    h.pipeline().test_reserve_lfs_bytes(h.id,extra).await.unwrap();
    assert!(h.pipeline().test_reserve_lfs_bytes(h.id,u64::MAX).await.is_err());
    let state = h.pipeline().snapshot().await.unwrap();
    assert_eq!(state.attempts[&h.id].reservation.disk_bytes,baseline);
    assert_eq!(state.attempts[&h.id].reserved_disk_bytes().unwrap(),baseline+extra);
    // A result created after the LFS charge records the sum and must still validate.
    let result = crate::native::journal::result::reservation_matches;
    assert!(result(baseline + extra, &state.attempts[&h.id]).unwrap());
    assert!(!result(baseline, &state.attempts[&h.id]).unwrap());
    drop(h.pipeline.take());
    let mut capacity = limits();
    capacity.disk_bytes = 64 << 30;
    let mut reopened = Journal::open(&h.root, identity().node_id, capacity).unwrap();
    assert_eq!(reopened.state().attempts[&h.id].reserved_disk_bytes().unwrap(), baseline + 3_145_728);
    assert!(reopened.reserve_lfs_bytes(h.id, 0).is_err());
    assert_eq!(reopened.state().attempts[&h.id].reserved_disk_bytes().unwrap(), baseline + 3_145_728);
}
