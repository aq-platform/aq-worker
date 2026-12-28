use super::*;
use crate::native::runner::{ExecutionFuture, NativeConfig, NativeExecutor};

#[derive(Default)]
struct Admitted(bool);
impl NativeExecutor for Admitted {
    fn preflight(&mut self, _: &NativeConfig) -> anyhow::Result<()> {
        Ok(())
    }
    fn execute<'a>(
        &'a mut self,
        pipeline: Arc<InputPipeline>,
        grant: crate::native::preparation::DurablePhaseExecution,
        _: tokio::sync::watch::Receiver<bool>,
    ) -> ExecutionFuture<'a> {
        Box::pin(async move {
            pipeline.check_phase_execution(&grant).await?;
            self.0 = true;
            anyhow::bail!("following offer admitted")
        })
    }
}
async fn dispatch(
    h: &Inputs,
    git: &GitClient,
    limit: u32,
    reserve: Vec<anyhow::Error>,
) -> (anyhow::Error, bool) {
    fs::set_permissions(h._dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let state = h.pipeline().snapshot().await.unwrap();
    let a = &state.attempts[&h.id];
    let (_root, mut config) = crate::native::runner::tests::config();
    config.state_dir = h._dir.path().to_owned();
    config.runtime = a.reservation.runtime.clone();
    config.negotiation =
        serde_json::from_value(published_phase_fixture()["proposal"]["negotiation"].clone())
            .unwrap();
    config.capabilities = capabilities();
    config.source_profile = serde_json::from_value(
        published_phase_fixture()["accept"]["hold"]["source_profile"].clone(),
    )
    .unwrap();
    config.maximum_preparation_ms = 30000;
    config.inventory_ttl_ms = 30000;
    config.admission_race_limit = limit;
    config.renderer = a.reservation.offer.startup.renderer_qualification.clone();
    h.pipeline()
        .release_admission_race(h.id, git.clone())
        .await
        .unwrap();
    let inventory = h.inventory().await;
    let mut executor = Admitted::default();
    let error = crate::native::runner::test_admission_dispatch(
        config,
        git.clone(),
        h.pipeline().clone(),
        h.client.clone(),
        inventory,
        &mut executor,
        reserve,
    )
    .await
    .unwrap_err();
    (error, executor.0)
}
fn race(reason: aq_node_service::native_transport::AdmissionRace) -> anyhow::Error {
    anyhow::Error::new(aq_node_service::native_transport::HttpStatus(
        reqwest::StatusCode::CONFLICT,
        None,
    ))
    .context(reason)
}

#[tokio::test]
async fn admission_race_from_reserve_and_collect_releases_refreshes_and_admits_next_offer() {
    use aq_node_service::native_transport::AdmissionRace::*;
    for from_reserve in [true, false] {
        for (reason, typed) in [
            (
                "pinned phase execution inputs changed",
                PinnedPhaseInputsChanged,
            ),
            ("capability snapshot changed", CapabilitySnapshotChanged),
        ] {
            let _clock = crate::native::http::test_clock::TestClock::new();
            let export = synthetic();
            let manifest = export.manifest.clone();
            let h = Inputs::new_collect(export).await;
            let git = GitPeer::new(h.root.clone(), manifest);
            let reserve = if from_reserve {
                vec![race(typed)]
            } else {
                h.admission_refusals
                    .lock()
                    .unwrap()
                    .push_back((409, reason.into()));
                vec![]
            };
            let (error, admitted) = dispatch(&h, &git.client, 3, reserve).await;
            assert!(admitted, "{error:#}");
            assert!(
                aq_node_service::LaunchFailure::decline(&error).is_none(),
                "{error:#}"
            );
            let calls = h.scoped_calls.lock().unwrap();
            let kinds: Vec<_> = calls
                .iter()
                .filter(|(kind, _)| ["inventory", "poll", "decline"].contains(&kind.as_str()))
                .map(|(kind, _)| kind.as_str())
                .collect();
            assert_eq!(kinds, ["inventory", "poll", "decline", "inventory", "poll"]);
            let decline = calls.iter().find(|(k, _)| k == "decline").unwrap();
            assert_eq!(decline.1["stage"], "admission_race");
            for (_, poll) in calls.iter().filter(|(k, _)| k == "poll") {
                assert_eq!(poll["available"]["slots"], 2);
            }
            let polls: Vec<_> = calls.iter().filter(|(k, _)| k == "poll").collect();
            assert_eq!(polls[0].1["available"], polls[1].1["available"]);
            assert!(
                polls[1].1["inventory_sequence"].as_u64().unwrap()
                    > polls[0].1["inventory_sequence"].as_u64().unwrap()
            );
            if !from_reserve {
                let git_calls = git.calls.lock().unwrap();
                assert_eq!(
                    git_calls
                        .iter()
                        .filter(|q| q["operation"] == "workspace.retire")
                        .count(),
                    1
                );
                assert_eq!(
                    git_calls
                        .iter()
                        .filter(|q| q["operation"] == "retention.release")
                        .count(),
                    1
                );
            }
            assert_eq!(
                h.pipeline().retained_input_stats().unwrap().attempts,
                1,
                "only the newly admitted inputs remain"
            );
        }
    }
}

#[tokio::test]
async fn admission_race_exhaustion_has_a_distinct_typed_decline_and_frees_capacity() {
    for from_reserve in [true, false] {
        let _clock = crate::native::http::test_clock::TestClock::new();
        let export = synthetic();
        let manifest = export.manifest.clone();
        let h = Inputs::new_collect(export).await;
        let git = GitPeer::new(h.root.clone(), manifest);
        let reserve = if from_reserve {
            (0..2)
                .map(|_| {
                    race(
                        aq_node_service::native_transport::AdmissionRace::CapabilitySnapshotChanged,
                    )
                })
                .collect()
        } else {
            h.admission_refusals
                .lock()
                .unwrap()
                .extend((0..2).map(|_| (409, "capability snapshot changed".into())));
            vec![]
        };
        let (error, admitted) = dispatch(&h, &git.client, 2, reserve).await;
        assert!(!admitted);
        assert!(
            error
                .downcast_ref::<aq_node_service::AdmissionRaceExhausted>()
                .is_some(),
            "{error:#}"
        );
        assert!(
            error
                .downcast_ref::<aq_node_service::LaunchFailure>()
                .is_none()
        );
        let decline = aq_node_service::LaunchFailure::decline(&error).unwrap();
        assert_eq!(decline.stage, "admission_race_exhausted");
        assert_eq!(h.pipeline().available().await.unwrap().slots, 2);
        assert!(h.pipeline().snapshot().await.unwrap().attempts.is_empty());
        assert_eq!(h.pipeline().retained_input_stats().unwrap().attempts, 0);
        assert_eq!(
            fs::read_dir(h._dir.path().join("materials"))
                .unwrap()
                .count(),
            0
        );
        if !from_reserve {
            for path in [
                git.client.root().join("workspaces"),
                git.client.root().join(".native-inputs"),
                git.client.root().join("artifacts/incoming"),
            ] {
                assert_eq!(fs::read_dir(path).unwrap().count(), 0);
            }
        }
        assert_eq!(
            h.scoped_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(k, _)| k == "poll")
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn unrelated_conflict_and_other_preparation_errors_remain_launch_failures() {
    for (status, reason) in [
        (409, "unrelated conflict"),
        (400, "pinned phase execution inputs changed"),
    ] {
        let _clock = crate::native::http::test_clock::TestClock::new();
        let export = synthetic();
        let manifest = export.manifest.clone();
        let h = Inputs::new_collect(export).await;
        let git = GitPeer::new(h.root.clone(), manifest);
        h.admission_refusals
            .lock()
            .unwrap()
            .push_back((status, reason.into()));
        let (error, admitted) = dispatch(&h, &git.client, 3, vec![]).await;
        assert!(!admitted);
        let decline = aq_node_service::LaunchFailure::decline(&error).unwrap();
        assert_eq!(decline.stage, "preparation", "{error:#}");
        assert_eq!(h.pipeline().available().await.unwrap().slots, 1);
    }
}

#[tokio::test]
async fn admission_race_cannot_release_an_existing_execution_grant() {
    let _clock = crate::native::http::test_clock::TestClock::new();
    let export = synthetic();
    let manifest = export.manifest.clone();
    let h = Inputs::new_collect(export).await;
    let git = GitPeer::new(h.root.clone(), manifest);
    let grant = collect_result_fixture(&h, &git.client).await;
    assert!(
        h.pipeline()
            .release_admission_race(h.id, git.client.clone())
            .await
            .is_err()
    );
    h.pipeline().check_phase_execution(&grant).await.unwrap();
    assert_eq!(h.pipeline().available().await.unwrap().slots, 1);
}
