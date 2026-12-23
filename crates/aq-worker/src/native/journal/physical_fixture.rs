//! Library-only extensions to the shared physical fixture.
#[path = "../../../tests/support/physical_fixture.rs"]
pub(super) mod shared;
macro_rules! physical_fixture { ($($arg:tt)*) => {
    super::physical_fixture::shared::physical_fixture! { $($arg)* }
    impl Inputs {
    async fn inventory(&self)->crate::native::preparation::ScopedPresenceProducer { let(q,a)=super::hydration_scenarios::presence_scenarios::profile(false);self.pipeline().scoped_presence(q,vec![a],0).await.unwrap() }
    }
async fn collect_result_fixture(h:&Inputs,git:&GitClient)->crate::native::preparation::DurablePhaseExecution {
    let state=h.pipeline().snapshot().await.unwrap();let a=&state.attempts[&h.id];
    let (_config_root,mut config)=crate::native::runner::tests::config();let published=published_phase_fixture();
    config.negotiation=serde_json::from_value(published["proposal"]["negotiation"].clone()).unwrap();config.capabilities=capabilities();
    config.source_profile=serde_json::from_value(published["accept"]["hold"]["source_profile"].clone()).unwrap();config.maximum_preparation_ms=30000;config.renderer=a.reservation.offer.startup.renderer_qualification.clone();
    crate::native::runner::TestPreparation{pipeline:h.pipeline(),inventory:&h.inventory().await,config:&config}.collect(&a.reservation.offer,a.reservation.deadline_ns,git.clone()).await.unwrap()
}
#[tokio::test]
async fn native_result_actual_retained_owner_refuses_json_launch_and_dies_with_pipeline(){
    let _clock=crate::native::http::test_clock::TestClock::new();
    let export=synthetic();let manifest=export.manifest.clone();let mut h=Inputs::new_result(export).await;
    fs::set_permissions(h._dir.path(),fs::Permissions::from_mode(0o700)).unwrap();
    let git=GitPeer::new(h.root.clone(),manifest);let grant=collect_result_fixture(&h,&git.client).await;
    let channel=h.pipeline().create_result_channel_in_namespace(&grant,h._dir.path().join("results"),h.result_pins.clone().unwrap()).await.unwrap();
    let state=h.pipeline().snapshot().await.unwrap();let history=state.attempts[&h.id].result.as_ref().unwrap();
    channel.verify_for(&channel.binding().launch,grant.history().record_digest(),&channel.binding().expected_outcome,&history.scope.workspace.path,&history.scope.installation).unwrap();
    let claim=aq_agent_result_local::Submission::new(channel.binding().clone(),aq_agent_result_local::SubmissionInput{schema_version:1,conclusion:aq_agent_result_local::Conclusion::new("Only explicit bounded test claim").unwrap()}).unwrap();
    let path=channel.submissions().join("submission.json");fs::write(&path,aq_agent_result_local::encode(&claim).unwrap()).unwrap();fs::set_permissions(&path,fs::Permissions::from_mode(0o600)).unwrap();
    assert!(h.pipeline().poll_result_claim(h.id).await.is_err(),"a file and real grant still cannot impersonate an actual Running host");
    assert!(h.pipeline().snapshot().await.unwrap().attempts[&h.id].result.as_ref().unwrap().claim.is_none());
    let lock=fs::File::open(channel.root().join("owner.lock")).unwrap();assert!(fs2::FileExt::try_lock_shared(&lock).is_err());
    drop(h.pipeline.take());
    // Blocking: a child another test is forking briefly holds an inherited copy; a real leak never returns.
    fs2::FileExt::lock_shared(&lock).unwrap();
    assert!(channel.verify_for(&channel.binding().launch,grant.history().record_digest(),&channel.binding().expected_outcome,&history.scope.workspace.path,&history.scope.installation).is_err(),"historical owners never reconstruct live intake");
}
#[tokio::test]
async fn native_result_fsync_cut_never_publishes_intake_or_loses_pending_evidence(){
    let _clock=crate::native::http::test_clock::TestClock::new();
    let export=synthetic();let manifest=export.manifest.clone();let h=Inputs::new_result(export).await;
    fs::set_permissions(h._dir.path(),fs::Permissions::from_mode(0o700)).unwrap();
    let git=GitPeer::new(h.root.clone(),manifest);let grant=collect_result_fixture(&h,&git.client).await;
    h.pipeline().test_journal_fault(WriteFault::AfterFileSync).await.unwrap();
    let path=h._dir.path().join("result");assert!(h.pipeline().create_result_channel(&grant,path.clone(),h.result_pins.clone().unwrap()).await.is_err());
    assert!(!path.exists());let pending=fs::read(h.root.join("journal.pending")).unwrap();let snapshot:Snapshot=serde_json::from_slice(&pending).unwrap();
    assert_eq!(snapshot.digest,canonical_digest(&snapshot.state).unwrap());
    assert!(matches!(snapshot.state.attempts[&h.id].result.as_ref().unwrap().scope.storage,crate::native::result::history::StorageStage::Creating));
    assert!(h.pipeline().available().await.is_err(),"ambiguous fsync cannot free execution capacity");
}


}; }
pub(super) use physical_fixture;
