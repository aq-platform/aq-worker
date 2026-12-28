use super::*;

#[test]
fn recorded_handoff_reads_the_marker_of_the_attempt() {
    let rig = rig(1);
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let (da, _db) = (driver(&rig, 1, a), driver(&rig, 1, b));
    let host = rig.layout.host_root(1);
    assert_eq!(recorded_handoff(&host, a), None);
    assert!(mark_handoff(&rig.layout, &[1], a, HandoffReason::OwnerStop).unwrap());
    assert!(da.join("handoff").exists());
    assert_eq!(
        [a, b, Uuid::from_u128(3)].map(|id| recorded_handoff(&host, id)),
        [Some(HandoffReason::OwnerStop), None, None]
    );
}

#[tokio::test(start_paused = true)]
async fn starts_one_loop_per_slot_and_archives_each_attempt() {
    let rig = rig(2);
    let backend = Arc::new(FakeBackend::default());
    for slot in 1..=2 {
        script(
            &backend,
            slot,
            vec![
                Step::Outcome(AttemptOutcome::AttemptStopped),
                Step::Outcome(AttemptOutcome::ShutdownBeforeAdmission),
            ],
        );
    }
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(60)).await;
    assert!(!handle.is_finished(), "the service outlives its slot loops");
    stop(handle, tx).await;
    for slot in 1..=2 {
        assert_eq!(count(rig.layout.archive_dir(slot)), 2);
        assert!(!rig.layout.current(slot).exists());
    }
}

#[tokio::test(start_paused = true)]
async fn recovers_existing_current_before_new_work() {
    let rig = rig(1);
    std::fs::create_dir_all(rig.layout.current(1)).unwrap();
    std::fs::write(rig.layout.current(1).join("journal"), b"j").unwrap();
    let backend = Arc::new(FakeBackend::default());
    script(
        &backend,
        1,
        vec![Step::Outcome(AttemptOutcome::ShutdownBeforeAdmission)],
    );
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    stop(handle, tx).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1", "run:1"]);
}

#[tokio::test(start_paused = true)]
async fn held_recovery_disables_only_that_slot() {
    let rig = rig(2);
    for slot in 1..=2 {
        std::fs::create_dir_all(rig.layout.current(slot)).unwrap();
        std::fs::write(rig.layout.current(slot).join("journal"), b"j").unwrap();
    }
    let backend = Arc::new(FakeBackend::default());
    backend.recovery.lock().unwrap().insert(
        1,
        [Ok(RecoverOutcome::Held("sandbox_absent".into()))].into(),
    );
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    stop(handle, tx).await;
    let calls = backend.calls.lock().unwrap().clone();
    assert!(
        calls.contains(&"run:2".to_string()) && !calls.contains(&"run:1".to_string()),
        "{calls:?}"
    );
    assert!(
        rig.layout.current(1).join("journal").exists(),
        "a held slot keeps its state"
    );
    let report = rig
        .history
        .lock()
        .unwrap()
        .snapshot(Uuid::nil(), Uuid::nil(), 2, aq_machine_load::now_ms())
        .unwrap();
    assert_eq!(report.unavailable.len(), 1);
    assert_eq!(
        (
            report.unavailable[0].slot,
            report.unavailable[0].code.as_str()
        ),
        (1, "sandbox_absent")
    );
    // R1: the holding reason is recorded for `service status`, only for the held slot.
    assert_eq!(
        [1, 2].map(|slot| rig.layout.held_reason(slot)),
        [Some("sandbox_absent".into()), None]
    );
}

#[tokio::test(start_paused = true)]
async fn owner_handoff_wakes_held_slot_and_rechecks_journal() {
    let rig = rig(1);
    journal(&rig, 1);
    let backend = Arc::new(FakeBackend::default());
    backend.recovery.lock().unwrap().insert(
        1,
        [
            Ok(RecoverOutcome::Held("sandbox_absent".into())),
            Ok(RecoverOutcome::Salvaged),
        ]
        .into(),
    );
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(rig.layout.held_reason(1).as_deref(), Some("sandbox_absent"));
    write_private(&rig.layout.recovery_recorded(1), b"reported").unwrap();
    sleep(CONTROL_INTERVAL + Duration::from_secs(1)).await;
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["recover:1", "recover:1", "run:1"]
    );
    assert_eq!(rig.layout.held_reason(1), None);
    assert!(!rig.layout.recovery_recorded(1).exists());
    stop(handle, tx).await;
}

/// R1: an attempt that failed in preparation stays for recovery; recovery settles it at once
/// (the backend reports it never started), the slot is archived, comes up again (it polls
/// after its pause), and a holding reason left by an earlier hold is cleared.
#[tokio::test(start_paused = true)]
async fn a_failed_preparation_is_settled_and_the_slot_polls_again() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend {
        retained_empty: true,
        ..Default::default()
    });
    write_private(&rig.layout.slot_held(1), b"journal_inconsistent: old").unwrap();
    script(&backend, 1, vec![Step::ErrorAdmitted, Step::Hang]);
    let settled = [Ok(RecoverOutcome::Reported)];
    backend.recovery.lock().unwrap().insert(1, settled.into());
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_preparation_settled(&rig, &backend);
    assert_eq!(backend.run_times.lock().unwrap().len(), 1, "no poll yet");
    sleep(Duration::from_secs(30)).await;
    assert_eq!(backend.run_times.lock().unwrap().len(), 2, "the next poll");
    assert_eq!(rig.layout.held_reason(1), None);
    stop(handle, tx).await;
}

fn assert_preparation_settled(rig: &Rig, backend: &FakeBackend) {
    assert_eq!(
        rig.layout.held_reason(1),
        None,
        "cleared when the slot settles"
    );
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["run:1", "recover:1", "run:1"],
        "recovered once, then up again"
    );
    assert_eq!(count(rig.layout.archive_dir(1)), 1, "settled and archived");
}

#[tokio::test(start_paused = true)]
async fn handoff_marker_written_when_driver_dir_appears_later() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::Hang]);
    let attempt = Uuid::from_u128(77);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![attempt], None)]));
    sleep(Duration::from_secs(1)).await;
    assert!(
        !rig.layout.host_root(1).read_dir().unwrap().any(|_| true),
        "no driver dir yet"
    );
    let dir = driver(&rig, 1, attempt);
    assert!(!dir.join("handoff").exists());
    sleep(Duration::from_secs(5)).await;
    let marker: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("handoff")).unwrap()).unwrap();
    assert_eq!(
        marker,
        serde_json::json!({"schema_version": 1, "reason": "owner_stop"})
    );
    stop(handle, tx).await;
}

#[tokio::test(start_paused = true)]
async fn failing_slot_backs_off_and_prunes_empty_dirs() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend {
        retained_empty: true,
        ..Default::default()
    });
    script(
        &backend,
        1,
        vec![
            Step::Error,
            Step::Error,
            Step::Error,
            Step::Error,
            Step::Hang,
        ],
    );
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(40)).await;
    assert_eq!(
        count(rig.layout.archive_dir(1)),
        0,
        "empty archives are pruned"
    );
    sleep(Duration::from_secs(500)).await;
    let times = backend.run_times.lock().unwrap().clone();
    let gaps: Vec<u64> = times.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
    assert_eq!(gaps, [30, 60, 120, 240]);
    assert_eq!(count(rig.layout.archive_dir(1)), 0);
    stop(handle, tx).await;
}

#[tokio::test(start_paused = true)]
async fn revoked_credential_pauses_all_slots() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::Observe, Step::Hang]);
    let ctl = control(vec![reply(vec![], None), Err((401, true))]);
    let (handle, tx) = start(&rig, &backend, &ctl);
    sleep(Duration::from_secs(16)).await;
    assert_eq!(ctl.polls.lock().unwrap().len(), 4);
    assert!(*backend.observed.lock().unwrap().clone().unwrap().borrow());
    sleep(Duration::from_secs(49)).await;
    assert_eq!(
        ctl.polls.lock().unwrap().len(),
        4,
        "the next poll waits 60 s"
    );
    sleep(Duration::from_secs(11)).await;
    assert_eq!(ctl.polls.lock().unwrap().len(), 5);
    assert_eq!(
        backend.calls.lock().unwrap().len(),
        1,
        "no attempt starts while paused"
    );
    stop(handle, tx).await;
}

/// Review #1: an attempt that fails after admission keeps current/journal, and the next
/// round recovers it (handoff notice and salvage) before new work, which waits out the
/// back-off of the failure.
#[tokio::test(start_paused = true)]
async fn failed_admitted_attempt_stays_for_recovery() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend {
        retained_empty: true,
        ..Default::default()
    });
    script(&backend, 1, vec![Step::ErrorAdmitted, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["run:1", "recover:1", "run:1"]
    );
    assert_eq!(
        count(rig.layout.archive_dir(1)),
        1,
        "archived after recovery"
    );
    let starts = backend.starts.lock().unwrap().clone();
    assert_eq!(starts[1].1, BACKOFF_START, "new work waits the back-off");
    assert_eq!(backend.run_times.lock().unwrap().len(), 1);
    stop(handle, tx).await;
}

/// Review #2: with every slot held the service does not return (systemd would restart it
/// every 10 s); it keeps polling control and rechecks the held slots, which stay held while
/// their recovery holds.
#[tokio::test(start_paused = true)]
async fn all_slots_held_keeps_the_service_running() {
    let mut rig = rig(2);
    rig.config.retry.recovery_hold_max_ms = 604_800_000;
    let backend = Arc::new(FakeBackend::default());
    for slot in 1..=2 {
        journal(&rig, slot);
        let held = || Ok(RecoverOutcome::Held("sandbox_absent".into()));
        let holds = std::iter::repeat_with(held).take(1000).collect();
        backend.recovery.lock().unwrap().insert(slot, holds);
    }
    let ctl = control(vec![reply(vec![], None)]);
    let (handle, tx) = start(&rig, &backend, &ctl);
    sleep(Duration::from_secs(3600)).await;
    assert!(!handle.is_finished());
    let mut calls = backend.calls.lock().unwrap().clone();
    calls.sort();
    assert!(calls.iter().all(|c| c.starts_with("recover:")), "{calls:?}");
    assert!(calls.len() > 2, "rechecked: {calls:?}");
    assert!(
        ctl.polls.lock().unwrap().len() > 700,
        "control keeps polling"
    );
    stop(handle, tx).await;
}

/// Review #3: a recovery error other than Held is retried with backoff; the slot then runs.
#[tokio::test(start_paused = true)]
async fn transient_recovery_error_retries_then_runs() {
    let rig = rig(1);
    journal(&rig, 1);
    // R1: a reason left by an earlier hold is not shown while recovery retries.
    write_private(&rig.layout.slot_held(1), b"journal_unreadable: node: old").unwrap();
    let backend = Arc::new(FakeBackend::default());
    let outcomes = [Err(()), Ok(RecoverOutcome::Salvaged)];
    backend.recovery.lock().unwrap().insert(1, outcomes.into());
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(29)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1"]);
    assert_eq!(rig.layout.held_reason(1), None, "retrying, not held");
    sleep(Duration::from_secs(2)).await;
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["recover:1", "recover:1", "run:1"]
    );
    stop(handle, tx).await;
}

/// Review M1: setting a flag to its current value wakes nobody.
#[test]
fn pause_notifies_only_on_change() {
    let pause = Pause {
        tx: watch::channel(false).0,
        flags: Mutex::new([false; 3]),
    };
    let mut rx = pause.tx.subscribe();
    pause.set(STOPPING, false);
    assert!(!rx.has_changed().unwrap());
    pause.set(STOPPING, true);
    assert!(rx.has_changed().unwrap() && *rx.borrow_and_update());
    pause.set(STOPPING, true);
    pause.set(REVOKED, true);
    pause.set(STOPPING, false);
    assert!(!rx.has_changed().unwrap(), "still paused by REVOKED");
    pause.set(REVOKED, false);
    assert!(rx.has_changed().unwrap() && !*rx.borrow_and_update());
}

/// Review M5: an edge's redirect or bare 403 backs the control poll off without pausing;
/// AQ's own 403 is a revoke.
#[tokio::test(start_paused = true)]
async fn edge_refusal_backs_off_without_pausing() {
    for (status, aq) in [(302, false), (403, false)] {
        let rig = rig(1);
        let backend = Arc::new(FakeBackend::default());
        script(&backend, 1, vec![Step::Observe, Step::Hang]);
        let ctl = control(vec![reply(vec![], None), Err((status, aq))]);
        let (handle, tx) = start(&rig, &backend, &ctl);
        sleep(Duration::from_secs(1000)).await;
        assert!(
            !*backend.observed.lock().unwrap().clone().unwrap().borrow(),
            "{status}"
        );
        let times = ctl.polls.lock().unwrap().clone();
        let gaps: Vec<u64> = times.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        assert_eq!(gaps[..7], [5, 10, 20, 40, 80, 160, 300], "{status}");
        stop(handle, tx).await;
    }
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::Observe, Step::Hang]);
    let ctl = control(vec![reply(vec![], None), Err((403, true))]);
    let (handle, tx) = start(&rig, &backend, &ctl);
    sleep(Duration::from_secs(16)).await;
    assert!(*backend.observed.lock().unwrap().clone().unwrap().borrow());
    stop(handle, tx).await;
}

/// D2: the service is killed while an attempt runs (no stop marker, no archive, its aq-git
/// killed and its socket left behind). The restarted service starts aq-git again on the
/// slot's state, recovers (salvages) the attempt, archives it and takes new work.
#[tokio::test]
async fn a_killed_service_salvages_the_running_attempt_on_restart() {
    let mut rig = rig(1);
    let scripts = tempfile::tempdir().unwrap();
    rig.config.aq_git = crate::git::tests::fake_aq_git(scripts.path(), None);
    let git = || Arc::new(AqGitFactory(rig.config.aq_git.clone()));
    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for {what}");
    }
    let backend = Arc::new(FakeBackend::default());
    script(&backend, 1, vec![Step::Running]);
    let ctl = control(vec![reply(vec![], None)]);
    let (handle, _tx) = start_with(&rig, &backend, &ctl, git());
    let socket = rig.layout.git_socket(1);
    until("the attempt", || backend.calls.lock().unwrap().len() == 1).await;
    until("its driver", || {
        rig.layout.host_root(1).join("driver-1").exists()
    })
    .await;
    assert!(std::os::unix::net::UnixStream::connect(&socket).is_ok());
    // SIGKILL: nothing of the graceful stop runs; the aq-git child dies with the service.
    handle.abort();
    let _ = handle.await;
    until("aq-git to die", || {
        std::os::unix::net::UnixStream::connect(&socket).is_err()
    })
    .await;
    assert!(socket.exists(), "the killed aq-git left its socket");
    assert!(rig.layout.current(1).join("journal").exists());

    let backend = Arc::new(FakeBackend::default());
    let salvaged = [Ok(RecoverOutcome::Salvaged)];
    backend.recovery.lock().unwrap().insert(1, salvaged.into());
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start_with(&rig, &backend, &ctl, git());
    until("recovery and new work", || {
        backend.calls.lock().unwrap().len() == 2
    })
    .await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1", "run:1"]);
    assert_eq!(
        count(rig.layout.archive_dir(1)),
        1,
        "archived after salvage"
    );
    assert!(
        !rig.layout.host_root(1).join("driver-1").exists(),
        "a fresh runtime dir"
    );
    tx.send_replace(true);
    handle.await.unwrap().unwrap();
}

/// After a reboot the runtime dir (the host root and its driver markers) is gone: settle
/// still releases the claimed sandboxes (the backend reads which are preserved from the
/// journal), then archives.
#[tokio::test(start_paused = true)]
async fn settle_releases_claimed_sandboxes_after_the_runtime_dir_is_wiped() {
    let rig = rig(1);
    journal(&rig, 1);
    assert!(
        !rig.layout.host_root(1).exists(),
        "no runtime dir (after a reboot)"
    );
    let backend = Arc::new(FakeBackend::default());
    let salvaged = [Ok(RecoverOutcome::Salvaged)];
    backend.recovery.lock().unwrap().insert(1, salvaged.into());
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1", "run:1"]);
    assert_eq!(
        backend.releases.lock().unwrap()[0],
        1,
        "released before the archive"
    );
    assert_eq!(count(rig.layout.archive_dir(1)), 1);
    stop(handle, tx).await;
}

/// D2 ruling C: a lost attempt released to the server frees its slot: it is archived (its
/// record kept) and the slot takes new work.
#[tokio::test(start_paused = true)]
async fn a_released_lost_attempt_frees_the_slot() {
    let rig = rig(1);
    journal(&rig, 1);
    let backend = Arc::new(FakeBackend::default());
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [Ok(RecoverOutcome::Lost)].into());
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1", "run:1"]);
    assert_eq!(count(rig.layout.archive_dir(1)), 1, "kept in the archive");
    stop(handle, tx).await;
}

/// A held slot is rechecked by the running worker, with no restart and no owner record: a
/// sandbox lost while it ran (recovery now salvages or releases it) frees the slot on the
/// next due supervision pass. A recovery that still holds keeps the slot held, so a live
/// sandbox is never released by the recheck itself.
#[tokio::test(start_paused = true)]
async fn a_held_slot_is_rechecked_and_freed_without_a_restart() {
    let rig = rig(1);
    journal(&rig, 1);
    let held = "sandbox_absent";
    let changed = "sandbox_absent: stopped workspace moved";
    let backend = Arc::new(FakeBackend::default());
    backend.recovery.lock().unwrap().insert(
        1,
        [
            Ok(RecoverOutcome::Held(held.into())),
            Ok(RecoverOutcome::Held(held.into())),
            Ok(RecoverOutcome::Held(changed.into())),
            Ok(RecoverOutcome::Salvaged),
        ]
        .into(),
    );
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1"]);
    use std::os::unix::fs::MetadataExt;
    let first = std::fs::File::open(rig.layout.slot_held(1)).unwrap();
    let inode = || std::fs::metadata(rig.layout.slot_held(1)).unwrap().ino();
    assert_eq!(rig.layout.held_reason(1).as_deref(), Some(held));
    // Not yet due: the hold stands, and nothing runs.
    sleep(Duration::from_secs(30)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1"]);
    sleep(Duration::from_secs(40)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1", "recover:1"]);
    assert_eq!(rig.layout.held_reason(1).as_deref(), Some(held));
    assert_eq!(
        inode(),
        first.metadata().unwrap().ino(),
        "unchanged hold record"
    );
    sleep(Duration::from_secs(70)).await;
    assert_eq!(rig.layout.held_reason(1).as_deref(), Some(changed));
    assert_ne!(
        inode(),
        first.metadata().unwrap().ino(),
        "new cause recorded"
    );
    sleep(Duration::from_secs(70)).await;
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["recover:1", "recover:1", "recover:1", "recover:1", "run:1"]
    );
    assert_eq!(rig.layout.held_reason(1), None);
    stop(handle, tx).await;
}

#[tokio::test(start_paused = true)]
async fn source_hold_keeps_retrying_at_the_capped_fault_backoff() {
    let mut rig = rig(1);
    rig.config.retry.fault_backoff_start_ms = 10_000;
    rig.config.retry.fault_backoff_max_ms = 40_000;
    rig.config.retry.recovery_pass_limit = 10;
    journal(&rig, 1);
    let backend = Arc::new(FakeBackend::default());
    let reason =
        "result_source_retention_failed: source transfer endpoint returned 503 Service Unavailable";
    let outcomes = (0..4)
        .map(|_| Err(()))
        .chain((0..5).map(|_| Ok(RecoverOutcome::RetryHeld(reason.into()))))
        .chain([Ok(RecoverOutcome::Salvaged)]);
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, outcomes.collect());
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    let recoveries = || {
        backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == "recover:1")
            .count()
    };
    sleep(Duration::from_secs(1)).await;
    for (index, seconds) in [10, 20, 40, 40, 40, 40, 40, 40, 40].into_iter().enumerate() {
        sleep(Duration::from_secs(seconds - 2)).await;
        assert_eq!(recoveries(), index + 1);
        if index >= 4 {
            assert_eq!(rig.layout.held_reason(1).as_deref(), Some(reason));
        }
        sleep(Duration::from_secs(2)).await;
        assert_eq!(recoveries(), index + 2);
    }
    assert!(backend.calls.lock().unwrap().contains(&"run:1".into()));
    assert_eq!(rig.layout.held_reason(1), None);
    stop(handle, tx).await;
}

#[tokio::test(start_paused = true)]
async fn a_confirmed_release_archives_the_workspace_and_reuses_the_slot() {
    let rig = rig(1);
    journal(&rig, 1);
    let current = rig.layout.current(1);
    write_private(
        &current.join("git/workspaces/project/changes"),
        b"saved work",
    )
    .unwrap();
    write_private(
        &rig.layout.slot_held(1),
        b"result_source_retention_failed: git ls-remote returned 403",
    )
    .unwrap();
    let backend = Arc::new(FakeBackend {
        release_failures: Mutex::new(1),
        ..Default::default()
    });
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [Ok(RecoverOutcome::Released)].into());
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["recover:1", "run:1"]);
    assert_eq!(rig.layout.held_reason(1), None);
    let archive = rig
        .layout
        .archive_dir(1)
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        std::fs::read(archive.join("git/workspaces/project/changes")).unwrap(),
        b"saved work"
    );
    assert!(archive.join("journal").exists());
    stop(handle, tx).await;
}

/// Recovery reruns when the sandbox runtime answers after it did not, not before.
#[tokio::test(start_paused = true)]
async fn recovery_reruns_when_the_sandbox_runtime_comes_back() {
    let rig = rig(1);
    journal(&rig, 1);
    let backend = Arc::new(FakeBackend::default());
    backend
        .runtime_down
        .store(true, std::sync::atomic::Ordering::SeqCst);
    backend.recovery.lock().unwrap().insert(
        1,
        [
            Ok(RecoverOutcome::Held("runtime_unreachable".into())),
            Ok(RecoverOutcome::Lost),
        ]
        .into(),
    );
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(200)).await;
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["recover:1"],
        "runtime down"
    );
    backend
        .runtime_down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    sleep(CONTROL_INTERVAL + Duration::from_secs(1)).await;
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["recover:1", "recover:1", "run:1"]
    );
    assert_eq!(rig.layout.held_reason(1), None);
    stop(handle, tx).await;
}

/// The passes themselves, driven one at a time.
#[test]
fn held_watch_is_due_on_reconnect_and_every_recheck_while_up() {
    let mut watch = HeldWatch::new(true);
    let due = (0..HELD_RECHECK_PASSES * 2 + 1)
        .map(|_| watch.pass(true))
        .collect::<Vec<_>>();
    let expected = (1..=HELD_RECHECK_PASSES * 2 + 1)
        .map(|n| n % HELD_RECHECK_PASSES == 0)
        .collect::<Vec<_>>();
    assert_eq!(due, expected);
    let mut watch = HeldWatch::new(false);
    assert!((0..HELD_RECHECK_PASSES * 3).all(|_| !watch.pass(false)));
    assert!(
        watch.pass(true),
        "due at once when the runtime answers again"
    );
    assert!(!watch.pass(true));
}

/// MS1 2026-12-05: a service restart finds old stopped work in four slots. Slot 1's sandbox is
/// absent and slot 2's copy-back was refused: recovery holds both, naming each attempt, on
/// every recheck with the same reason, and keeps their state (journal) in `current`. Slot 3's
/// attempt was already reported and slot 4's recovery fails once, then salvages. The worker
/// keeps serving slots 3 and 4; the held slots never poll or report capacity of their own.
#[tokio::test(start_paused = true)]
async fn restart_holds_unsafe_slots_and_keeps_serving_the_others() {
    let rig = rig(4);
    for slot in 1..=4 {
        journal(&rig, slot);
    }
    let backend = Arc::new(FakeBackend::default());
    let absent = "sandbox_absent: attempt 6d1f1068-f258-5c36-b487-1d3c13b5e117";
    let refused = "copy_back_refused: attempt fe520f9f-c3c4-5329-9c9e-72e35c528e02";
    for (slot, why) in [(1, absent), (2, refused)] {
        let held = || Ok(RecoverOutcome::Held(why.into()));
        let holds = std::iter::repeat_with(held).take(100).collect();
        backend.recovery.lock().unwrap().insert(slot, holds);
    }
    let recovery = &backend.recovery;
    (recovery.lock().unwrap()).insert(3, [Ok(RecoverOutcome::Reported)].into());
    (recovery.lock().unwrap()).insert(4, [Err(()), Ok(RecoverOutcome::Salvaged)].into());
    for slot in 3..=4 {
        script(&backend, slot, vec![Step::Finished, Step::Hang]);
    }
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(600)).await;
    let calls = backend.calls.lock().unwrap().clone();
    for slot in 1..=2 {
        let recovered = calls.iter().filter(|c| **c == format!("recover:{slot}"));
        assert!(recovered.count() > 2, "rechecked: {calls:?}");
        assert!(!calls.contains(&format!("run:{slot}")), "{calls:?}");
        assert!(rig.layout.current(slot).join("journal").exists());
        assert_eq!(count(rig.layout.archive_dir(slot)), 0, "nothing archived");
    }
    assert_eq!(
        [1, 2].map(|slot| rig.layout.held_reason(slot)),
        [Some(absent.into()), Some(refused.into())],
        "one reason per held slot, unchanged by rechecks"
    );
    for slot in 3..=4 {
        assert!(
            calls
                .iter()
                .filter(|c| **c == format!("run:{slot}"))
                .count()
                >= 2,
            "healthy slot admitted and finished an assignment, then ran again: {calls:?}"
        );
        assert_eq!(rig.layout.held_reason(slot), None);
        assert_eq!(
            count(rig.layout.archive_dir(slot)),
            2,
            "recovered attempt and new assignment settled and archived"
        );
    }
    let reporting: HashSet<u32> = (backend.reports.lock().unwrap().iter())
        .map(|(slot, ..)| *slot)
        .collect();
    assert_eq!(reporting, HashSet::from([3, 4]), "only usable slots report");
    stop(handle, tx).await;
}

/// Repeated recovery errors isolate the generation without taking away capacity.
#[tokio::test(start_paused = true)]
async fn bounded_recovery_retries_archive_the_generation_and_free_the_slot() {
    let rig = rig(1);
    journal(&rig, 1);
    let backend = Arc::new(FakeBackend::default());
    let outcomes: VecDeque<_> = (0..RECOVERY_RETRY_BOUND).map(|_| Err(())).collect();
    backend.recovery.lock().unwrap().insert(1, outcomes);
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        reported_slot_codes(&rig)(),
        [(1, "recovery_retry".to_owned())]
    );
    sleep(Duration::from_secs(751)).await;
    let calls = backend.calls.lock().unwrap().clone();
    assert_eq!(
        calls.iter().filter(|c| *c == "recover:1").count(),
        RECOVERY_RETRY_BOUND as usize
    );
    assert!(calls.contains(&"run:1".to_owned()));
    assert_eq!(rig.layout.held_reason(1), None);
    assert!(reported_slot_codes(&rig)().is_empty());
    let reconciliation = rig.layout.slot_state(1).join("reconciliation");
    let archived = reconciliation
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(archived.join("journal").exists());
    assert!(backend.releases.lock().unwrap().is_empty());
    stop(handle, tx).await;
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_hold_is_archived_even_when_the_runtime_stays_unavailable() {
    let mut rig = rig(1);
    rig.config.retry.recovery_hold_max_ms = 15_000;
    journal(&rig, 1);
    let backend = Arc::new(FakeBackend::default());
    let held = || Ok(RecoverOutcome::Held("result_scope_absent".into()));
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [held(), held()].into());
    backend
        .runtime_down
        .store(true, std::sync::atomic::Ordering::SeqCst);
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(16)).await;
    assert_eq!(count(rig.layout.slot_state(1).join("reconciliation")), 1);
    assert!(backend.calls.lock().unwrap().contains(&"run:1".to_owned()));
    stop(handle, tx).await;
}

/// The bounded hold names its attempt (`<code>: attempt <id>`, which `service status` and
/// `recover-checkout` read) and keeps its cause to one bounded, printable line.
#[test]
fn an_exhausted_hold_names_its_attempt_and_bounds_its_cause() {
    let attempt = Uuid::from_u128(7);
    let e =
        anyhow::anyhow!("push refused\n{}", "x".repeat(1000)).context(RecoveringAttempt(attempt));
    let why = super::super::exhausted_reason(&e, 6);
    let prefix = format!("recovery_exhausted: attempt {attempt}: 6 recoveries failed, the last: ");
    assert!(why.starts_with(&prefix), "{why}");
    assert!(
        why.contains(&format!("recovery of attempt {attempt}: push refused x")),
        "{why}"
    );
    assert!(!why.chars().any(char::is_control) && why.len() <= prefix.len() + 240);
}

#[tokio::test(start_paused = true)]
<<<<<<< HEAD
async fn suspension_holds_the_slot_until_parking_recovery_acknowledges() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    let reason = "suspension_held: authoritative parking receipt absent";
    script(
        &backend,
        1,
        vec![
            Step::Outcome(AttemptOutcome::Held(reason.into())),
            Step::Hang,
        ],
    );
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [Ok(RecoverOutcome::Held(reason.into()))].into());
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(rig.layout.held_reason(1).as_deref(), Some(reason));
    assert_eq!(*backend.calls.lock().unwrap(), ["run:1", "recover:1"]);
    assert_eq!(count(rig.layout.archive_dir(1)), 0);
    assert!(backend.releases.lock().unwrap().is_empty());

    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [Ok(RecoverOutcome::Parked)].into());
    write_private(
        &rig.layout.recovery_recorded(1),
        b"parking receipt recorded",
    )
    .unwrap();
    sleep(CONTROL_INTERVAL + Duration::from_secs(1)).await;
=======
async fn server_release_frees_a_held_or_failing_slot() {
    for outcome in [true, false] {
        let rig = rig(1);
        journal(&rig, 1);
        let backend = Arc::new(FakeBackend::default());
        let unsettled = || match outcome {
            true => Ok(RecoverOutcome::Held("journal_inconsistent".into())),
            false => Err(()),
        };
        (backend.recovery.lock().unwrap()).insert(1, [unsettled(), unsettled()].into());
        script(&backend, 1, vec![Step::Hang]);
        let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
        sleep(Duration::from_secs(1)).await;
        assert!(!backend.calls.lock().unwrap().contains(&"run:1".to_string()));
        write_private(&rig.layout.current(1).join(SERVER_RELEASED), b"op").unwrap();
        sleep(Duration::from_secs(600)).await;
        let calls = backend.calls.lock().unwrap().clone();
        assert!(calls.contains(&"run:1".to_string()), "{calls:?}");
        assert_eq!(rig.layout.held_reason(1), None);
        assert!(!rig.layout.current(1).join("journal").exists(), "archived");
        stop(handle, tx).await;
    }
}

/// Every hold the supervisor records is in the node's report, with its public code, whatever
/// put it there, also on a slot above a lowered server count (AQ 56ba1a93: a
/// `result_source_retention_failed` hold on slot 11 of a node whose count had been lowered was
/// left out, so the owner's `worker.slot.release` was refused).
#[tokio::test(start_paused = true)]
async fn every_hold_kind_is_reported_and_a_release_frees_the_slot() {
    let mut rig = rig(1);
    rig.layout.node = Some(1);
    rig.config.retry.recovery_pass_limit = 2;
    let attempt = Uuid::from_u128(0xd7ef9df6);
    let retention = format!(
        "result_source_retention_failed: attempt {attempt}: 5 recovery passes used: git ls-remote failed: The requested URL returned error: 403"
    );
    // (outcome, why, expected public code): Held, RetryHeld, or a failed recovery (Err).
    #[derive(Clone, Copy)]
    enum Kind {
        Held,
        RetryHeld,
        Err,
    }
    let mut kinds: Vec<(Kind, String, &str)> = vec![
        (
            Kind::Held,
            retention.clone(),
            "result_source_retention_failed",
        ),
        (
            Kind::RetryHeld,
            format!("result_source_retention_failed: attempt {attempt}: connection reset"),
            "result_source_retention_failed",
        ),
        (
            Kind::Held,
            retention.clone(),
            "result_source_retention_failed",
        ),
        (
            Kind::Held,
            format!("terminal_detach_failed: attempt {attempt}: io"),
            "local_recovery",
        ),
        (
            Kind::Held,
            format!("terminal_retention_pending: attempt {attempt}"),
            "local_recovery",
        ),
        (
            Kind::Held,
            "an unknown private reason".into(),
            "local_recovery",
        ),
    ];
    for code in [
        "sandbox_absent",
        "copy_back_refused",
        "credential_in_workspace",
        "journal_inconsistent",
        "journal_unreadable",
        "prepare_disposition_unknown",
        "result_source_workspace_missing",
        "result_source_workspace_changed",
        "no_sandbox_executor",
        "result_scope_absent",
        "sandbox_ambiguous",
        "sandbox_staging_unproven",
    ] {
        kinds.push((Kind::Held, format!("{code}: attempt {attempt}"), code));
    }
    // Recovery errors report unavailable until the state is archived at the pass limit.
    kinds.push((Kind::Err, String::new(), "recovery_retry"));
    let backend = Arc::new(FakeBackend::default());
    let mut expected = std::collections::BTreeMap::new();
    for (slot, (kind, why, code)) in (1..).zip(kinds) {
        journal(&rig, slot);
        let outcome = || match kind {
            Kind::Held => Ok(RecoverOutcome::Held(why.clone())),
            Kind::RetryHeld => Ok(RecoverOutcome::RetryHeld(why.clone())),
            Kind::Err => Err(()),
        };
        let repeated = (0..50).map(|_| outcome()).collect();
        backend.recovery.lock().unwrap().insert(slot, repeated);
        script(&backend, slot, vec![Step::Hang]);
        expected.insert(slot, code.to_owned());
    }
    let last = expected.len() as u32;
    let reads = std::sync::atomic::AtomicU64::new(0);
    let listed = || {
        let later = 1000 * reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut history = rig.history.lock().unwrap();
        let report = (history.snapshot(
            Uuid::nil(),
            Uuid::nil(),
            2,
            aq_machine_load::now_ms() + later,
        ))
        .expect("the advertised slots are covered");
        (report.unavailable.into_iter())
            .map(|u| (u.slot, u.code))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let (handle, tx) = start(&rig, &backend, &control(vec![slots_reply(2)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(listed(), expected);
    assert!(
        !backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("run"))
    );
    // The second failed recovery (after the 30 s back-off) is the bound.
    sleep(Duration::from_secs(40)).await;
    expected.remove(&last);
    expected.remove(&2);
    assert_eq!(listed(), expected);
    assert_eq!(count(rig.layout.slot_state(last).join("reconciliation")), 1);

    // The server's release order (`slot_release_v1`) for the retention hold within the count
    // and for the one above it: both archive their state; the first takes work again.
    for slot in [1, 3] {
        assert_eq!(
            rig.layout.held_reason(slot).as_deref(),
            Some(retention.as_str())
        );
        write_private(&rig.layout.current(slot).join(SERVER_RELEASED), b"op").unwrap();
    }
    sleep(Duration::from_secs(30)).await;
    for slot in [1, 3] {
        assert_eq!(rig.layout.held_reason(slot), None, "slot {slot}");
        assert!(
            !rig.layout.current(slot).join("journal").exists(),
            "slot {slot} archived"
        );
        expected.remove(&slot);
    }
    assert_eq!(listed(), expected);
    let calls = backend.calls.lock().unwrap().clone();
    assert!(calls.contains(&"run:1".to_string()), "{calls:?}");
    assert!(
        !calls.contains(&"run:3".to_string()),
        "above the count: {calls:?}"
    );
    stop(handle, tx).await;
}

fn reported_slot_codes(rig: &Rig) -> impl FnMut() -> Vec<(u32, String)> + '_ {
    let mut last_report_ms = 0;
    move || {
        // Paused Tokio time advances retries without advancing the wall clock that
        // stamps slot observations. Each report still needs a newer timestamp.
        let now = wall().max(last_report_ms + 1);
        let report = rig
            .history
            .lock()
            .unwrap()
            .snapshot(Uuid::nil(), Uuid::nil(), 1, now)
            .expect("slot 1 observed");
        last_report_ms = now;
        report
            .unavailable
            .into_iter()
            .map(|slot| (slot.slot, slot.code))
            .collect()
    }
}

/// Regression for the f4db7acf / `slot_not_reported_held` ordering bug:
/// if an attempt ends normally (returning `AttemptStopped`) or recovery returns `Reported`
/// while the attempt still lacks a confirmed retention receipt, the supervisor must NOT archive
/// `current` or free the slot. It must immediately record and report the slot as held with
/// `result_source_retention_failed` and keep retrying until retention is confirmed.
#[tokio::test(start_paused = true)]
async fn normal_attempt_end_without_confirmed_retention_keeps_slot_reported_held_and_retries() {
    let mut rig = rig(1);
    rig.config.retry.fault_backoff_start_ms = 5_000;
    rig.config.retry.fault_backoff_max_ms = 10_000;
    let attempt = Uuid::from_u128(0xf4db_7acf);
    let backend = Arc::new(FakeBackend::default());
    // 1) After Step::Finished (normal end), retention is still unconfirmed.
    // 2) First recovery returns Reported while retention is STILL unconfirmed (must stay held!).
    // 3) Second recovery confirms retention (None) -> slot archives and takes new work.
    backend
        .unconfirmed
        .lock()
        .unwrap()
        .insert(1, [Some(attempt), Some(attempt), None].into());
    backend.recovery.lock().unwrap().insert(
        1,
        [Ok(RecoverOutcome::Reported), Ok(RecoverOutcome::Reported)].into(),
    );
    script(&backend, 1, vec![Step::Finished, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));

    let mut unavailable = reported_slot_codes(&rig);

    // After Step::Finished returns Ok(AttemptStopped) with unconfirmed retention:
    // current is NOT archived, slot_held is written, and SlotHistory reports it held!
    sleep(Duration::from_secs(1)).await;
    assert!(
        rig.layout.current(1).join("journal").exists(),
        "current must not be archived while retention is unconfirmed"
    );
    let held = rig
        .layout
        .held_reason(1)
        .expect("slot_held must be recorded immediately");
    assert!(
        held.starts_with(&format!(
            "result_source_retention_failed: attempt {attempt}:"
        )),
        "unexpected held reason: {held}"
    );
    assert_eq!(
        unavailable(),
        vec![(1, "recovery_retry".to_owned())],
        "slot must be reported held (never slot_not_reported_held)"
    );

    // The first recovery returns Reported while retention is still unconfirmed.
    sleep(Duration::from_secs(6)).await;
    assert!(
        rig.layout.current(1).join("journal").exists(),
        "slot must stay held when recovery returns Reported without confirmed retention"
    );
    assert_eq!(unavailable(), vec![(1, "recovery_retry".to_owned())]);
    assert_eq!(
        backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == "run:1")
            .count(),
        1,
        "must not start a second attempt before retention is confirmed"
    );

    // Next retry confirms retention (None) -> slot archives, clears hold, and takes new work.
    sleep(Duration::from_secs(12)).await;
    assert_eq!(rig.layout.held_reason(1), None);
    assert!(
        unavailable().is_empty(),
        "slot is available after confirmed retention"
    );
>>>>>>> refs/remotes/central/main
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["run:1", "recover:1", "recover:1", "run:1"]
    );
<<<<<<< HEAD
    assert_eq!(count(rig.layout.archive_dir(1)), 1);
    assert!(backend.releases.lock().unwrap().is_empty());
    assert!(rig.layout.held_reason(1).is_none());
=======
    stop(handle, tx).await;
}

/// Regression: when a stopped attempt fails live capture/push/receipt (`ErrorAdmitted` with
/// unconfirmed retention) and subsequent recovery passes return transient errors, the slot
/// must keep `slot_held` and stay reported: as `recovery_retry` while it is retried (the server
/// settles the attempt at once on a hold code), never as free.
#[tokio::test(start_paused = true)]
async fn retention_failure_recovery_retries_keep_slot_reported_held_across_errors() {
    let mut rig = rig(1);
    rig.config.retry.fault_backoff_start_ms = 5_000;
    rig.config.retry.fault_backoff_max_ms = 10_000;
    let attempt = Uuid::from_u128(0xc007_eef9);
    let backend = Arc::new(FakeBackend::default());
    // Unconfirmed after attempt failure, during two recovery errors, then confirmed on salvage.
    backend.unconfirmed.lock().unwrap().insert(
        1,
        [Some(attempt), Some(attempt), Some(attempt), None].into(),
    );
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [Err(()), Err(()), Ok(RecoverOutcome::Salvaged)].into());
    script(&backend, 1, vec![Step::ErrorAdmitted, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));

    let mut unavailable = reported_slot_codes(&rig);
    let held = [(1, "recovery_retry".to_owned())];

    // Immediately after attempt failure: held.
    sleep(Duration::from_secs(1)).await;
    assert_eq!(unavailable(), held);
    assert!(
        rig.layout
            .held_reason(1)
            .is_some_and(|w| w.starts_with("result_source_retention_failed"))
    );

    // After first recovery Err(()): slot_held MUST NOT be deleted.
    sleep(Duration::from_secs(6)).await;
    assert_eq!(unavailable(), held);
    assert!(
        rig.layout
            .held_reason(1)
            .is_some_and(|w| w.starts_with(&format!(
                "result_source_retention_failed: attempt {attempt}:"
            )))
    );
    assert!(rig.layout.current(1).join("journal").exists());

    // After second recovery Err(()): still held.
    sleep(Duration::from_secs(11)).await;
    assert_eq!(unavailable(), held);
    assert!(rig.layout.current(1).join("journal").exists());

    // Third recovery salvages and confirms retention -> cleared and takes new work.
    sleep(Duration::from_secs(12)).await;
    assert_eq!(rig.layout.held_reason(1), None);
    assert!(unavailable().is_empty());
    assert_eq!(
        *backend.calls.lock().unwrap(),
        ["run:1", "recover:1", "recover:1", "recover:1", "run:1"]
    );
    stop(handle, tx).await;
}

/// Regression for the c007eef9 `sandbox_absent` path: when recovery diagnoses `sandbox_absent`,
/// the supervisor keeps `current`, writes `slot_held`, and reports `sandbox_absent` in
/// `SlotHistory` (never freeing the slot or dropping to `slot_not_reported_held`) until the
/// server explicitly issues `SERVER_RELEASED`.
#[tokio::test(start_paused = true)]
async fn sandbox_absent_hold_stays_reported_and_preserves_current_until_released() {
    let rig = rig(1);
    journal(&rig, 1);
    let attempt = Uuid::from_u128(0xc007_eef9);
    let absent = format!("sandbox_absent: attempt {attempt}");
    let backend = Arc::new(FakeBackend::default());
    backend.recovery.lock().unwrap().insert(
        1,
        std::iter::repeat_with(|| Ok(RecoverOutcome::Held(absent.clone())))
            .take(10)
            .collect(),
    );
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));

    sleep(Duration::from_secs(1)).await;
    assert!(rig.layout.current(1).join("journal").exists());
    assert_eq!(rig.layout.held_reason(1).as_deref(), Some(absent.as_str()));
    let code = {
        let mut history = rig.history.lock().unwrap();
        history
            .snapshot(Uuid::nil(), Uuid::nil(), 1, aq_machine_load::now_ms())
            .and_then(|r| {
                r.unavailable
                    .into_iter()
                    .find(|u| u.slot == 1)
                    .map(|u| u.code)
            })
    };
    assert_eq!(code.as_deref(), Some("sandbox_absent"));
    assert!(
        !backend.calls.lock().unwrap().contains(&"run:1".to_owned()),
        "sandbox_absent slot must not run new work"
    );

    // Explicit server release archives current and frees the slot.
    write_private(&rig.layout.current(1).join(SERVER_RELEASED), b"op").unwrap();
    sleep(Duration::from_secs(70)).await;
    assert_eq!(rig.layout.held_reason(1), None);
    assert!(!rig.layout.current(1).join("journal").exists());
    assert!(backend.calls.lock().unwrap().contains(&"run:1".to_owned()));
>>>>>>> refs/remotes/central/main
    stop(handle, tx).await;
}

#[tokio::test(start_paused = true)]
<<<<<<< HEAD
async fn suspension_archives_a_parked_attempt_without_claimed_sandbox_cleanup() {
    let rig = rig(1);
    let backend = Arc::new(FakeBackend::default());
    script(
        &backend,
        1,
        vec![Step::Outcome(AttemptOutcome::AttemptParked), Step::Hang],
    );
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(*backend.calls.lock().unwrap(), ["run:1", "run:1"]);
    assert_eq!(count(rig.layout.archive_dir(1)), 1);
    assert!(backend.releases.lock().unwrap().is_empty());
    stop(handle, tx).await;
}
=======
async fn an_ended_attempt_keeps_its_claimed_worktree_until_its_source_receipt() {
    let attempt = Uuid::from_u128(203);
    for outcome in [
        RecoverOutcome::Lost,
        RecoverOutcome::TerminalRetained {
            attempt,
            generation: 1,
            managed: None,
        },
    ] {
        let rig = rig(1);
        journal(&rig, 1);
        let current = rig.layout.current(1);
        let backend = Arc::new(FakeBackend::default());
        backend
            .recovery
            .lock()
            .unwrap()
            .insert(1, [Ok(outcome), Ok(RecoverOutcome::Clean)].into());
        *backend.pending_worktree_claim.lock().unwrap() = Some(attempt);
        script(&backend, 1, vec![Step::Hang]);
        let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));

        sleep(Duration::from_secs(1)).await;
        assert!(current.join("journal").exists());
        assert_eq!(count(rig.layout.archive_dir(1)), 0);
        assert!(
            rig.layout
                .held_reason(1)
                .unwrap()
                .contains(&attempt.to_string())
        );
        assert!(backend.releases.lock().unwrap().is_empty());
        assert!(!backend.calls.lock().unwrap().contains(&"run:1".to_owned()));

        *backend.pending_worktree_claim.lock().unwrap() = None;
        write_private(&rig.layout.recovery_recorded(1), attempt.as_bytes()).unwrap();
        sleep(Duration::from_secs(70)).await;
        assert!(!current.join("journal").exists());
        assert!(backend.calls.lock().unwrap().contains(&"run:1".to_owned()));
        stop(handle, tx).await;
    }
}

#[tokio::test(start_paused = true)]
async fn retention_check_error_names_the_journal_attempt() {
    let rig = rig(1);
    journal(&rig, 1);
    let attempt = Uuid::new_v4();
    let backend = Arc::new(FakeBackend {
        retained_identity: Some(attempt),
        retention_check_error: true,
        ..Default::default()
    });
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    let why = rig.layout.held_reason(1).unwrap();
    assert!(
        why.starts_with(&format!(
            "result_source_retention_failed: attempt {attempt}:"
        )),
        "{why}"
    );
    assert!(
        why.contains("could not verify source retention receipt"),
        "{why}"
    );
    assert!(!why.contains(&Uuid::nil().to_string()));
    assert!(rig.layout.current(1).join("journal").exists());
    stop(handle, tx).await;
}

#[tokio::test(start_paused = true)]
async fn recovery_pass_limit_preserves_the_real_retention_attempt() {
    let mut rig = rig(1);
    rig.config.retry.recovery_pass_limit = 2;
    journal(&rig, 1);
    let attempt = Uuid::new_v4();
    // A known journal identity takes precedence over a stale held file.
    write_private(
        &rig.layout.slot_held(1),
        format!(
            "result_source_retention_failed: attempt {}: old",
            Uuid::new_v4()
        )
        .as_bytes(),
    )
    .unwrap();
    let backend = Arc::new(FakeBackend {
        retained_identity: Some(attempt),
        retention_check_error: true,
        ..Default::default()
    });
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [Err(()), Err(()), Err(())].into());
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(31)).await;
    assert_eq!(rig.layout.held_reason(1), None, "the slot is freed");
    let (_, archived_attempt, why) = rig.layout.last_reconciliation(1).unwrap();
    assert_eq!(archived_attempt, Some(attempt));
    assert!(
        why.starts_with(&format!(
            "result_source_retention_failed: attempt {attempt}:"
        )),
        "{why}"
    );
    assert!(why.contains("2 recoveries failed"), "{why}");
    assert!(!why.contains(&Uuid::nil().to_string()));
    stop(handle, tx).await;
}

/// The worker's bounded upload alarm is recorded as the hold's reason while the stopped attempt
/// awaits recovery. It is reported as a retry until the pass limit: the server gives the attempt's
/// work up on a hold code, and the next pass can still report it.
#[tokio::test(start_paused = true)]
async fn observation_refusal_is_a_retry_with_its_reason_until_attempt_recovers() {
    let mut rig = rig(1);
    rig.config.retry.fault_backoff_start_ms = 5_000;
    rig.config.retry.fault_backoff_max_ms = 10_000;
    let backend = Arc::new(FakeBackend {
        retained_empty: true,
        ..Default::default()
    });
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [Err(()), Err(()), Ok(RecoverOutcome::Salvaged)].into());
    script(&backend, 1, vec![Step::ObservationRefused, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    let mut unavailable = reported_slot_codes(&rig);
    for seconds in [1, 6] {
        sleep(Duration::from_secs(seconds)).await;
        assert_eq!(unavailable(), [(1, "recovery_retry".to_owned())]);
        assert!(
            rig.layout
                .held_reason(1)
                .unwrap()
                .starts_with("observation_refusal:")
        );
    }
    assert!(rig.layout.current(1).join("journal").exists());
    sleep(Duration::from_secs(22)).await;
    assert!(unavailable().is_empty());
    assert_eq!(rig.layout.held_reason(1), None);
    stop(handle, tx).await;
}

/// R24: the server's `limits.recovery_pass_limit` replaces `[retry].recovery_pass_limit`.
#[tokio::test(start_paused = true)]
async fn the_control_reply_sets_the_recovery_pass_limit() {
    let rig = rig(1);
    assert_eq!(rig.config.retry.recovery_pass_limit, 6);
    journal(&rig, 1);
    let backend = Arc::new(FakeBackend::default());
    backend
        .recovery
        .lock()
        .unwrap()
        .insert(1, [Err(()), Err(()), Err(())].into());
    script(&backend, 1, vec![Step::Hang]);
    let mut limited = reply(vec![], None).unwrap();
    limited.limits = Some(aq_protocol::NodeLimits {
        sandbox_headroom_bytes: 1,
        build_cache_keys_kept: 2,
        recovery_pass_limit: Some(2),
    });
    let (handle, tx) = start(&rig, &backend, &control(vec![Ok(limited)]));
    sleep(Duration::from_secs(31)).await;
    let (_, _, why) = rig.layout.last_reconciliation(1).expect("archived");
    assert!(why.contains("2 recoveries failed"), "{why}");
    stop(handle, tx).await;
}

/// Runs a slot whose every recovery ends as `outcome`, first with its agent running for a day,
/// then without: only the second is archived.
async fn archived_only_after_the_agent_ends(outcome: fn() -> Result<RecoverOutcome, ()>) {
    let rig = rig(1);
    journal(&rig, 1);
    let backend = Arc::new(FakeBackend {
        host_alive: true.into(),
        ..Default::default()
    });
    let outcomes = std::iter::repeat_with(outcome).take(10_000).collect();
    backend.recovery.lock().unwrap().insert(1, outcomes);
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    let archives = rig.layout.reconciliation_dir(1);
    sleep(Duration::from_secs(86_400)).await;
    assert!(rig.layout.current(1).join("journal").exists());
    assert_eq!(count(archives.clone()), 0);
    assert!(!backend.calls.lock().unwrap().contains(&"run:1".to_owned()));

    (backend.host_alive).store(false, std::sync::atomic::Ordering::SeqCst);
    sleep(Duration::from_secs(3_600)).await;
    assert_eq!(count(archives), 1);
    assert!(backend.calls.lock().unwrap().contains(&"run:1".to_owned()));
    stop(handle, tx).await;
}

#[tokio::test(start_paused = true)]
async fn passes_with_the_server_unreachable_never_archive_a_running_agent() {
    archived_only_after_the_agent_ends(|| Err(())).await;
}

#[tokio::test(start_paused = true)]
async fn the_hold_limit_never_archives_a_running_agent() {
    archived_only_after_the_agent_ends(|| Ok(RecoverOutcome::Held("sandbox_absent".into()))).await;
}
>>>>>>> refs/remotes/central/main
