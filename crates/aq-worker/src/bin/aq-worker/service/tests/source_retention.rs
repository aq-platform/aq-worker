//! Recovery of a result whose source capture or transfer failed after Stopped
//! (`SourceRetentionUnknown`): bounded retries, its own hold reasons in `service status`, and
//! the other attempts of its slot recovered regardless.
use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use recovery::{SlotRecovery, recover_slot};

const SOURCE_RETRY_BOUND: u32 = aq_node_service::RECOVERY_RETRY_BOUND - 1;

async fn source_retries(
    state: &Path,
    attempt: Uuid,
    recover: impl Future<Output = Result<RecoverOutcome>> + Send,
) -> Result<RecoverOutcome> {
    recovery::source_retries(state, attempt, SOURCE_RETRY_BOUND, recover, async {
        panic!("only a refusal needs a server release lookup")
    })
    .await
}

async fn serve(app: Router, node_id: Uuid) -> (WorkerConfig, tokio::task::JoinHandle<()>) {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker = WorkerConfig {
        server_url: format!("http://{}", socket.local_addr().unwrap()),
        node_id,
        credential: Uuid::from_u128(47).to_string(),
        cf_client_id: None,
        cf_client_secret: None,
    };
    let handle = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    (worker, handle)
}

#[tokio::test]
async fn a_source_transfer_exhausted_by_503s_recovers_once_its_archive_is_retried() {
    use aq_worker::transfer_client::{TransferClient, TransferHttpError};
    use aq_worker_protocol::{
        CentralRetentionReceipt, NodeIdentity, ObjectAlgorithm, ObjectId, TransferStatus,
        TransferStatusRequest,
    };
    use std::sync::atomic::{AtomicU32, Ordering};

    let node_id = Uuid::new_v4();
    let request = TransferStatusRequest {
        identity: NodeIdentity {
            node_id,
            boot_id: Uuid::new_v4(),
        },
        operation_id: Uuid::new_v4(),
        transfer_id: Uuid::new_v4(),
    };
    let expected = request.clone();
    let calls = Arc::new(AtomicU32::new(0));
    let endpoint_calls = calls.clone();
    const OUTAGE_PASSES: u32 = 8;
    let app = Router::new().route(
        "/v1/execution/sources/finalize",
        post(move |Json(got): Json<TransferStatusRequest>| {
            let expected = expected.clone();
            let endpoint_calls = endpoint_calls.clone();
            async move {
                assert_eq!(
                    got, expected,
                    "each retry reuses the original transfer and operation"
                );
                if endpoint_calls.fetch_add(1, Ordering::SeqCst) < OUTAGE_PASSES {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                Json(TransferStatus {
                    transfer_id: got.transfer_id,
                    manifest_offset: 3,
                    bundle_offset: 0,
                    receipt: Some(CentralRetentionReceipt {
                        receipt_id: Uuid::new_v4(),
                        transfer_id: got.transfer_id,
                        repository_id: Uuid::new_v4(),
                        binding_generation: 1,
                        source: ObjectId {
                            algorithm: ObjectAlgorithm::Sha1,
                            hex: "a".repeat(40),
                        },
                        retention_handle: Uuid::new_v4(),
                        manifest_digest: "b".repeat(64),
                    }),
                })
                .into_response()
            }
        }),
    );
    let (worker, server) = serve(app, node_id).await;
    let transfer = TransferClient::from_config(&worker, 1).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let attempt = Uuid::new_v4();
    let pass = || async {
        let status = transfer.finalize(&request).await?;
        assert!(status.receipt.is_some());
        Ok(RecoverOutcome::Salvaged)
    };
    let expected = RecoverOutcome::Exhausted(format!(
        "result_source_retention_failed: attempt {attempt}: {SOURCE_RETRY_BOUND} recovery passes used: source transfer endpoint returned 503 Service Unavailable"
    ));
    for _ in 1..SOURCE_RETRY_BOUND {
        let error = source_retries(dir.path(), attempt, pass())
            .await
            .unwrap_err();
        assert!(error.is::<TransferHttpError>());
    }
    assert_eq!(
        source_retries(dir.path(), attempt, pass()).await.unwrap(),
        expected
    );
    // The untagged file written by the older worker at the same bound is exhausted at once.
    let failures = dir.path().join(format!("result-source-{attempt}.failures"));
    std::fs::write(
        &failures,
        "5\nsource transfer endpoint returned 503 Service Unavailable",
    )
    .unwrap();
    assert_eq!(
        source_retries(dir.path(), attempt, pass()).await.unwrap(),
        expected
    );
    assert_eq!(calls.load(Ordering::SeqCst), SOURCE_RETRY_BOUND);
    // A requested archive recovery removes the count; the same transfer then goes on.
    std::fs::remove_file(&failures).unwrap();
    for _ in SOURCE_RETRY_BOUND..OUTAGE_PASSES {
        assert!(source_retries(dir.path(), attempt, pass()).await.is_err());
    }
    assert_eq!(
        source_retries(dir.path(), attempt, pass()).await.unwrap(),
        RecoverOutcome::Salvaged
    );
    assert_eq!(calls.load(Ordering::SeqCst), OUTAGE_PASSES + 1);
    server.abort();
}

#[tokio::test]
async fn a_saved_git_403_releases_only_an_attempt_aq_confirms_released() {
    use aq_admission::{
        ArtifactRef, Digest, LaunchBinding, SessionIdentity, Text,
        control::{
            ControlReply, CurrentAuthority, CurrentPhase, FailureCode, LaunchOwner, ReconcileEntry,
            ReconcilePage, Versions,
        },
        transport::{JournalEvidence, Reconcile, ReconcileAttempt, WorkerIdentity},
    };
    use aq_worker::native::http::NativeClient;
    use std::sync::atomic::{AtomicU32, Ordering};

    let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/terminal-retention-v1.json"
    )))
    .unwrap();
    let stopped = &fixture["request"];
    let binding: LaunchBinding = serde_json::from_value(stopped["binding"].clone()).unwrap();
    let SessionIdentity::Remote {
        node_id, boot_id, ..
    } = binding.session
    else {
        panic!("remote binding")
    };
    let owner: LaunchOwner = serde_json::from_value(stopped["owner"].clone()).unwrap();
    let grant_id = serde_json::from_value(stopped["grant_id"].clone()).unwrap();
    let stopped_receipt: ArtifactRef =
        serde_json::from_value(stopped["stopped_receipt"].clone()).unwrap();
    let attempt = binding.attempt_id;
    let request = Reconcile {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: WorkerIdentity { node_id, boot_id },
        after_attempt: None,
        limit: 1,
        attempts: vec![ReconcileAttempt {
            binding: binding.clone(),
            guardian_id: owner.guardian_id,
            launch_id: owner.launch_id,
            last_grant_id: Some(grant_id),
            journal: JournalEvidence::Recorded {
                revision: 8,
                digest: Digest::of(b"journal"),
            },
        }],
    };
    let calls = Arc::new(AtomicU32::new(0));
    let app = Router::new().route(
        "/v1/worker/profiled/reconcile",
        post(
            move |headers: axum::http::HeaderMap, Json(got): Json<Reconcile>| {
                // The live server refused a released stopped attempt (2026-12-20).
                let call = calls.fetch_add(1, Ordering::SeqCst);
                let phase = if call <= 1 {
                    CurrentPhase::Stopped {
                        owner: owner.clone(),
                        grant_id,
                        stopped_receipt: stopped_receipt.clone(),
                    }
                } else {
                    CurrentPhase::Released {
                        release: ArtifactRef {
                            id: Text::new(format!("release/{attempt}")).unwrap(),
                            version: Text::new("1").unwrap(),
                            digest: Digest::of(b"released"),
                        },
                    }
                };
                let binding = binding.clone();
                async move {
                    assert_eq!(got.attempts[0].binding, binding);
                    assert_eq!(got.attempts[0].last_grant_id, Some(grant_id));
                    Json(ControlReply::Reconciled(ReconcilePage {
                        schema_version: 1,
                        operation_id: got.operation_id,
                        identity: got.identity,
                        delivery_nonce: headers["aq-delivery-nonce"]
                            .to_str()
                            .unwrap()
                            .parse()
                            .unwrap(),
                        server_time_ms: 10_000,
                        attempts: vec![if call == 0 {
                            ReconcileEntry::Refused {
                                attempt_id: attempt,
                                code: FailureCode::RecoveryRequired,
                            }
                        } else {
                            ReconcileEntry::Current {
                                authority: Box::new(CurrentAuthority {
                                    binding,
                                    versions: Versions {
                                        record_revision: 3,
                                        authority_revision: 2,
                                        grant_revision: 1,
                                    },
                                    phase,
                                }),
                            }
                        }],
                        next_after: None,
                    }))
                }
            },
        ),
    );
    let (worker, server) = serve(app, node_id).await;
    let client = NativeClient::from_config(&worker).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(format!("result-source-{attempt}.failures")),
        "5\ngit ls-remote failed: The requested URL returned error: 403",
    )
    .unwrap();
    let check = || {
        recovery::source_retries(
            dir.path(),
            attempt,
            SOURCE_RETRY_BOUND,
            async { panic!("the refused Git operation is not repeated") },
            recovery::confirmed_release(&client, &request),
        )
    };
    let refused = recovery::confirmed_release(&client, &request).await;
    assert!(
        format!("{:#}", refused.unwrap_err()).contains("RecoveryRequired"),
        "a refused reconciliation is an error, not a silent no"
    );
    assert!(
        matches!(check().await.unwrap(), RecoverOutcome::Exhausted(why) if why.contains("403"))
    );
    assert_eq!(check().await.unwrap(), RecoverOutcome::Released);
    server.abort();
}

fn layout(dir: &Path) -> Layout {
    Layout {
        node: None,
        config_dir: dir.join("config"),
        state_root: dir.join("state"),
        runtime_root: dir.join("run"),
    }
}

/// Criterion 4: failed passes are retried (with the supervisor's back-off) up to a bound kept
/// in the slot's state, then exhausted as `result_source_retention_failed`
/// with the attempt and its cause.
#[tokio::test]
async fn a_failed_source_recovery_is_retried_up_to_its_bound_then_exhausted_with_its_own_reason() {
    const {
        assert!(
            SOURCE_RETRY_BOUND > 1 && SOURCE_RETRY_BOUND < aq_node_service::RECOVERY_RETRY_BOUND
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let attempt = Uuid::from_u128(0x5e1);
    let failed = || async {
        Err(anyhow::anyhow!(
            "source finalize retention remains unconfirmed\nretry"
        ))
    };
    for _ in 1..SOURCE_RETRY_BOUND {
        let retried = source_retries(dir.path(), attempt, failed()).await;
        assert!(retried.is_err(), "retried with back-off, not held");
    }
    let other = Uuid::from_u128(0x5e2);
    assert!(
        source_retries(dir.path(), other, failed()).await.is_err(),
        "counted per attempt"
    );
    let RecoverOutcome::Exhausted(why) =
        source_retries(dir.path(), attempt, failed()).await.unwrap()
    else {
        panic!("exhausted at the bound")
    };
    assert_eq!(
        why,
        format!(
            "result_source_retention_failed: attempt {attempt}: {SOURCE_RETRY_BOUND} recovery passes used: source finalize retention remains unconfirmed retry"
        )
    );
    assert_eq!(hold_code(&why), "result_source_retention_failed");
    assert_eq!(hold_attempt(&why), Some(attempt));
    let rechecked = source_retries(dir.path(), attempt, async {
        panic!("an exhausted attempt must never start another source recovery pass")
    })
    .await
    .unwrap();
    assert_eq!(rechecked, RecoverOutcome::Exhausted(why.clone()));

    let layout = layout(dir.path());
    write_private(&layout.slot_held(1), why.as_bytes()).unwrap();
    assert_eq!(
        slot_line(&layout, 1),
        format!("slot 1: held until the owner releases it: {why}")
    );
    let action = recovery_action("local", 1, 1, &why);
    assert!(
        action.contains(&attempt.to_string()) && action.contains("source retention is held"),
        "{action}"
    );
}

/// Criterion 3: a missing or moved stopped workspace holds at once with its own reason naming
/// the attempt, and later passes leave the held source alone.
#[tokio::test]
async fn a_missing_or_moved_workspace_is_held_at_once_and_other_holds_keep_their_reason() {
    let dir = tempfile::tempdir().unwrap();
    for (index, code) in [
        "result_source_workspace_missing",
        "result_source_workspace_changed",
    ]
    .into_iter()
    .enumerate()
    {
        let attempt = Uuid::from_u128(0x5e3 + index as u128);
        let cause = anyhow::anyhow!("result source root/workspace custody changed");
        let e = anyhow::Error::from(RecoveryHold(code, cause)).context("reconcile");
        let RecoverOutcome::Held(why) = source_retries(dir.path(), attempt, async { Err(e) })
            .await
            .unwrap()
        else {
            panic!("{code} is held")
        };
        let expected =
            format!("{code}: attempt {attempt}: result source root/workspace custody changed");
        assert_eq!(why, expected);
        assert!(recovery_action("local", 1, 1, &why).contains("source retention is held"));
        let rechecked = source_retries(dir.path(), attempt, async {
            panic!("a permanently held attempt must not mutate source again")
        })
        .await
        .unwrap();
        assert_eq!(rechecked, RecoverOutcome::Held(why));
    }
    let attempt = Uuid::from_u128(0x5e5);
    let inconsistent = RecoveryHold("journal_inconsistent", anyhow::anyhow!("mixed history"));
    let passed = source_retries(dir.path(), attempt, async { Err(inconsistent.into()) }).await;
    let held = held_if_permanent(passed).unwrap();
    assert_eq!(
        held,
        RecoverOutcome::Held("journal_inconsistent: mixed history".into())
    );
}

/// Criterion 3: a held or failed attempt no longer stops its slot's recovery: every attempt is
/// recovered, then the slot is held with the first hold, or else retried with the first error.
#[tokio::test]
async fn a_held_or_failed_attempt_does_not_stop_the_others_in_its_slot() {
    let attempts: Vec<_> = (1..=4).map(Uuid::from_u128).collect();
    let first = "result_source_workspace_missing: attempt 1";
    let mut visited = Vec::new();
    let result = recover_slot(attempts.clone(), |attempt| {
        visited.push(attempt);
        async move {
            match attempt.as_u128() {
                1 => Err(anyhow::anyhow!("transfer unreachable")),
                2 => Ok(RecoverOutcome::Held(first.into())),
                3 => Ok(RecoverOutcome::Salvaged),
                4 => Ok(RecoverOutcome::Held("copy_back_refused: attempt 3".into())),
                _ => unreachable!(),
            }
        }
    })
    .await;
    assert_eq!(visited, attempts);
    assert_eq!(result.unwrap(), RecoverOutcome::Held(first.into()));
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
    let parking = || RecoverOutcome::OwnerWaitHeld("owner-wait parking receipt is missing".into());
    for outcomes in [
        [
            parking(),
            RecoverOutcome::Exhausted("result recovery ended".into()),
        ],
        [
            RecoverOutcome::Exhausted("result recovery ended".into()),
            parking(),
        ],
    ] {
        let mut slot = SlotRecovery::default();
        for outcome in outcomes {
            slot.add(Ok(outcome));
        }
        assert_eq!(slot.finish().unwrap(), parking());
    }
}

#[tokio::test]
async fn an_interrupted_salvage_hold_is_reported_and_rechecked_without_using_the_error_budget() {
    let dir = tempfile::tempdir().unwrap();
    let attempt = Uuid::new_v4();
    let recovered = recovery::disposition(
        attempt,
        Ok(SalvageDisposition::Unsalvageable(
            "no_sandbox_executor",
            None,
        )),
    )
    .unwrap();
    let result = source_retries(dir.path(), attempt, async { Ok(recovered) })
        .await
        .unwrap();
    let RecoverOutcome::Held(why) = &result else {
        panic!("a permanent salvage hold")
    };
    assert_eq!(
        aq_machine_load::slot_availability::public_code(why),
        "no_sandbox_executor"
    );
    let saved =
        std::fs::read_to_string(dir.path().join(format!("result-source-{attempt}.failures")))
            .unwrap();
    assert_eq!(saved, "0\n");
    let again = source_retries(dir.path(), attempt, async { Ok(RecoverOutcome::Salvaged) })
        .await
        .unwrap();
    assert_eq!(again, RecoverOutcome::Salvaged);
}

#[tokio::test]
async fn lfs_checkpoint_transfer_errors_classify_transient_vs_refused_for_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let transient = Uuid::from_u128(0x701);
    for _ in 0..SOURCE_RETRY_BOUND {
        let _ = source_retries(dir.path(), transient, async {
            Err(anyhow::anyhow!(
                "LFS candidate transfer refused (502 Bad Gateway)"
            ))
        })
        .await;
    }
    let outcome = source_retries(dir.path(), transient, async {
        Err(anyhow::anyhow!("LFS candidate reply interrupted"))
    })
    .await
    .unwrap();
    assert!(
        matches!(outcome, RecoverOutcome::Exhausted(_)),
        "transient LFS failures are bounded: {outcome:?}"
    );
    let refused = Uuid::from_u128(0x702);
    let released = recovery::source_retries(
        dir.path(),
        refused,
        SOURCE_RETRY_BOUND,
        async {
            Err(anyhow::anyhow!(
                "LFS candidate transfer refused (403 Forbidden)"
            ))
        },
        async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(released, RecoverOutcome::Released);
}

/// aq-worker e6f06260 (attempt 58f6c710): an owed push is ended without landing only on a
/// refusal of this attempt's publication (HTTP 403) that AQ confirms by a reconcile that answers `Released` (`recovery::confirmed_release`). A 5xx, a reset or
/// refused connection, a timeout and an unconfirmed 403 never end it: the slot stays held.
#[tokio::test]
async fn an_owed_push_refusal_is_final_only_when_aq_confirms_the_attempt_gone() {
    use owed_push::final_refusal;
    let attempt = Uuid::from_u128(0x58f6_c710);
    let refused = |of: Uuid| {
        anyhow::Error::from(aq_node_git::PublicationRefused {
            attempt: of,
            target: "refs/heads/aq/b9df5a1c".into(),
        })
        .context(format!("owed push of attempt {of}"))
    };
    let unasked = || async { panic!("only a 403 refusal asks AQ") };
    for ordinary in [
        "push to refs/heads/aq/b9df5a1c failed 3 times: error: RPC failed; HTTP 500 curl 22 \
         The requested URL returned error: 500",
        "git ls-remote failed (Some(128)): fatal: unable to access 'https://aq/': \
         The requested URL returned error: 503",
        "push to refs/heads/aq/b9df5a1c failed 3 times: Recv failure: Connection reset by peer",
        "git ls-remote failed (Some(128)): fatal: unable to access 'https://aq/': \
         Failed to connect to aq port 443: Connection refused",
        "push to refs/heads/aq/b9df5a1c failed 3 times: Operation timed out after 30000 \
         milliseconds with 0 bytes received",
        // A 403 in text only (an edge refusal, say) is not the typed publication refusal.
        "git ls-remote failed (Some(128)): fatal: unable to access 'https://aq/': \
         The requested URL returned error: 403",
    ] {
        let error = anyhow::anyhow!("{ordinary}");
        assert!(
            !final_refusal(attempt, &error, unasked()).await,
            "{ordinary}"
        );
    }
    // Another attempt's refusal says nothing about this one.
    let other = refused(Uuid::from_u128(0x1af2_84ff));
    assert!(!final_refusal(attempt, &other, unasked()).await);
    // A 403 AQ does not confirm (still held, a failed or refused reconcile) is retried.
    let error = refused(attempt);
    assert!(!final_refusal(attempt, &error, async { Ok(false) }).await);
    let lookup = async { anyhow::bail!("the server refused to reconcile: RecoveryRequired") };
    assert!(!final_refusal(attempt, &error, lookup).await);
    // Confirmed by a reconcile that answers Released.
    assert!(final_refusal(attempt, &error, async { Ok(true) }).await);
}
