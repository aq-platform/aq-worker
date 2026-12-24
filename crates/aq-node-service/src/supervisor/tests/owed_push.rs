//! aq-server dd06277d (task 5cd7c5ec, attempt d017bc96): a stopped attempt whose finished work
//! was never pushed lost it when its slot was freed before the checkpoint. A slot whose
//! `current` still owes its task branch a source push is never archived (freed) until that push
//! lands, whatever ended or released the attempt; failed pushes are retried with backoff, and
//! a bounded give-up is recorded with the workspace kept in place.
use super::*;

const ATTEMPT: Uuid = Uuid::from_u128(0xd017_bc96);

fn owing(push_failures: u32) -> Arc<FakeBackend> {
    let backend = Arc::new(FakeBackend {
        push_failures: Mutex::new(push_failures),
        ..Default::default()
    });
    backend.owed.lock().unwrap().insert(1, ATTEMPT);
    backend
}
fn calls(backend: &FakeBackend) -> Vec<String> {
    backend.calls.lock().unwrap().clone()
}
fn runs(backend: &FakeBackend) -> usize {
    calls(backend).iter().filter(|c| *c == "run:1").count()
}

/// The 5cd7c5ec sequence: the attempt stops normally, its result retention is not what holds
/// it, and its finished work is still unpushed. The slot used to be archived (freed) at once,
/// before any checkpoint reached the task branch. Now it stays held with its workspace until
/// the retried push lands, and only then takes new work.
#[tokio::test(start_paused = true)]
async fn a_stopped_attempt_keeps_its_slot_and_workspace_until_its_owed_push_lands() {
    let mut rig = rig(1);
    rig.config.retry.fault_backoff_start_ms = 5_000;
    rig.config.retry.fault_backoff_max_ms = 10_000;
    let backend = owing(2);
    script(&backend, 1, vec![Step::Finished, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));

    sleep(Duration::from_secs(1)).await;
    let current = rig.layout.current(1);
    assert!(
        current.join("journal").exists(),
        "the stopped attempt's workspace is not archived while its push is owed"
    );
    assert_eq!(count(rig.layout.archive_dir(1)), 0);
    assert_eq!(runs(&backend), 1, "the slot is not freed before the push");
    let held = rig.layout.held_reason(1).expect("a recorded hold");
    assert!(
        held.starts_with(&format!(
            "result_source_retention_failed: attempt {ATTEMPT}: owed source push"
        )) && held.contains("connection reset"),
        "{held}"
    );
    assert!(held.contains("1 of 6"), "{held}");

    // Backoff: the second push after 5 s, the third after 10 s more.
    sleep(Duration::from_secs(5)).await;
    assert_eq!(
        calls(&backend),
        ["run:1", "recover:1", "push:1", "recover:1", "push:1"]
    );
    assert!(current.join("journal").exists());
    sleep(Duration::from_secs(10)).await;
    assert_eq!(
        calls(&backend),
        [
            "run:1",
            "recover:1",
            "push:1",
            "recover:1",
            "push:1",
            "recover:1",
            "push:1",
            "run:1"
        ]
    );
    assert_eq!(rig.layout.held_reason(1), None);
    assert_eq!(
        count(rig.layout.archive_dir(1)),
        1,
        "archived after the push"
    );
    stop(handle, tx).await;
}

/// The server's release order (or a release recovery found) outranks the journal, but not an
/// owed push: the released slot is archived only after the push lands. An existing release
/// marker does not cut the push's backoff short.
#[tokio::test(start_paused = true)]
async fn a_released_slot_is_freed_only_after_its_owed_push_lands() {
    for released_by_server in [true, false] {
        let rig = rig(1);
        journal(&rig, 1);
        let backend = owing(1);
        let outcome = || match released_by_server {
            true => Ok(RecoverOutcome::Held("journal_inconsistent".into())),
            false => Ok(RecoverOutcome::Released),
        };
        backend
            .recovery
            .lock()
            .unwrap()
            .insert(1, [outcome(), outcome()].into());
        if released_by_server {
            write_private(&rig.layout.current(1).join(SERVER_RELEASED), b"op").unwrap();
        }
        script(&backend, 1, vec![Step::Hang]);
        let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
        sleep(Duration::from_secs(1)).await;
        assert!(rig.layout.current(1).join("journal").exists());
        assert_eq!(calls(&backend), ["recover:1", "push:1"]);
        assert!(
            (rig.layout.held_reason(1))
                .is_some_and(|why| why.starts_with("result_source_retention_failed")),
        );
        // The default fault backoff (30 s) applies, release marker or not.
        sleep(Duration::from_secs(20)).await;
        assert_eq!(calls(&backend), ["recover:1", "push:1"]);
        sleep(Duration::from_secs(15)).await;
        assert_eq!(
            calls(&backend),
            ["recover:1", "push:1", "recover:1", "push:1", "run:1"]
        );
        assert!(!rig.layout.current(1).join("journal").exists(), "archived");
        assert_eq!(rig.layout.held_reason(1), None);
        stop(handle, tx).await;
    }
}

/// A lost attempt (D2 ruling C) frees its slot only once its owed push lands, too.
#[tokio::test(start_paused = true)]
async fn a_lost_attempt_with_an_owed_push_keeps_its_slot_until_the_push() {
    let rig = rig(1);
    journal(&rig, 1);
    let backend = owing(1);
    let lost = || Ok(RecoverOutcome::Lost);
    (backend.recovery.lock().unwrap()).insert(1, [lost(), lost()].into());
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert!(rig.layout.current(1).join("journal").exists());
    assert_eq!(runs(&backend), 0);
    sleep(Duration::from_secs(35)).await;
    assert_eq!(
        calls(&backend),
        ["recover:1", "push:1", "recover:1", "push:1", "run:1"]
    );
    assert_eq!(count(rig.layout.archive_dir(1)), 1);
    stop(handle, tx).await;
}

/// Bounded give-up: after the pass limit the reason is recorded (hold and record beside the
/// journal) and the workspace stays in `current` for recovery. The held slot's rechecks still
/// try the push, and the slot is freed once one lands.
#[tokio::test(start_paused = true)]
async fn a_given_up_push_is_recorded_and_keeps_the_workspace() {
    let mut rig = rig(1);
    rig.config.retry.recovery_pass_limit = 2;
    let backend = owing(u32::MAX);
    script(&backend, 1, vec![Step::Finished, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    let pushes = || calls(&backend).iter().filter(|c| *c == "push:1").count();

    // The first failure at once, the second after the 30 s backoff: the bound.
    sleep(Duration::from_secs(40)).await;
    assert_eq!(pushes(), 2);
    let current = rig.layout.current(1);
    assert!(current.join("journal").exists(), "the workspace is kept");
    assert_eq!(count(rig.layout.archive_dir(1)), 0);
    let held = rig.layout.held_reason(1).expect("a recorded hold");
    assert!(
        held.starts_with(&format!(
            "result_source_retention_failed: attempt {ATTEMPT}: owed source push given up after 2 failed pushes"
        )) && held.contains("connection reset"),
        "{held}"
    );
    let record: serde_json::Value = serde_json::from_slice(
        &std::fs::read(current.join(format!("owed-push-{ATTEMPT}.given-up.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(record["attempt_id"], ATTEMPT.to_string());
    assert_eq!(record["failed_pushes"], 2);
    assert!(
        (record["reason"].as_str()).is_some_and(|r| r.contains("connection reset")),
        "{record}"
    );
    assert_eq!(record["workspace"], current.display().to_string());
    assert_eq!(runs(&backend), 1);

    // Held, not freed: the recheck (every minute) tries again and frees it once a push lands.
    *backend.push_failures.lock().unwrap() = 0;
    sleep(Duration::from_secs(70)).await;
    assert_eq!(pushes(), 3);
    assert_eq!(runs(&backend), 2, "{:?}", calls(&backend));
    assert_eq!(rig.layout.held_reason(1), None);
    assert_eq!(count(rig.layout.archive_dir(1)), 1);
    let archived = (rig.layout.archive_dir(1).read_dir().unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(
        archived
            .join(format!("owed-push-{ATTEMPT}.given-up.json"))
            .exists(),
        "the give-up record stays with the archived workspace"
    );
    stop(handle, tx).await;
}

/// A check that cannot tell whether a push is owed holds the slot (fails closed).
#[tokio::test(start_paused = true)]
async fn an_unknown_owed_push_holds_the_slot() {
    struct Unknown(FakeBackend);
    #[async_trait::async_trait]
    impl SlotBackend for Unknown {
        async fn run_attempt(
            &self,
            ctx: SlotContext,
            shutdown: watch::Receiver<bool>,
            pause: watch::Receiver<bool>,
        ) -> Result<AttemptOutcome> {
            self.0.run_attempt(ctx, shutdown, pause).await
        }
        async fn recover(&self, ctx: SlotContext) -> Result<RecoverOutcome> {
            self.0.recover(ctx).await
        }
        fn retained_attempts(&self, _: &SlotContext) -> Result<Vec<Uuid>> {
            Ok(vec![])
        }
        async fn release_claimed(&self, ctx: SlotContext) -> Result<usize> {
            self.0.release_claimed(ctx).await
        }
        async fn owed_push(&self, _: &SlotContext) -> Result<Option<Uuid>> {
            anyhow::bail!("worktree unreadable")
        }
    }
    let rig = rig(1);
    let backend = Arc::new(Unknown(FakeBackend::default()));
    script(&backend.0, 1, vec![Step::Finished, Step::Hang]);
    let mut layout = Layout::for_service(&rig.layout.config_dir, &rig.config);
    layout.node = rig.layout.node;
    let sup = Supervisor::new(
        rig.config.clone(),
        layout,
        backend.clone(),
        control(vec![reply(vec![], None)]),
        Arc::new(FakeGit),
    );
    let (tx, rx) = watch::channel(false);
    let handle = tokio::spawn(sup.run(rx));
    sleep(Duration::from_secs(1)).await;
    assert!(rig.layout.current(1).join("journal").exists());
    assert!(
        (rig.layout.held_reason(1)).is_some_and(|why| why.contains("worktree unreadable")),
        "{:?}",
        rig.layout.held_reason(1)
    );
    assert_eq!(count(rig.layout.archive_dir(1)), 0);
    assert_eq!(runs(&backend.0), 1);
    stop(handle, tx).await;
}

/// The slot report the server reads (`code` per listed slot), as sent at `at_ms`.
fn listed(rig: &Rig, at_ms: u64) -> Vec<(u32, String)> {
    let mut history = rig.history.lock().unwrap();
    let report = history.snapshot(Uuid::nil(), Uuid::nil(), 1, at_ms);
    report
        .expect("a complete slot report")
        .unavailable
        .into_iter()
        .map(|s| (s.slot, s.code))
        .collect()
}

/// X7 hosted run 50941337944: the server settled a stopped attempt as if its slot were freed,
/// one second after its stop receipt and before its source push and result, because the
/// worker's slot report did not list the slot. From its stop until it is settled, the slot is
/// listed: `finishing_attempt` while the result is unreported, then the push hold while the
/// push is owed. It leaves the list only once the push lands and the slot takes work again.
#[tokio::test(start_paused = true)]
async fn a_stopped_attempt_keeps_its_slot_listed_until_its_result_and_push_land() {
    let mut rig = rig(1);
    rig.config.retry.fault_backoff_start_ms = 5_000;
    rig.config.retry.fault_backoff_max_ms = 10_000;
    let backend = owing(1);
    rig.history = backend.session.recovery_slots.clone();
    let (reported, result) = watch::channel(false);
    script(&backend, 1, vec![Step::Finishing(result), Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    let finishing = vec![(1, crate::session::FINISHING_ATTEMPT.to_string())];

    sleep(Duration::from_secs(1)).await;
    let at = wall() + 1_000;
    assert_eq!(listed(&rig, at), finishing, "stopped, result not reported");
    sleep(Duration::from_secs(60)).await;
    assert_eq!(
        listed(&rig, at + 1),
        finishing,
        "however long the result takes"
    );

    reported.send_replace(true);
    sleep(Duration::from_secs(1)).await;
    let held = listed(&rig, at + 2);
    assert_eq!(held.len(), 1);
    assert_eq!(
        held[0].1, "result_source_retention_failed",
        "its push is owed"
    );
    assert_eq!(runs(&backend), 1);

    sleep(Duration::from_secs(6)).await;
    assert_eq!(runs(&backend), 2, "{:?}", calls(&backend));
    assert_eq!(listed(&rig, at + 3), [], "settled: the slot is free");
    stop(handle, tx).await;
}

/// aq-worker e6f06260 (attempt 58f6c710, desktop-pg slot 6): the server settled the attempt and
/// admitted a replacement, so every owed push was refused with 403 and the slot stayed held for
/// good. A refusal the server confirms (the attempt no longer holds its task) is final: the
/// commit is kept under `refs/aq-kept/<attempt>`, the disposition is recorded with the ref and
/// commit, and the slot is freed.
const REFUSED: &str = "publication of refs/heads/aq/task refused (HTTP 403)";
fn refused(confirmed: bool) -> Arc<FakeBackend> {
    let backend = owing(u32::MAX);
    *backend.push_error.lock().unwrap() = Some(REFUSED);
    (backend.superseded).store(confirmed, std::sync::atomic::Ordering::SeqCst);
    backend
}
fn kept_record(rig: &Rig) -> serde_json::Value {
    let archived = (rig.layout.archive_dir(1).read_dir().unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    let record = archived.join(format!("owed-push-{ATTEMPT}.kept.json"));
    serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_push_the_server_refuses_for_good_keeps_its_commit_and_frees_the_slot() {
    let rig = rig(1);
    let backend = refused(true);
    script(&backend, 1, vec![Step::Finished, Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        calls(&backend),
        ["run:1", "recover:1", "push:1", "keep:1", "run:1"]
    );
    assert_eq!(rig.layout.held_reason(1), None, "the slot is freed");
    assert_eq!(count(rig.layout.archive_dir(1)), 1);
    let record = kept_record(&rig);
    assert_eq!(record["attempt_id"], ATTEMPT.to_string());
    assert_eq!(record["disposition"], "superseded_push_retained_locally");
    assert_eq!(record["kept_in"], "local_ref");
    assert_eq!(record["reference"], format!("refs/aq-kept/{ATTEMPT}"));
    assert_eq!(record["commit"], "86b330a0".repeat(5));
    assert_eq!(record["server_released"], false);
    assert!(
        (record["refusal"].as_str()).is_some_and(|r| r.contains("HTTP 403")),
        "{record}"
    );
    stop(handle, tx).await;
}

/// The server's slot release (operation 63d0b449) for an attempt whose owed push it refuses
/// ends the owed push the same way: the commit is kept and the slot freed, without waiting for
/// a confirmation of the refusal.
#[tokio::test(start_paused = true)]
async fn a_server_release_ends_a_refused_owed_push() {
    let rig = rig(1);
    journal(&rig, 1);
    let backend = refused(false);
    let held = || Ok(RecoverOutcome::Held("journal_inconsistent".into()));
    (backend.recovery.lock().unwrap()).insert(1, [held(), held()].into());
    write_private(&rig.layout.current(1).join(SERVER_RELEASED), b"op").unwrap();
    script(&backend, 1, vec![Step::Hang]);
    let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(calls(&backend), ["recover:1", "push:1", "keep:1", "run:1"]);
    assert_eq!(rig.layout.held_reason(1), None);
    let record = kept_record(&rig);
    assert_eq!(record["disposition"], "superseded_push_retained_locally");
    assert_eq!(record["reference"], format!("refs/aq-kept/{ATTEMPT}"));
    assert_eq!(record["server_released"], true);
    stop(handle, tx).await;
}

/// A 403 the server does not confirm, and any refusal whose commit could not be kept, is not
/// final: the slot stays held, names the attempt and retries the push.
#[tokio::test(start_paused = true)]
async fn an_unconfirmed_or_unkept_refusal_keeps_the_slot_and_retries() {
    for keep_fails in [false, true] {
        let rig = rig(1);
        let backend = refused(keep_fails);
        (backend.keep_fails).store(keep_fails, std::sync::atomic::Ordering::SeqCst);
        script(&backend, 1, vec![Step::Finished, Step::Hang]);
        let (handle, tx) = start(&rig, &backend, &control(vec![reply(vec![], None)]));
        sleep(Duration::from_secs(1)).await;
        let held = rig.layout.held_reason(1).expect("a recorded hold");
        assert!(
            held.starts_with(&format!(
                "result_source_retention_failed: attempt {ATTEMPT}: owed source push failed (1 of"
            )) && held.contains("HTTP 403"),
            "{held}"
        );
        assert_eq!(keep_fails, held.contains("node repository unwritable"));
        assert!(rig.layout.current(1).join("journal").exists());
        assert_eq!(count(rig.layout.archive_dir(1)), 0);
        sleep(Duration::from_secs(35)).await;
        let pushes = calls(&backend).iter().filter(|c| *c == "push:1").count();
        assert_eq!(pushes, 2, "retried with the fault backoff");
        assert_eq!(runs(&backend), 1, "not freed");
        assert!(rig.layout.held_reason(1).is_some());
        stop(handle, tx).await;
    }
}
