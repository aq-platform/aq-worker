# PR description: explain unavailable diagnoses and retry interrupted salvage

Attempt db5317c4-6b7d-5aba-a881-63f97bf9f8a2 stopped without provider telemetry
and remained in local recovery with retained checkpoint f0d1740b. Diagnosis
operation 6a1f3e92-4c7b-4d58-9e21-b3a8c0d5f174 returned `unavailable` without
a reason. This change builds on main 27ae61dc5e4bb589dadf9c765b367f0d0592ac68
and its #236 retry policy.

The probe now emits scoped JSON for setup failures, distinguishes
`recovery_in_progress` lock contention, and reads the named attempt's private,
bounded `result-source-<attempt>.failures` file. It returns `recovery_failures`
with `count` and `last_cause`. The latter is an allowlisted cause category;
private command text, paths, URLs and credentials stay local. Missing or invalid
failure records have explicit evidence gaps. The receiver projects these fields
and gives every unavailable report a nonempty `details.missing_evidence`, including
configuration, subprocess, invalid output and legacy cached-report paths.

Physically stopped attempts now use the same durable configured retry policy as
`SourceRetentionUnknown`, including when interrupted salvage has not yet recorded
that failure. Transient failures continue progressing after the pass bound;
non-transient failures stop at the configured bound with a specific hold. Permanent
salvage holds keep their specific cause and remain eligible for supervisor
rechecks without consuming the error budget. Frozen output keeps its existing
detach retry protocol. Availability reports preserve the
specific source-retention and salvage hold codes instead of `local_recovery`.
The existing supervisor logs hold onset and cause changes; that behavior is retained.
No new time limit, source release, server field or aq-server change is introduced.

Regression coverage uses a synthetic stopped journal, retained checkpoint and
loopback source/result peers, without provider telemetry, Docker or wall-clock
waits. It verifies a FAILED result referencing the retained checkpoint after eight
failed transfers, and a specific non-retryable hold when no salvage executor is
configured. Receiver tests exercise setup and output failures and prove that no
unavailable answer has an empty reason. Existing recovery, diagnosis, held-slot,
#236 retry and hold-logging tests are run alongside these regressions.

Validation commands and actual outcomes are recorded in the accompanying AQ
result. CI for the delivered head and the production incident's recovery are
outside this sandbox; these tests do not claim to prove the incident's root cause.

## Local validation

Rust commands used `export CARGO_TARGET_DIR=/tmp/aq-target`. Python commands used
`export PYTHONDONTWRITEBYTECODE=1` and `export PYTHONPATH=/tmp/aq-python`;
pytest was installed under `/tmp/aq-python` because the sandbox initially lacked it.
All final commands below exited 0.

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-worker --locked --all-features --bin aq-worker service:: -- --test-threads=1` | 69 passed, 1 ignored; includes diagnosis, held-slot, source retries and #236 scenarios |
| `cargo test -p aq-worker --locked --all-features --lib native::runner::recovery::` | 32 passed, including both missing-telemetry regressions |
| `cargo test -p aq-node-service --locked --all-features --lib supervisor::tests::recovery::` | 27 passed, including hold rechecks, changed causes and capped retry backoff |
| `cargo test -p aq-machine-load --locked --lib slot_availability::` | 1 passed |
| `python3 -m pytest -p no:cacheprovider packaging/service/tests/test_install.py -k 'held_slot or available_slot or hold_diagnosis'` | 88 passed, 110 deselected |
| `cargo check --locked -p aq-worker --bin aq-worker --features project_environments` | Passed |
| `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | Passed |
| `cargo fmt -- --check` | Passed |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Full comparison passed against `/aq/main`, supplied revision 27ae61dc5e4bb589dadf9c765b367f0d0592ac68; 105 test binaries (limit 105), aq-worker library 66,677 lines (limit 66,677) |

One earlier parallel `cargo test -p aq-worker --locked --all-features --bin aq-worker service::`
exited 101: 66 passed, 1 failed, 1 ignored. The unchanged
`archive_scan_fails_closed_for_missing_ambiguous_corrupt_and_changed_history`
test returned `history_unavailable`; the final serial run passed it. No unrelated
receipt-history fix was made. Initial development runs also failed on the old
status-only receiver expectations, the old `local_recovery` supervisor
expectation, a new test's unsupported `Checkpoint` equality, and filesystem error
priority; these were corrected before the successful final runs. The first
Python invocation exited 1 because pytest was absent; final tests used the
temporary installation above. The initial formatting check reported differences;
`cargo fmt` was applied before the final passing check.

The ignored service test is
`terminal_retention_managed_workspace_service_reuses_slot_after_ack_and_detach`,
which requires a real `AQ_GIT_TEST_BINARY`. The complete workspace test suite,
production-node recovery, and CI for the delivered head were not run. The PR
text is retained here for the runner; no PR was published, and nothing was
committed or pushed from this sandbox.
