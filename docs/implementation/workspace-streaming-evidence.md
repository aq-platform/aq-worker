# Worker workspace streaming evidence

Assignment: `bca27dea-1fd1-433c-b972-c3b3ec1806b3` (revision 4).
Disposable local fixtures only; no live tasks, provider logins or daemon access.

AQ supplied main `f31156c341418875464bac308e0442b4a651b0f5`, already cleanly
integrated into `prepared`. The read-only history check
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared`
returned 0. No merge, commit or publication was performed in the managed tree.
Publication and protected hosted checks remain AQ's responsibility.

All Cargo commands use:

```sh
export CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target
```

The packaged public registry seed plus `cargo fetch --locked` supplied missing
locked packages; `cargo fetch --locked --offline` then returned 0. The lockfile's
only source change is the existing SHA-256 dependency added to the handoff guard.

## Regression coverage

- `cargo test -p aq-sandbox-archive --locked --offline --all-features --lib`:
  **107 passed, 0 failed, 2 ignored**, 6.15 s. The ignored cases are the existing
  live warm-container probe and the explicit separate-process memory probe.
- `RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc cargo test -p aq-worker --locked --offline --all-features --test docker_local_backend -- --skip refuses_socket_not_owned_by_current_user`:
  **112 passed, 0 failed, 9 ignored, 1 filtered**, 87.00 s. This includes the
  preserved related-project isolation case in both input-size scenarios.
- `RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc cargo test -p aq-worker --locked --offline --all-features --test docker_local_backend running_checkpoint_streams_beyond_legacy_limit_without_changing_checkout`:
  **1 passed**, confirming the same running container remains running and its
  large streamed checkpoint retries without additional checkout changes.
- `cargo test -p aq-handoff-note -p aq-agent-channel --locked --offline --all-features --lib`:
  **43 handoff tests and 34 channel tests passed**, no failures.
- `cargo test -p aq-worker --locked --offline --all-features --lib streamed_large_recovery`:
  **1 passed**, including the exact pending-submission replay and idempotent recovery.
- `cargo clippy -p aq-worker -p aq-sandbox-archive -p aq-handoff-note -p aq-agent-channel --locked --offline --all-features --lib -- -D warnings`:
  returned 0.
- `cargo test -p aq-worker --locked --offline --all-features --lib recovery`:
  **69 passed, 0 failed, 1 ignored** (the existing live recovery probe).
- `cargo test -p aq-worker --locked --offline --all-features --lib workspace_transfer_tests`:
  **1 passed**, verifying ENOSPC remains retryable and truncation is refused.
- `cargo test -p aq-worker --locked --offline --all-features --test native_http each_inventory_reports_the_sandbox_copy_bound_and_task_postgres_as_measured`:
  **1 passed**, including the streaming maximum and the independent PostgreSQL flag.
- `cargo clippy -p aq-worker --locked --offline --all-features --lib -- -D warnings`:
  returned 0 after the capacity compatibility change; the full four-package check was also
  rerun successfully after the final permission-aware retry comparison.
- `cargo fmt -- --check`: returned 0.
- `python3 scripts/build-budget.py --base-dir /aq/main`: returned 0; full
  comparison against `/aq/main`, **105 integration binaries, limit 105,
  ceiling 105**. `build-budget.toml` was not edited.
- Diff whitespace check against the prepared tree: returned 0.

The archive tests cover complete Unix HTTP upload/download, small workspaces,
large files and trees, hashes, executable modes, deletion and zero-write retry
(including read-only modes under the existing worker-access permission policy);
late unsafe entries, hard links, truncated payloads/padding/terminators;
chunk-boundary exact secrets and complete long baseline credential identities;
cancelled HTTP connection cleanup and insufficient temporary storage cleanup.
The storage fixture runs under a kernel file-size limit in a separate child,
with output pipes so the limit cannot inadvertently cap a redirected test log.

The existing
`sandbox_driver_isolates_related_projects_and_copies_only_writable_outputs`
case retains its isolation/PostgreSQL assertions and now uses a legacy 64 KiB
setting, a 96 KiB writable sibling output and 128 KiB Home growth. It runs both
with input that fits the former allowance and with an 80 KiB writable sibling
input that exceeds it. Another driver case launches and returns with a one-byte
legacy setting. Running-checkpoint and stopped-archive fixtures exceed former
limits; retained-result recovery streams a 256 KiB file and replays the same
pending submission on retry, with the original stopped sandbox preserved.

Initial failures from obsolete ceiling expectations, fixture archive cursors,
running-checkpoint fixture setup and redirected child-output interference were
corrected. The unfiltered worker suite also fails its existing
`refuses_socket_not_owned_by_current_user` test because none of its standard
root-owned system socket fixtures exists in this sandbox. That unrelated test
was left unchanged and explicitly filtered in the final successful worker run;
its owner-check assertion remains unverified here and needs a suitable CI host.
The nine ignored worker probes require a real sandbox daemon/image or vendor
bundles. No live probes were run. The sandbox's `/usr/local/bin/rustc` shell wrapper drops environment names
containing hyphens, including Cargo's `CARGO_BIN_EXE_aq-worker`. Supplying that
variable explicitly is also lost by the wrapper. Bypass it with the same
underlying compiler for the integration command:

```sh
RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc cargo test -p aq-worker --locked --offline --all-features --test docker_local_backend
```

No unrelated checkpoint test source was changed for this environment issue.
`cargo build -p aq-worker --locked --offline --all-features --bin aq-worker`
returned 0 and supplied the executable needed by the checkpoint fixture.

## Bounded-memory experiment

The probe's daemon and client both stream through the production Unix HTTP
transport and private files. The in-memory ScriptedDocker integration double
buffers its small disposable fixtures; it is not used for RSS measurements. Each fixture has ten entries: one file, one directory
and eight tree files. Both runs use 64 KiB chunks. The archive is decoded, applied,
hashed against the inputs and applied again with zero changed paths. Peak RSS
is measured for the test child using Linux `getrusage`, excluding Cargo/compiler
processes. Kernel filesystem cache is not process RSS. Metadata memory depends
on entry count; these runs vary payload size while holding entry count fixed.

```sh
python3 scripts/measure-workspace-transfer.py /tmp/aq-target/debug/deps/aq_sandbox_archive-e7b02abb238ffa8b 8388608
python3 scripts/measure-workspace-transfer.py /tmp/aq-target/debug/deps/aq_sandbox_archive-e7b02abb238ffa8b 134217728
```

| Single file | Eight tree files combined | Total payload | Encoded archive | Peak RSS (KiB) | Outcome |
| ---: | ---: | ---: | ---: | ---: | --- |
| 8,388,608 | 8,388,608 | 16,777,216 | 16,783,872 | 11,288 | passed; hashes match; retry writes 0 |
| 134,217,728 | 134,217,728 | 268,435,456 | 268,442,112 | 11,308 | passed; hashes match; retry writes 0 |

Both commands returned 0. The smaller run took 13.17 s and the larger 142.02 s.
Payload grew 16× while peak RSS stayed below 12 MiB in both runs. These are local
unoptimized test-profile measurements, not a transfer throughput guarantee.

The ordinary small-workspace test sends 2,048 payload bytes through the same
transport and passes in the default suite. No data is dropped by filename to
meet an allowance. Independent artifact/source-pool, authorization, build-cache,
transcript and result-custody contracts remain in place. Required disk capacity
can be several times payload size; normal errors/cancellation clean their private
staging, and stopped sandboxes/results remain available for retry. A process kill
can leave temporary files for host cleanup, as documented in the operations guide.

## Handoff

All scoped source edits are complete. The supplied main is integrated and no
conflict markers or unresolved paths remain. The diff and affected checks were
reviewed after the final permission-aware retry change. No versions or migration
numbers were changed, and no task commit/push was performed. AQ must use its
normal protected PR publication process, run hosted checks (including the
host-socket fixture and appropriate existing daemon probes), and integrate any
newer target revision needed at delivery; mounted history is a frozen snapshot.
