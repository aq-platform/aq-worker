# Supplied-main repair verification (2026-12-18)

This attempt began from retained task commit
`9c747de7b4f8f9ac2b1bb585e12b2b3db93edc16` without Git metadata.
Compared the complete supplied main tree
`ad6254351c6d73f2693960c676989442598bcaaa` at `/aq/main` with the
retained tree before editing. The remaining missing main change was the
`without_children` gate in the Claude Docker checkpoint recorder. Restored
that block verbatim: mounted read-only child contents are validated and removed,
trusted placeholders are restored, and suspicious archives return `Refused`
before a parent snapshot is recorded. Retained LFS hydration, authenticated
transport, cache leases, checkpoint receipts and capacity accounting remain.
The repaired recorder is byte-identical to supplied main. No commit or push
was made; publication and owner merge review remain with the runner.

Verified the official Git LFS archive against `packaging/native-runtime/pins.json`
before creating a disposable `/tmp/aq-lfs-runtime`:
`e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`.
Client: Git LFS 3.8.1 (`a662a6db`), Git 2.56.0; Rust/Cargo 1.96.1.
All Cargo checks use this exact environment:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo CARGO_INCREMENTAL=1 AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime
```

Results below belong to this attempt; subsequent sections are historical evidence.

| Exact command | Outcome in this attempt |
| --- | --- |
| `cargo test -p aq-node-git --locked --lib -- --nocapture` | Exit 0: 78 passed, 0 failed, 0 ignored. Real-client fixtures enabled, including combined LFS/gitlink staging. |
| `cargo test -p aq-worker --locked --all-features --test docker_local_backend -- --skip refuses_socket_not_owned_by_current_user` | Exit 0: 106 passed, 0 failed, 7 ignored, 1 filtered. Primary-only LFS upload and child copy-back API-double regressions passed. |
| `cargo test -p aq-sandbox-archive --locked --lib projects::` | Exit 0: 10 passed, 0 failed, 0 ignored, 81 filtered. |
| `cargo test -p aq-worker --locked --all-features --lib lfs_capacity -- --nocapture` | Exit 0: 1 passed, 0 failed; durable supplemental capacity survives restart. |
| `cargo clippy -p aq-node-git -p aq-worker -p aq-sandbox-archive --all-targets --all-features --locked -- -D warnings` | Exit 0; warnings denied. |
| `cargo fmt --all -- --check` | Exit 0. |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0: full comparison against supplied main, 105 integration binaries, limit/ceiling 105. |
| `cmp build-budget.toml /aq/main/build-budget.toml` | Exit 0: unchanged. |
| `cmp crates/aq-worker/src/native/launch/claude_docker.rs /aq/main/crates/aq-worker/src/native/launch/claude_docker.rs` | Exit 0: checkpoint protection matches supplied main. |

Real hydration measured 1,048,576 bytes each for unique cache, working files,
sandbox expansion and allocated working disk. VmRSS was 31,924 KiB and VmHWM
33,992 KiB. The fixture independently verifies the payload digest with
`sha256sum`; cold/warm manifest verification, independent repository stores,
cache eviction pins and unpublished edits all passed.

Docker CLI/daemon and full packaged images are unavailable; real-Docker tests
that return early are not container execution evidence. Live central multi-service
exchange and the full workspace suite were not run in this focused repair.
The pre-existing root-owned socket fixture was explicitly filtered; seven live
or host-dependent tests remain ignored. Historical full-suite results below do
not constitute current-attempt passes. No capabilities were newly advertised.

# Current-main conflict repair (2026-12-17)

Integrated the runner-supplied main tree `ad6254351c6d73f2693960c676989442598bcaaa`
from `/aq/main` into retained task tree `d0f9bed677a9342462f9fe8d98afd00b65e713fe`.
There is no Git metadata in this sandbox. Compared both trees and retained all
L6 hydration, authenticated transfer, capacity and candidate retention behavior.
Restored main's M5 protected gitlink staging at primary completion, frozen result,
checkpoint and writable sibling paths, plus its child copy-back validation and
unit/real-Docker automation. The sibling output selection clones only writable
entries so the sealed plan remains available to select protected children.

Added `gitlinks::tests::offline_lfs_edit_and_code_only_edit_preserve_child_pins`:
a real offline clean filter stages the specified 1 MiB asset as its exact pointer
while a removed child placeholder keeps its authorized pin and `.gitmodules`.
A following code-only commit keeps that pointer identical. The retained
`prepared_primary_only_lfs_uploads_bytes_before_sandbox_start` driver regression
still exercises prepared bytes rather than the obsolete unconditional LFS refusal.
Capability advertisement and authorization boundaries are unchanged.

All current Cargo checks use:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo CARGO_INCREMENTAL=1
export AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime
```

The official LFS 3.8.1 archive downloaded into `/tmp` matched the repository pin
`e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`.
The disposable runtime uses trusted Git 2.56.0 and its HTTP helpers; no host
installation was made. Rust/Cargo are 1.96.1. The direct `git lfs version` probe
without the runtime on PATH failed; with its bin directory prepended it reported
`git-lfs/3.8.1 (GitHub; linux amd64; go 1.27.3; git a662a6db)`.

`cargo test -p aq-node-git --locked --lib --no-fail-fast` first exited 101 during
integration with a partial-move compile error in sibling plan selection. After
fixing that merge error, `cargo test -p aq-node-git --locked --lib -- --nocapture`
exited 0: **78 passed, 0 failed, 0 ignored**, including the real-client tests and
new combined regression. Hydration measured 1,048,576 bytes each for cache,
working files, sandbox expansion and allocated working disk; VmRSS 29,372 KiB,
VmHWM 37,004 KiB. The payload digest is
`fbbab289f7f94b25736c58be46a994c441fd02552cc6022352e3d86d2fab7c83`.

`python3 scripts/build-budget.py --base-dir /aq/main` exited 0: full comparison
against the supplied main above, 105 integration binaries (limit/ceiling 105).
`build-budget.toml` is byte-identical to main. Builds, caches and downloads stay
under `/tmp`. Source differences were reviewed against both main and the initial
retained snapshot. No commit, push, AQ result submission, production write or
live credential was used. Docker is unavailable; real container/image scenarios
remain in existing automated checks and are not claimed as local passes.

`cargo clippy -p aq-node-git -p aq-worker -p aq-sandbox-archive --all-targets --all-features --locked -- -D warnings`
exited 0 on the integrated source, including the new regression.

Final verification completed 2026-12-18. `cargo fmt --all -- --check` exited 0.
`cargo test --workspace --locked --all-features --no-fail-fast` exited **101**.
Counting the final summary for each of 172 Cargo test/doc-test targets (excluding
nested subprocess summaries): **2,025 passed, 36 failed, 125 ignored, 0 filtered**.
Node Git: 82 passed. Sandbox archive: 90 passed, 1 ignored. Worker library:
377 passed, 33 ignored. The primary-only LFS Docker API regression passed;
its binary had 106 passed, 1 failed, 7 ignored. Real Docker test functions return
early without a daemon; their reported `ok` is not a container execution pass.

Every failing test and failing setup is in unchanged source; no unrelated fixes were attempted:

| Target | Passed | Failed | Cause |
| --- | ---: | ---: | --- |
| `aq-manual-session --lib` | 5 | 1 | tmux startup unavailable |
| `aq-session-host --lib` | 72 | 1 | physical tmux startup unavailable |
| `tests/supervisor_session.rs` | 3 | 7 | seven physical tmux setup failures |
| `unittests src/bin/aq-worker/main.rs` | 123 | 5 | host home absent (1), physical tmux startup unavailable (4) |
| `tests/controller_cli.rs` | 16 | 1 | HOME unset |
| `tests/docker_local_backend.rs` | 106 | 1 | no root-owned system socket for owner-check fixture |
| `tests/sandbox_mail.rs` | 0 | 2 | /usr/bin/tmux absent |
| `tests/sandbox_observed_startup.rs` | 0 | 1 | /usr/bin/tmux absent |
| `tests/sandbox_runner.rs` | 22 | 16 | /usr/bin/tmux absent |
| `tests/sandbox_security.rs` | 12 | 1 | Docker CLI absent in test-b6b-root.sh |

The full workspace check is therefore **not green** here. Ignored physical/live
scenarios, full images, real Docker execution and a live central multi-service
peer remain unrun. Cargo also warned about existing example-output filename
collisions. Removed only generated Python bytecode absent from the initial
snapshot; final source diff review includes the combined LFS/submodule test.

# L6 recovery verification (2026-12-17)

Repaired the retained tree from `e960b290420840bfef296116e0d460266acf4bd0`
against the runner-supplied main tree `484e07b60cea928d9bfe7b6f3844486b6474170f`
at `/aq/main`. This workspace has no Git metadata; no commit, push or AQ result
submission was performed.

Preserved main's registered-child checkout authorization, read-only Docker
mounts, placeholder upload views, copy-back and recovery filtering, and its
submodule unit/API-double/real-Docker automation. Combined those changes with
the retained authenticated LFS cache, hydration, checkpoint retention and native
capacity accounting. Legacy source preparation still refuses LFS; native
preparation requires authenticated manifests and a live hydration proof before
launch. Capability advertisement remains unchanged.

The previous Docker refusal test asserted unfinished behavior: the trusted
native preparation path now verifies LFS and the Docker driver consumes ordinary
prepared bytes. Replaced it with a primary-only LFS upload/copy-back regression
that verifies the 1 MiB payload and excludes Git administration and workspace
plans from sandbox files. The API double models files but omits directory entries,
so this driver fixture uses a root asset; real-client fixtures retain the required
`design/.gitattributes` and `design/brand logo.bin` paths. During fixture development,
the first run exceeded the fixture's small copy bound, the next exposed that
directory omission, and two assertions inspected the wrong layer/key instead of
the workspace volume. The final regression and complete available Docker binary
pass. No copy-back or Docker-double implementation was changed for these issues.

All Cargo commands below used:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
export AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime
```

Git 2.56.0, Rust/Cargo 1.96.1, and official Git LFS 3.8.1 (`a662a6db`)
were available. Downloaded the official LFS archive under `/tmp`, verified its
SHA-256 against `packaging/native-runtime/pins.json`, then extracted only its
binary into a disposable prefix with trusted Git/HTTP helper symlinks. Archive
SHA-256: `e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`.

| Exact command | Actual outcome |
| --- | --- |
| `cargo test -p aq-node-git --locked --lib lfs -- --nocapture` | Exit 0; 17 passed, none failed/ignored. Sharing, authorization, partial/corrupt/revoked reads, interruption, retained eviction pins, real offline filters and authenticated source exchange. |
| `cargo test -p aq-node-git --locked --lib workspaces::tests::hydration -- --nocapture` | Exit 0; 3 passed, none failed/ignored. Real cold/warm hydration, manifest verification, isolated read-only assets, pointer-after-success refusal and disk/memory measurements. |
| `cargo test -p aq-worker --locked --all-features --lib lfs_capacity -- --nocapture` | Exit 0; 1 passed; capacity persists across restart without becoming authority. |
| `cargo test -p aq-worker --locked --all-features --test docker_local_backend prepared_primary_only_lfs_uploads_bytes_before_sandbox_start -- --nocapture` | Final exit 0; 1 passed. |
| `cargo test -p aq-worker --locked --all-features --test docker_local_backend -- --skip refuses_socket_not_owned_by_current_user` | Exit 0; 106 passed, 7 ignored, 1 filtered. Includes the repaired primary-only test and restored submodule mount/copy-back regression. Real-Docker scenario returns early without a daemon (not an executed container pass). |
| `cargo fmt --all -- --check` | Exit 0, including final check. |
| `cargo clippy -p aq-node-git -p aq-worker -p aq-sandbox-archive --all-targets --all-features --locked -- -D warnings` | Exit 0, including final incremental check after the fixture edits. |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0; full comparison with supplied main; 105 integration binaries, limit 105. |

Fresh hydration measurement: unique cache, working files, sandbox expansion and
allocated working disk each 1,048,576 bytes. Process VmRSS and VmHWM were both
18,428 KiB. The independent payload digest remains
`fbbab289f7f94b25736c58be46a994c441fd02552cc6022352e3d86d2fab7c83`.
The two-repository fixture verifies independent stores and copies for the primary
and read-only sibling, cold/warm manifest verification and single transfers.

## Full workspace attempts and limitations

`cargo test --workspace --locked --all-features` exited 101 at the binary
host-shell test `real_host_shell_survives_detach_resizes_and_ends_only_its_own_socket`:
`host home absent` (`HOME` unset). Before that, node Git passed 77 tests,
sandbox archive passed 87 (1 ignored), and the worker library passed 377
(33 ignored). The main binary reported 127 passed, 1 failed, 2 ignored.

Completed remaining targets using exactly:

```sh
cargo test --workspace --locked --all-features --no-fail-fast -- --skip host_terminal::tests::real_host_shell_survives_detach_resizes_and_ends_only_its_own_socket
```

Exit 101. Sum of the final summaries for 172 Cargo test/doc-test targets:
2,047 passed, 5 failed, 125 ignored, 1 filtered. The repaired primary-only LFS
Docker test passed in this run. All five failures, with unchanged sources:

- Worker library retained-owner test: `WouldBlock` releasing the fixture lock.
  It passed in the first full run. Focused recheck below passed both matching cases.
- Worker binary `terminal_retention_service_loop_reuses_the_slot_and_keeps_both_generations`:
  elapsed fixture deadline. Passed in the first full run and focused recheck.
- `controller_cli::service_enroll_refuses_an_invalid_machine_key_before_any_request`:
  `HOME is not set`.
- `docker_local_backend::refuses_socket_not_owned_by_current_user`:
  none of its required root-owned system sockets exists in this sandbox.
- `sandbox_security::agent_user_cannot_read_permit_or_proxy_key`:
  `scripts/test-b6b-root.sh` cannot execute the absent Docker CLI.

Focused rechecks (no unrelated source fixes):

| Exact command | Actual outcome |
| --- | --- |
| `cargo test -p aq-worker --locked --all-features --lib native_result_actual_retained_owner_refuses_json_launch_and_dies_with_pipeline -- --nocapture` | Exit 0; 2 passed. |
| `cargo test -p aq-worker --locked --all-features --bin aq-worker terminal_retention_service_loop_reuses_the_slot_and_keeps_both_generations -- --nocapture` | Exit 0; 1 passed. |

Full workspace checks are therefore **not green** in this sandbox. Cargo also
reports an unchanged `export` example-output collision between two workspace
crates. Real Docker/image launches, ignored host/live scenarios and a live central
multi-service peer remain unrun here; existing automated checks retain those
scenarios. No host installation, live credentials or production writes were used.
Builds/downloads/logs stayed under `/tmp`; removed the Python bytecode cache
created in the checkout by workspace tests. Reviewed the final diff against the
supplied main and the initial retained tree. `build-budget.toml` is unchanged.

# Earlier retained verification

Retained patch SHA-256 `55e8755a6db01530ed89293f5be67e7433e7dff87dda029b680e3b483ea40a11`
was verified after base64 decoding. `git apply --reverse --check /tmp/retained.patch`
exited 0: its changes were already present, so it was not applied again.
Reviewed source differences against the supplied main snapshot,
`be62f417e562639aee84b75afe19b2f3e43842bd`, including the retained helpers.

Runtime: Git 2.56.0 and official Git LFS 3.8.1 (a662a6db). The public LFS archive
was downloaded under `/tmp` and its SHA-256 matched the repository pin:
`e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`.
The disposable prefix also provides Git's HTTP helpers. No host installation,
production credentials, workspace commits, publication pushes, Docker socket or
sibling checkout was used. Fixture repositories commit and push only to local peers.

Commands use `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo`.

| Command | Outcome |
| --- | --- |
| `AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime cargo test -p aq-node-git --locked --lib lfs -- --nocapture` | 17 passed, 0 failed, 0 ignored |
| `AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime cargo test -p aq-node-git --locked --lib workspaces::tests::hydration -- --nocapture` | 3 passed, 0 failed, 0 ignored; real client enabled |
| `cargo test -p aq-worker --locked --lib lfs_capacity -- --nocapture` | 1 passed, 0 failed, 0 ignored |
| `cargo test -p aq-worker --locked --lib actual_native_pipeline` | 1 passed, 0 failed |
| `cargo test -p aq-worker --locked --lib extended_workspace_journal_restart` | 1 passed, 0 failed |
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy -p aq-node-git -p aq-worker -p aq-sandbox-archive --all-targets --locked -- -D warnings` | Passed, including final incremental recheck; warnings denied |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Passed; full comparison, 105 test binaries, limit 105 |

The real-client fixture's independent `sha256sum` matches the 1,048,576-byte
payload, `bytes(range(256)) * 4096`:
`fbbab289f7f94b25736c58be46a994c441fd02552cc6022352e3d86d2fab7c83`.
It observed 1,048,576 bytes each for unique cache, working files, sandbox
expansion and allocated working disk; process VmRSS and VmHWM were both
18,288 KiB. The primary-plus-read-only-sibling fixture charges 2,097,152 bytes
for each category across the two independent repository stores.

The executable peer fixture exercises authenticated cold/warm reads, only-missing
transfers, corrupt warm manifests, revocation, disk reservation before transfer,
retained edits, checkpoint-bound raw uploads and a mismatched covering receipt.
The cache fixtures exercise concurrent requests, authorization isolation, short,
excess, wrong and interrupted data, allocation failure, restart and eviction pins.
The existing CI workspace test job supplies the pinned client and runs these tests.

Earlier checks exposed and corrected a borrowed callback lifetime, a missing HTTP
helper in the disposable runtime, and an attempt to mutate the signed reservation.
The latter now has a separate durable supplemental source charge. The broader
`cargo test -p aq-worker --locked --lib hydration_scenarios` run before that fix
had 74 passes, 1 failure (the new capacity test), and 31 existing ignored physical
host tests. A subsequent targeted assertion was corrected to compare with the full
accepted reservation rather than the smaller source-only bound. The corrected
capacity test and both ordinary/grant regression tests passed in the final tree.
One earlier
native filter matched zero tests and is not counted as validation.

Full container launches, the ignored pinned-host scenarios and a real central
multi-service peer were not run in this sandbox. The source extension's peer
contract and executable examples are documented in `git-lfs-source-exchange.md`;
feature advertisement remains unchanged pending coordinated peer rollout.
