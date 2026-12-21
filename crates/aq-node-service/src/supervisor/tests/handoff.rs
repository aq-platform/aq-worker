use super::*;

/// P16/P20: a service stop does not touch a running agent. Its driver gets no handoff
/// marker, and the slot is told to end at once (its host keeps
/// running; the next start re-adopts it).
#[tokio::test(start_paused = true)]
async fn a_stop_leaves_running_attempts_untouched() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::Hang]);
    let ctl = control(vec![reply(vec![], None)]);
    let (handle, tx) = start(&rig, &backend, &ctl);
    sleep(Duration::from_secs(1)).await;
    let dir = driver(&rig, 1, Uuid::from_u128(5));
    let signalled = Instant::now();
    stop(handle, tx).await;
    assert!(!dir.join("handoff").exists(), "no handoff marker");
    let forced = backend
        .released
        .lock()
        .unwrap()
        .expect("the slot was told to end");
    assert!(
        forced - signalled < Duration::from_millis(rig.config.shutdown_grace_ms),
        "the stop does not wait for the agent"
    );
}

/// Round 2, A: claimed sandboxes are released after every attempt; when that fails the
/// attempt stays in current and the next round's settle releases it before archiving.
#[tokio::test(start_paused = true)]
async fn claimed_sandboxes_are_released_after_the_attempt_or_by_settle() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    *backend.release_failures.lock().unwrap() = 1;
    script(&backend, 1, vec![Step::ErrorAdmitted, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        *backend.releases.lock().unwrap(),
        [1, 1],
        "after the attempt (failed), then by settle before it archives"
    );
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["run:1", "recover:1", "run:1"]
    );
    assert_eq!(count(rig.layout.archive_dir(1)), 1);
    stop(handle, tx).await;
    // A finished attempt whose release fails is kept too.
    let rig = self::rig(1);
    let backend = Arc::new(FakeBackend::default());
    *backend.release_failures.lock().unwrap() = 1;
    script(&backend, 1, vec![Step::Finished, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    // Kept, then settled at once (a finished attempt resets the backoff).
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["run:1", "recover:1", "run:1"]
    );
    assert_eq!(*backend.releases.lock().unwrap(), [1, 1]);
    assert_eq!(count(rig.layout.archive_dir(1)), 1);
    stop(handle, tx).await;
}

/// Round 2, C: a stop during the recovery backoff does not mark the attempt that already
/// failed: it was not stopped by the service, so its crash stays charged.
#[tokio::test(start_paused = true)]
async fn stop_during_recovery_backoff_does_not_mark_the_failed_attempt() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::ErrorAdmitted, Step::Hang]);
    backend.recovery.lock().unwrap().insert(1, [Err(())].into());
    let ctl = control(vec![reply(vec![Uuid::from_u128(42)], None)]);
    let (handle, tx) = start(&rig, &backend, &ctl);
    sleep(Duration::from_secs(6)).await;
    stop(handle, tx).await;
    let (host, current) = (rig.layout.host_root(1), rig.layout.current(1));
    assert_recoverable_without_marker(&current, &host);
    assert_eq!(recorded_handoff(&host, Uuid::from_u128(42)), None);
}
