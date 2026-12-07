//! Recovery of a result whose source capture or transfer failed after Stopped
//! (`SourceRetentionUnknown`): bounded retries, its own hold reasons in `service status`, and
//! the other attempts of its slot recovered regardless.
use super::*;
use recovery::{SOURCE_RETRY_BOUND, SlotRecovery, source_retries};

fn layout(dir: &Path) -> Layout {
    Layout {
        node: None,
        config_dir: dir.join("config"),
        state_root: dir.join("state"),
        runtime_root: dir.join("run"),
    }
}

/// Criterion 4: failed passes are retried (with the supervisor's back-off) up to a bound kept
/// in the slot's state, then held as `result_source_retention_failed`, which `service status`
/// shows with the attempt and its cause; a pass that recovers is never held.
#[test]
fn a_failed_source_recovery_is_retried_up_to_its_bound_then_held_with_its_own_reason() {
    const {
        assert!(
            SOURCE_RETRY_BOUND > 1 && SOURCE_RETRY_BOUND < aq_node_service::RECOVERY_RETRY_BOUND
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let attempt = Uuid::from_u128(0x5e1);
    let failed = || {
        Err(anyhow::anyhow!(
            "source finalize retention remains unconfirmed\nretry"
        ))
    };
    for _ in 1..SOURCE_RETRY_BOUND {
        let retried = source_retries(dir.path(), attempt, failed());
        assert!(retried.is_err(), "retried with back-off, not held");
    }
    let other = Uuid::from_u128(0x5e2);
    assert!(
        source_retries(dir.path(), other, failed()).is_err(),
        "counted per attempt"
    );
    let RecoverOutcome::Held(why) = source_retries(dir.path(), attempt, failed()).unwrap() else {
        panic!("held at the bound")
    };
    assert_eq!(
        why,
        format!(
            "result_source_retention_failed: attempt {attempt}: {SOURCE_RETRY_BOUND} recoveries failed, the last: source finalize retention remains unconfirmed retry"
        )
    );
    assert_eq!(hold_code(&why), "result_source_retention_failed");
    assert_eq!(hold_attempt(&why), Some(attempt));
    // The count survives a restart: the next failure holds at once, a success does not.
    assert!(matches!(
        source_retries(dir.path(), attempt, failed()),
        Ok(RecoverOutcome::Held(_))
    ));
    let recovered = source_retries(dir.path(), attempt, Ok(RecoverOutcome::Reported));
    assert_eq!(recovered.unwrap(), RecoverOutcome::Reported);

    let layout = layout(dir.path());
    write_private(&layout.slot_held(1), why.as_bytes()).unwrap();
    assert_eq!(
        slot_line(&layout, 1),
        format!("slot 1: held until the owner releases it: {why}")
    );
    let action = recovery_action("local", 1, 1, &why);
    assert!(
        action.contains(&attempt.to_string()) && action.contains("No source is invented"),
        "{action}"
    );
}

/// Criterion 3: a missing or moved stopped workspace holds at once with its own reason naming
/// the attempt (no retries spent); any other permanent hold keeps its own reason.
#[test]
fn a_missing_or_moved_workspace_is_held_at_once_and_other_holds_keep_their_reason() {
    let dir = tempfile::tempdir().unwrap();
    let attempt = Uuid::from_u128(0x5e3);
    for code in [
        "result_source_workspace_missing",
        "result_source_workspace_changed",
    ] {
        let cause = anyhow::anyhow!("result source root/workspace custody changed");
        let e = anyhow::Error::from(RecoveryHold(code, cause)).context("reconcile");
        let RecoverOutcome::Held(why) = source_retries(dir.path(), attempt, Err(e)).unwrap() else {
            panic!("{code} is held")
        };
        let expected =
            format!("{code}: attempt {attempt}: result source root/workspace custody changed");
        assert_eq!(why, expected);
        assert!(recovery_action("local", 1, 1, &why).contains("No source is invented"));
    }
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "no retry counted"
    );
    let inconsistent = RecoveryHold("journal_inconsistent", anyhow::anyhow!("mixed history"));
    let passed = source_retries(dir.path(), attempt, Err(inconsistent.into()));
    let held = held_if_permanent(passed).unwrap();
    assert_eq!(
        held,
        RecoverOutcome::Held("journal_inconsistent: mixed history".into())
    );
}

/// Criterion 3: a held or failed attempt no longer stops its slot's recovery: every attempt is
/// recovered, then the slot is held with the first hold, or else retried with the first error.
#[test]
fn a_held_or_failed_attempt_does_not_stop_the_others_in_its_slot() {
    let held = |why: &str| Ok(RecoverOutcome::Held(why.into()));
    let mut slot = SlotRecovery::default();
    slot.add(Err(anyhow::anyhow!("transfer unreachable")));
    slot.add(held("result_source_workspace_missing: attempt 1"));
    slot.add(Ok(RecoverOutcome::Salvaged));
    slot.add(held("copy_back_refused: attempt 3"));
    let first = "result_source_workspace_missing: attempt 1";
    assert_eq!(slot.finish().unwrap(), RecoverOutcome::Held(first.into()));
    let mut slot = SlotRecovery::default();
    slot.add(Ok(RecoverOutcome::Reported));
    slot.add(Err(anyhow::anyhow!("transfer unreachable")));
    slot.add(Err(anyhow::anyhow!("second")));
    let error = slot.finish().unwrap_err();
    assert_eq!(error.to_string(), "transfer unreachable");
    let mut slot = SlotRecovery::default();
    for outcome in [
        RecoverOutcome::Salvaged,
        RecoverOutcome::Reported,
        RecoverOutcome::Clean,
    ] {
        slot.add(Ok(outcome));
    }
    assert_eq!(slot.finish().unwrap(), RecoverOutcome::Salvaged);
}
