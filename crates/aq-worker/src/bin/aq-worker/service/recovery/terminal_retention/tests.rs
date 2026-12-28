use super::*;
use aq_node_git::test_support::{Central, config, git, remote};
use std::os::unix::fs::PermissionsExt;

fn current(dir: &Path, attempt: Uuid) -> PathBuf {
    let root = dir.join("current");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    write_private(&tr::path(&root, attempt, "request"), b"original request").unwrap();
    root
}

#[test]
fn journaled_terminal_retention_final_refusal_and_confirmed_release_keep_the_commit() {
    let central = Central::start();
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for refused in [true, false] {
            let slot = dir
                .path()
                .join(if refused { "superseded" } else { "released" });
            std::fs::create_dir(&slot).unwrap();
            let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/terminal-retention-v1.json"
            )))
            .unwrap();
            let mut request: tr::Request =
                serde_json::from_value(fixture["request"].clone()).unwrap();
            request.operation_id = Uuid::new_v4();
            let attempt = request.binding.attempt_id;
            let root = current(&slot, attempt);
            let node = config(&slot).node(remote(&central));
            let grant = central.grant(&attempt.to_string(), None);
            let worktree = root.join("checkout");
            node.start(attempt, worktree.clone(), grant.clone())
                .await
                .unwrap();
            std::fs::write(worktree.join("work.txt"), "stopped work").unwrap();
            git(&worktree, &["add", "-A"]);
            git(&worktree, &["commit", "-qm", "stopped"]);
            let head = git(&worktree, &["rev-parse", "HEAD"]);
            if let tr::Retention::SourceExport { checkpoint, .. } = &mut request.retention {
                *checkpoint = head.clone();
            }
            std::fs::remove_file(tr::path(&root, attempt, "request")).unwrap();
            let held = tr::open_state_dir(&root).unwrap();
            let operation = tr::Operation::open(
                &root,
                &held,
                tr::Identity {
                    request,
                    task_id: serde_json::from_value(
                        fixture["confirmed"]["receipt"]["task_id"].clone(),
                    )
                    .unwrap(),
                },
            )
            .unwrap();
            let exchange = async {
                operation
                    .acknowledge_with(|bytes| async move {
                        let request: tr::Request = serde_json::from_slice(&bytes).unwrap();
                        let reply = if refused {
                            serde_json::json!({"outcome":"refused", "refusal": {
                                "schema_version":1, "operation_id":request.operation_id,
                                "attempt_id":attempt, "code":"owner_mismatch",
                                "action":"reconcile original owner"
                            }})
                        } else {
                            let mut reply = fixture["confirmed"].clone();
                            reply["receipt"]["operation_id"] =
                                serde_json::json!(request.operation_id);
                            reply["receipt"]["request_digest"] =
                                serde_json::json!(aq_admission::Digest::of(&bytes));
                            reply["receipt"]["retention_identity"] =
                                serde_json::json!(request.retention);
                            reply
                        };
                        Ok(serde_json::to_vec(&reply).unwrap())
                    })
                    .await
                    .map(|_| ())
            };
            let result = settle(
                &root,
                attempt,
                held_attempt("terminal_retention_journaled", attempt),
                exchange,
                async { Ok(true) },
                node.keep_owed(worktree.clone(), attempt, false, None),
            )
            .await
            .unwrap();
            assert_eq!(
                result,
                RecoverOutcome::Released,
                "the supervisor frees a released slot"
            );
            assert!(!root.join("server-released").exists());
            assert_eq!(tr::journaled_attempt(&root).unwrap(), None);
            assert!(!tr::path(&root, attempt, "receipt").exists());
            let record = released(&root).unwrap().unwrap();
            assert_eq!(record.attempt_id, attempt);
            assert_eq!(record.commit, head);
            assert_eq!(record.reference, aq_node_git::kept_ref(attempt));
            assert_eq!(
                record.disposition,
                "superseded_terminal_retention_retained_locally"
            );
            let repo = slot
                .join("repositories")
                .join(format!("{}.git", grant.repository_id));
            assert_eq!(git(&repo, &["rev-parse", &record.reference]), head);
            assert_eq!(central.head(&grant.task_ref), None);
            // A restart between recording disposition and clearing the outbox is idempotent.
            write_private(&tr::path(&root, attempt, "request"), b"original request").unwrap();
            clear(&root).unwrap();
            clear(&root).unwrap();
            assert_eq!(tr::journaled_attempt(&root).unwrap(), None);
            assert_eq!(
                git(&repo, &["show", &format!("{}:work.txt", record.reference)]),
                "stopped work"
            );
        }
    });
}

#[tokio::test]
async fn journaled_terminal_retention_transient_errors_and_unconfirmed_403_hold_and_retry() {
    let dir = tempfile::tempdir().unwrap();
    let attempt = Uuid::new_v4();
    let root = current(dir.path(), attempt);
    let why = held_attempt("terminal_retention_journaled", attempt);
    for error in [
        aq_node_service::LinkError {
            status: 500,
            code: None,
        }
        .into(),
        aq_node_service::LinkError {
            status: 503,
            code: None,
        }
        .into(),
        std::io::Error::from(std::io::ErrorKind::ConnectionReset).into(),
        std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into(),
        std::io::Error::from(std::io::ErrorKind::TimedOut).into(),
        aq_node_service::LinkError {
            status: 403,
            code: None,
        }
        .into(),
    ] {
        let original = std::fs::read(tr::path(&root, attempt, "request")).unwrap();
        let outcome = settle(
            &root,
            attempt,
            why.clone(),
            async { Err(error) },
            async { Ok(false) },
            async { panic!("ordinary failures must not keep or free") },
        )
        .await
        .unwrap();
        let RecoverOutcome::RetryHeld(reason) = outcome else {
            panic!("must retry")
        };
        assert!(reason.contains(&attempt.to_string()));
        assert_eq!(
            std::fs::read(tr::path(&root, attempt, "request")).unwrap(),
            original
        );
        assert!(released(&root).unwrap().is_none());
    }
}

#[test]
fn terminal_retention_hold_names_the_current_attempt_with_a_stale_held_file() {
    let dir = tempfile::tempdir().unwrap();
    let attempt = Uuid::new_v4();
    let root = current(dir.path(), attempt);
    write_private(
        &dir.path().join("held"),
        format!("copy_back_refused: attempt {}", Uuid::new_v4()).as_bytes(),
    )
    .unwrap();
    assert_eq!(
        super::super::terminal_retention_hold(&root).unwrap(),
        Some(held_attempt("terminal_retention_journaled", attempt))
    );
}

#[tokio::test]
async fn terminal_retention_failed_release_confirmation_or_keep_preserves_the_outbox() {
    let dir = tempfile::tempdir().unwrap();
    let attempt = Uuid::new_v4();
    let root = current(dir.path(), attempt);
    let why = held_attempt("terminal_retention_journaled", attempt);
    let refused = || async {
        Err(aq_node_service::LinkError {
            status: 403,
            code: None,
        }
        .into())
    };
    let outcome = settle(
        &root,
        attempt,
        why.clone(),
        refused(),
        async { anyhow::bail!("reconcile unavailable") },
        async { panic!("release was not confirmed") },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, RecoverOutcome::RetryHeld(_)));
    let outcome = settle(&root, attempt, why, refused(), async { Ok(true) }, async {
        anyhow::bail!("could not sync kept ref")
    })
    .await;
    assert!(outcome.is_err());
    assert_eq!(tr::journaled_attempt(&root).unwrap(), Some(attempt));
    assert!(released(&root).unwrap().is_none());
}
