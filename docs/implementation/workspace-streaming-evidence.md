# Worker workspace streaming evidence

Assignment `bca27dea-1fd1-433c-b972-c3b3ec1806b3`, revision 4. Disposable local
fixtures only; no live task or credential access.

## Prepared merge follow-up (2026-12-20)

This attempt starts from retained head `f4cce4aae5197e238af026674c554f59ce9a5f0b`.
AQ supplied prepared merge `f01c1b0f` with main
`ab8d674f8477580e2225dc32057b64bedafa5919` already as its second parent.
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared`
exited 0. The five conflicts listed in the checkout note were inspected and
resolved in the authorized working tree: archive exports, shared tar reader,
Docker backend, driver copy-back and driver regression cases.

The merge had reintroduced the buffered `capture_work_tree` API alongside the
streamed stopped-tree reader. Driver copy-back now uses the streamed reader;
filename exclusions and the buffered capture API were removed from this
worker-owned path. The independent bounded archive APIs remain. Main's
stop/kill, heartbeat and final-message preservation assertions remain, including
a copy-back refusal caused by a protected result path rather than workspace
size. The existing `stage_launch` regression fix is retained: snapshot bytes
are subtracted from the streaming allowance, avoiding the prior legacy-budget
underflow for related read-only projects.

No commits, pushes or result submission were performed. AQ owns publication of
the resolved prepared tree; no further merge of the supplied main is needed.
There are no unresolved conflict paths. The earlier section below records the
predecessor attempt and its measurements; checks for this attempt are recorded
separately below.

## Checks repeated after resolving the prepared merge

All Cargo checks below use:

```sh
export CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target
export RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc CARGO_INCREMENTAL=1
```

The inherited `CARGO_INCREMENTAL=0` was overridden for this private interactive
target directory, as required by AGENTS.md. The first
`cargo fetch --locked --offline` failed because the seed lacked `fs2`.
`cargo fetch --locked` fetched locked public dependencies into `/tmp/aq-cargo`;
`cargo fetch --locked --offline` then exited 0.

- `cargo test -p aq-sandbox-archive --locked --offline --all-features --lib`:
  exited 0; 108 passed, 0 failed, 2 ignored, 9.18 s (first build 4m 13s).
- `cargo test -p aq-worker --locked --offline --all-features --test docker_local_backend -- --skip refuses_socket_not_owned_by_current_user`:
  exited 0; 115 passed, 0 failed, 9 ignored, 1 filtered, 91.92 s (first build
  8m 19s). Includes the preserved/extended related-project regression, legacy
  launch/growth, running checkpoints, generated and ignored regular files,
  retained final messages and daemon-free staging-underflow regression. The
  real-Docker submodule cases returned early without a daemon; this is not
  evidence of real-Docker execution. The packaged native case remains ignored.
  The filtered socket-owner test requires host sockets absent in this sandbox.
- `cargo test -p aq-worker --locked --offline --all-features --lib recovery`:
  exited 0; 75 passed, 0 failed, 1 ignored, 23.64 s. Includes large streamed
  recovery with exact pending-result replay and no second agent attempt,
  source custody, cancellation, preserved checkout and source-retention retries.
- `cargo test -p aq-worker --locked --offline --all-features --lib workspace_transfer_tests`:
  exited 0; 1 passed. Insufficient storage remains retryable; truncation is a
  content refusal.
- `cargo clippy -p aq-worker -p aq-sandbox-archive --locked --offline --all-features --lib -- -D warnings`:
  exited 0; no warnings, 2m 31s.
- `python3 scripts/build-budget.py --base-dir /aq/main`: exited 0 after setting
  `CARGO_HOME`; 105 integration binaries, limit/ceiling 105, baseline `/aq/main`
  supplied at main `ab8d674f`. The initial invocation without `CARGO_HOME`
  failed because the Cargo wrapper had no `HOME`; no budget file changed.
- `cargo fmt -- --check`: exited 0.
- `rustfmt --edition 2024 --check crates/aq-worker/tests/docker_local/submodule_docker.rs crates/aq-worker/tests/docker_local/driver_cases.rs`:
  exited 0.
- `git -C /tmp/aq-review diff --check`: exited 0. The disposable clone is used
  only to review the working files against AQ's prepared merge. No commits were
  created. A marker scan of both affected crates found no unresolved markers.

Fresh memory measurements use the just-built archive test executable:

```sh
python3 scripts/measure-workspace-transfer.py /tmp/aq-target/debug/deps/aq_sandbox_archive-44059c6669cb1289 8388608
python3 scripts/measure-workspace-transfer.py /tmp/aq-target/debug/deps/aq_sandbox_archive-44059c6669cb1289 134217728
```

| Single file | Eight tree files combined | Total payload | Archive bytes | Peak RSS (KiB) | Result |
| ---: | ---: | ---: | ---: | ---: | --- |
| 8,388,608 | 8,388,608 | 16,777,216 | 16,783,872 | 11,372 | exited 0; hashes match; retry writes 0; 7.04 s |
| 134,217,728 | 134,217,728 | 268,435,456 | 268,442,112 | 11,320 | exited 0; hashes match; retry writes 0; 127.59 s |

Both runs use 64 KiB chunks and the same ten entries. Increasing payload 16-fold
kept measured process RSS below 12 MiB. Metadata remains proportional to entry
count. The ordinary 2 KiB HTTP fixture passed in the default archive suite.
These probes ran while Cargo compiled the worker suite; compiler RSS is excluded
by the measurement script's separate child process.

## Earlier checkout and regression repair (2026-12-20)

AQ supplied retained task head `dca135dea62a19141b95f3215ab705ead6edc47b`
and main `24dd8c02e92da5a3b0e6947e03c88669a6f73d36`, without a prepared merge.
A disposable checkout exposed four conflicts: archive exports, the shared tar
reader, the Docker backend, and driver copy-back. Their resolved contents are
in the working tree. AQ's authorized fetch subsequently returned main
`ab8d674f8477580e2225dc32057b64bedafa5919`; its update applied cleanly.
A second fetch before handoff confirmed the same main revision.

Main's filename-based capture workaround is superseded on the worker path by
streaming all validated returned files, including generated and ignored regular
files. Independent archive helpers, source custody, retained final messages,
stop/kill behavior, and the newer source-retention receipts are preserved.
Archive decoding, streamed secret scanning and checkout writes run outside the
async runtime to keep heartbeats responsive.

The prior hosted failures at `submodule_docker.rs:189` were stale allowance
accounting: `stage` returns `u64::MAX - snapshot_payload_bytes`, but the Docker
fixture subtracted that from its legacy 8 MiB setting. It now calculates
snapshot bytes from the matching streaming allowance. The same staging helper
is exercised without Docker, with no read-only inputs and with a 32 KiB
read-only source against a one-byte legacy setting. It checks exact bytes,
read-only mount permissions, spooled Home files and input-only source handling.
Both formerly failing Docker cases and the packaged-workspace case use this
helper.

No commits or pushes were made. A resolved working tree does **not** update task
branch ancestry: AQ must record the merge with the fetched main and publish via
the protected PR process. The read-only history check
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main head`
returned 1, confirming that the original task head still lacks that recorded
merge. No versions or migrations were changed.

## Commands and checks

Cargo commands use the worktree's private target and cache outside the retained
tree, and bypass the shell compiler wrapper that drops Cargo environment names
containing hyphens:

```sh
export CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target
export RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc
```

The initial `cargo fetch --locked --offline` found missing cached packages.
`cargo fetch --locked` downloaded the locked public packages successfully.
The initial archive compile exposed a merge-related closure argument inference
error; explicitly typing the argument corrected it. The first worker build also
caught a private helper reference in the new fixture; the fixture now uses the
existing plan filename convention.

Current completed checks:

- `cargo test -p aq-sandbox-archive --locked --offline --all-features --lib`:
  108 passed, 0 failed, 2 ignored. Includes small-workspace HTTP round trips,
  hashes, executable and read-only modes, edits/deletions, zero-write retries,
  unsafe late entries, hard links, truncation, credential identities and
  chunk-boundary secrets, cancellation cleanup and insufficient-storage cleanup.
- `python3 scripts/build-budget.py --base-dir /aq/main`: passed, 105 integration
  binaries, limit/ceiling 105; baseline is supplied main `24dd8c02`.
- `python3 scripts/build-budget.py --base-dir /tmp/aq-main-latest`: passed, same
  counts; baseline is an archive of fetched main `ab8d674f` from `/aq/git-source`.
  `build-budget.toml` was not changed.
- `cargo test -p aq-worker --locked --offline --all-features --test docker_local_backend -- --skip refuses_socket_not_owned_by_current_user`:
  115 passed, 0 failed, 9 ignored, 1 filtered, 89.94 s. Includes the new daemon-free
  staging accounting test and both scenarios of
  `sandbox_driver_isolates_related_projects_and_copies_only_writable_outputs`:
  legacy 64 KiB, Home output 128 KiB, writable sibling output 96 KiB, and optional
  80 KiB sibling launch input. Read-only sources remain unchanged. Also covers
  one-byte legacy launch/growth, running checkpoints, stopped archives, unsafe
  returns, final-message retention and stray-process termination.
- `cargo test -p aq-worker --locked --offline --all-features --lib recovery`:
  75 passed, 0 failed, 1 ignored, 25.13 s. Includes the streamed 256 KiB stopped
  recovery, exact pending-submission replay with no new attempt, and main's
  newer push/retention/report retry tests.
- `cargo test -p aq-worker --locked --offline --all-features --lib workspace_transfer_tests`:
  1 passed; insufficient storage is retryable and truncation is a content refusal.
- `cargo test -p aq-worker --locked --offline --all-features --test native_http each_inventory_reports_the_sandbox_copy_bound_and_task_postgres_as_measured`:
  1 passed, verifying the streaming-capacity wire value and independent PostgreSQL flag.
- `cargo test -p aq-handoff-note -p aq-agent-channel --locked --offline --all-features --lib`:
  43 handoff tests and 34 channel tests passed; no failures or ignored tests.
- `cargo clippy -p aq-worker -p aq-sandbox-archive -p aq-handoff-note -p aq-agent-channel --locked --offline --all-features --lib -- -D warnings`:
  exited 0; no warnings.
- `cargo fmt --all -- --check`: passed.
- `rustfmt --edition 2024 --check crates/aq-worker/tests/docker_local/submodule_docker.rs crates/aq-worker/tests/docker_local/driver_cases.rs`:
  passed (explicitly covers nested integration modules).
- `git -C /tmp/aq-integration diff FETCH_HEAD --check`: passed against fetched
  main; `git -C /tmp/aq-integration ls-files -u` produced no unresolved paths.
  The temporary checkout contains the final retained tree for review only.

## Memory measurements

The daemon fixture and client both stream through production Unix HTTP and
private temporary files. Each process uses 64 KiB chunks and ten entries: one
large file, one directory, and eight files whose combined size equals the large
file. Each run decodes, applies, verifies SHA-256 content identities, and retries
with zero additional writes. Linux `getrusage` measures test-child peak RSS,
excluding Cargo/compiler processes and kernel filesystem cache. Metadata memory
scales with entry count; these fixtures hold the entry count constant.

```sh
python3 scripts/measure-workspace-transfer.py /tmp/aq-target/debug/deps/aq_sandbox_archive-a37b40baa394db2d 8388608
python3 scripts/measure-workspace-transfer.py /tmp/aq-target/debug/deps/aq_sandbox_archive-a37b40baa394db2d 134217728
```

| Single file | Eight tree files combined | Total payload | Archive bytes | Peak RSS (KiB) | Result |
| ---: | ---: | ---: | ---: | ---: | --- |
| 8,388,608 | 8,388,608 | 16,777,216 | 16,783,872 | 11,284 | passed; hashes match; retry writes 0 |
| 134,217,728 | 134,217,728 | 268,435,456 | 268,442,112 | 11,180 | passed; hashes match; retry writes 0 |

Both commands exited 0 (3.58 s and 82.17 s) after the final main integration.
Payload increased 16 times while RSS stayed below 12 MiB in both runs. Ordinary
2,048-byte payloads pass in the default archive suite through the same transport. The in-memory scripted Docker double is used
for functional integration fixtures, not for the RSS measurement.

## Limits and delivery

There is no Docker CLI/daemon or packaged native image here. Real Docker tests
self-skip without those prerequisites; their successful test-run status is not
real-daemon evidence. AQ must run required `tests` and `packaged native Git
workspaces` jobs on the published revision, including the two formerly failing
submodule cases and `x4_packaged_combined_build_checkpoint_cancel_and_restore`.
The host also lacks the standard root-owned sockets needed by the existing
`refuses_socket_not_owned_by_current_user` test; it is excluded from the local
suite. No ownership check was relaxed.

Staging consumes disk, potentially several times payload size; metadata uses
memory proportional to entry count. Abrupt process death can leave temporary
files for host cleanup. See [workspace transfers](../operations/workspace-transfers.md)
for legacy configuration upgrades, recovery, storage failures and permissions.
