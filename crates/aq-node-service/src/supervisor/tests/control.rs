use super::*;

/// A qualification pin in the control reply (current, switching, not yet effective) or
/// none at all changes nothing: the slots poll at once and are never paused by it.
#[tokio::test(start_paused = true)]
async fn a_qualification_pin_in_the_control_reply_is_ignored() {
    let now = wall();
    let soon = now + 20_000;
    for replies in [
        vec![reply(vec![], None)],
        vec![reply(vec![], Some(pin("1", now - 1000, now + 3_600_000)))],
        vec![
            reply(vec![], Some(pin("1", now - 1000, now + 86_400_000))),
            reply(vec![], Some(pin("2", soon, soon + 86_400_000))),
        ],
        vec![reply(vec![], Some(pin("2", soon, soon + 86_400_000)))],
    ] {
        let rig = rig(1);
        let backend = Arc::new(FakeBackend::default());
        script(&backend, 1, vec![Step::Observe]);
        let ctl = control(replies);
        let (handle, tx) = start(&rig, &backend, &ctl);
        sleep(Duration::from_secs(1)).await;
        assert_eq!(*backend.calls.lock().unwrap(), ["run:1"], "polls at once");
        let paused = backend.observed.lock().unwrap().clone().unwrap();
        for _ in 0..90 {
            sleep(Duration::from_secs(1)).await;
            assert!(!*paused.borrow(), "never paused");
        }
        sleep(Duration::from_secs(3600)).await;
        assert_eq!(*backend.calls.lock().unwrap(), ["run:1"]);
        stop(handle, tx).await;
    }
}

/// No slot polls before the first successful control reply; a failed control poll does
/// not count.
#[tokio::test(start_paused = true)]
async fn slots_wait_for_the_first_control_reply() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::Hang]);
    let ctl = control(vec![Err((500, false)), reply(vec![], None)]);
    let (handle, tx) = start(&rig, &backend, &ctl);
    sleep(Duration::from_secs(4)).await;
    assert!(backend.calls.lock().unwrap().is_empty(), "no control reply");
    sleep(Duration::from_secs(2)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["run:1"]);
    stop(handle, tx).await;
}

/// Spec 0022 (AC5): a reply without a desired harness set (an older server's schema) changes
/// nothing: the slots poll, no bundle is fetched or installed, and the report stays empty.
#[cfg(feature = "provider_records")]
#[tokio::test(start_paused = true)]
async fn an_old_schema_reply_runs_from_the_image() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::Hang]);
    let ctl = control(vec![slots_reply(1)]);
    let (handle, tx) = start(&rig, &backend, &ctl);
    sleep(CONTROL_INTERVAL * 3).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["run:1"]);
    let reports = ctl.reports.lock().unwrap().clone();
    assert!(reports.len() >= 2 && reports.iter().all(Vec::is_empty));
    assert!(!rig.layout.state_root.join("harnesses").exists());
    stop(handle, tx).await;
}

/// Spec 0022 (AC3): the control loop applies the desired set without a restart and reports a
/// catalog mismatch in the next control request; nothing is installed.
#[cfg(feature = "provider_records")]
#[tokio::test(start_paused = true)]
async fn a_desired_set_is_applied_and_reported_by_the_control_loop() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::Hang]);
    let mut wanted = slots_reply(1).unwrap();
    wanted.schema_version = aq_protocol::NODE_HARNESSES_SCHEMA_VERSION;
    wanted.harnesses = Some(aq_protocol::DesiredHarnessSet {
        harnesses: vec![aq_protocol::DesiredHarness {
            name: "antigravity".into(),
            version: "1.5.26".into(),
            bundle_digest: "0".repeat(64),
        }],
        fetch_timeout_ms: 1000,
        max_bundle_bytes: 1 << 20,
    });
    let ctl = control(vec![Ok(wanted)]);
    let (handle, tx) = start(&rig, &backend, &ctl);
    sleep(CONTROL_INTERVAL * 3).await;
    let last = ctl.reports.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        last,
        [aq_protocol::HarnessBundleStatus {
            runnable_models: None,
            unsupported_models: None,
            name: "antigravity".into(),
            version: "1.5.26".into(),
            installed: false,
            waiting: Some(
                aq_protocol::HarnessBundleWaiting::HarnessBundleCatalogMismatch {
                    cli: "antigravity".into(),
                    server_version: "1.5.26".into(),
                    catalog_version: Some("1.5.25".into()),
                }
            ),
            bundle_digest: None,
        }]
    );
    let root = rig.layout.state_root.join("harnesses");
    let installed: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with('.'))
        .collect();
    assert!(installed.is_empty(), "{installed:?}");
    assert_eq!(*backend.calls.lock().unwrap(), ["run:1"]);
    stop(handle, tx).await;
}
