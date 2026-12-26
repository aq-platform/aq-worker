# Admitted-template readiness and repeated warnings

Original task: `f4d25245-3445-4f88-b303-49995a220728` (desktop digest prefix
`sha256:c98986ae`).

The desktop's exact failing call/error is **not yet established**. Its daemon,
full admitted image reference and daemon responses are unavailable in this
sandbox. They were requested from the supervisor. The symptom alone does not
identify whether the failure is transport, an unexpected inspect status, or a
missing image after a failed pull. No desktop reproduction or deployment is
claimed here.

## Source finding and reproducible failure

`NodeTemplates::pull` previously called `DockerLocalBackend::pull_template` on
every unsuccessful poll. That always called
`POST /v1.44/images/create?fromImage=<encoded pinned reference>` before checking
`GET /v1.44/images/<pinned reference>/json`. A pull transport failure maps to
`Uncertain(BackendFailure)` even if the launch reference already exists locally.
An unexpected inspect status or a post-pull 404 can produce the same error; the
old diagnostic cannot distinguish these causes. The earlier connection probe,
`GET /v1.44/info`, can also collapse an unexpected status to `BackendFailure`.

The existing Docker double now reproduces the transport case in
`admitted_template_already_launchable_needs_no_registry_call`: the image is
present, the pull applies but its reply is lost (the double's error is
`connection reset after apply`, reduced to `CallError::Transport`), and the
old explicit pull operation returns `Uncertain(BackendFailure)`. The new admitted
readiness operation succeeds with just the local GET. This identifies a real
failure mode, **not proof of the desktop incident's cause**.

## Change

The admitted poll now inspects the exact allowlisted reference launch uses.
Only a definitive 404 triggers a pull. It inspects again after pulling, including
a lost pull reply, before deciding readiness. Image-inspect and pull failures retain
the operation and HTTP/transport/JSON error category instead of only `BackendFailure`.
Registry response bodies are not included in diagnostics. The explicit launch
pull operation and container launch path are unchanged.

The poll maintains a typed check for every admitted image reference. Identical failures
log immediately, then once every 30 minutes. Changed failures and failures after
recovery log immediately. Checks disappear when their digest leaves admission.
The fake-clock backoff test covers an hour of eight-second polls without sleeping.

The poll's backend suppresses per-call timeout warnings so connection and image
query timeouts also use this backoff. Other callers retain their existing timeout
logging. A paused-clock tracing test verifies both paths.

The typed snapshot remains available through `Held::report`; failure logs include
structured digest, image, state and failure fields. The poll additionally sends a
bounded projection of those same records on the ready route, described below.

`admitted_template_reference_succeeds_when_bare_digest_inspect_is_404` additionally
proves that a bare digest lookup can return 404 while the configured launch
reference succeeds. This is a tested reference mismatch hypothesis, not evidence
that the desktop daemon has that mismatch.

## Historical verification of the original readiness change

Artifacts and downloads are outside the worktree. Cargo commands use
`CARGO_TARGET_DIR=/tmp/aq-target` and `CARGO_HOME=/tmp/aq-cargo`.

- `cargo test -p aq-environment-builder --locked --all-features --lib node::`:
  exit 0, all 11 tests passed (including backoff and ready-only HTTP bodies).
- `cargo fmt -- --check`: exit 0.
- `rustfmt --edition 2024 --check crates/aq-worker/tests/docker_local/launch_policy.rs`:
  exit 0.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`:
  exit 0.
- `python3 scripts/build-budget.py --base-dir /aq/main`: exit 0, 105 integration
  binaries, limit/ceiling 105; full comparison with `/aq/main` at
  `ac0bfbc55f2f28a1417212eef0f87ec7cfb4817c`.

The first broad test command hit the sandbox compiler wrapper's loss of
`CARGO_BIN_EXE_aq-worker`. Retrying with
`RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc` and
`RUSTDOC=/opt/aq-rust/sdk/opt/rust/bin/rustdoc` completed:

`cargo test -p aq-worker -p aq-environment-builder --locked --all-features --no-fail-fast`
exited 101. All six `admitted_template_` tests passed, as did the worker's 443
library tests and all 23 environment-builder tests. Four targets had failures:

- `host_terminal::tests::real_host_shell_survives_detach_resizes_and_ends_only_its_own_socket`:
  host home absent. The isolated retry with
  `cargo test -p aq-worker --locked --all-features --bin aq-worker host_terminal::tests::real_host_shell_survives_detach_resizes_and_ends_only_its_own_socket`
  also exited 101 with the same error.
- `service_enroll_refuses_an_invalid_machine_key_before_any_request`: HOME not
  set. `cargo test -p aq-worker --locked --all-features --test controller_cli service_enroll_refuses_an_invalid_machine_key_before_any_request`
  passed with `XDG_CONFIG_HOME=/tmp/aq-cli-config`,
  `XDG_STATE_HOME=/tmp/aq-cli-state`, `XDG_CACHE_HOME=/tmp/aq-cli-cache`, and
  `XDG_RUNTIME_DIR=/tmp/aq-cli-runtime`.
- `refuses_socket_not_owned_by_current_user`: no root-owned socket available.
- `agent_user_cannot_read_permit_or_proxy_key`: docker not found.

All four failing test source files are byte-for-byte identical to supplied main;
no test fixtures were bypassed or changed. This attempt did not execute a separate
main build. The previous attempt also reported the socket and Docker failures.
Hosted CI with the required prerequisites remains pending.

The supplied main is already an ancestor of retained head (`git -c
safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main head`,
exit 0). No unresolved conflict paths were found in changed source. This is a
managed checkout: AQ retains edits and handles commits/publication and any newer
main integration. No commit, push or hosted CI was performed here.

Live desktop confirmation remains a separate follow-up. The server extension is
now deployed; the worker request change is described below.

## Typed ready reports (task 469a4e84)

The request is now `{"ready": [...], "checks": [...]}`. The ready list and launch
selection are unchanged. A check contains exactly `digest`, `state`,
`error_category`, `first_seen_ms`, `last_seen_ms`, and `repeat_count`. The local
snapshot's `image` and diagnostic strings are never serialized on this route.

Contract and PR review references: aq-server revision
`62546762fa1bf38b69e0fe8e4faf87507ce489b9` (PR #1164),
`crates/aq-environments/src/worker.rs:179` (`Ready`), `:188` (256-check limit),
`:192` (`TemplateCheck`), `:208` (`CheckState`), `:226` (`ErrorCategory`), and
`:251` (`valid_checks`). The server schema test mirrored by the worker fixture is
`worker::tests::a_report_with_checks_parses_them_typed` at `:715`, alongside
`a_report_with_only_ready_parses_with_no_checks`,
`an_unknown_state_or_field_is_refused`, and `inconsistent_checks_are_refused`.

Local states map as follows:

| Local observation | Wire state | error_category |
| --- | --- | --- |
| Pulled | `pulled` | `null` |
| NotPulled / Absent | `absent` | `null` |
| NotPulled / Uncertain | `uncertain` | `backend_failure` |
| NotPulled / Failed | `failed` | `other` |

The server also permits `transport` and `not_found` categories. The local error
type does not distinguish those categories, so the projection uses the broader
categories above; it does not classify diagnostic text. The server allows
`error_category` to be omitted (default null); this worker emits it explicitly.
`checks` is optional on the server (default empty); this worker normally emits it.

Every local record has positive epoch-millisecond first/last times and a
consecutive repeat count starting at 1. A changed wire state/category resets
the count and first time; a changed image starts a new record. Changing only
the failure diagnostic still logs immediately but does not reset these counts. Last time is
clamped against clock rollback, and the i64 count saturates. These counters do
not affect the existing monotonic-clock 30-minute warning backoff. Records are
still removed when their admitted digest/reference disappears.

The wire list contains at most 256 checks, sorted by digest, with exactly one
check per lowercase `sha256:<64 hex>` digest. If admitted references share a
digest, a pulled reference wins; otherwise the first reference in local record
order wins. Invalid digests are omitted from diagnostics. Larger snapshots keep
the first 256 digests. These wire limits never trim `Held::report` or the ready
list. The numeric bounds are `0 < first_seen_ms <= last_seen_ms` and
`1 <= repeat_count <= i64::MAX`, as validated by the server.

### Compatibility

The server's documented compatibility path (`Ready.checks`, worker.rs:181-185)
is a ready-only request, which clears any previous check state. An older server
rejects an unknown field with HTTP 400. On the first 400 for a typed ready
request, the client logs one warning, immediately sends ready-only once, and
uses ready-only for its remaining lifetime. A worker restart enables typed
reports again after a server upgrade. The latch is set even when fallback
fails, so there is no per-poll capability probing or extra retry loop. Normal
poll scheduling and existing error handling remain in effect.

This intentionally treats any 400 as a compatibility refusal; response bodies
are not read or logged to classify it. A malformed typed report can therefore
also disable diagnostics until restart. Other statuses and transport failures
use the existing error path and do not activate compatibility mode.
`a_server_refusing_checks_is_probed_only_once_per_client` tests 451 calls both
with a successful fallback and with a server refusing both forms: exactly one
typed request and 451 ready-only requests in each case.

### Contract evidence

`crates/aq-worker/tests/fixtures/environments-ready.json` is derived from the
server schema test above, adding the schema's `absent` case. The aq-worker test
`admitted_template_ready_request_matches_server_contract_fixture` captures the
actual HTTP request from `node::hold` for present, absent and backend-error
observations. It checks positive first/last times, canonicalizes only those
runtime epoch values to the fixture's epoch, and compares the entire JSON body.

Run `python3 scripts/check-ready-server-contract.py <aq-server-checkout>` to
compile the supplied server checkout's actual `Ready` types, `valid_checks`
function, and four schema tests verbatim in an isolated temporary crate, plus a
test decoding and validating that same worker fixture. The script prints the
source location and schema hash; it does not maintain a guessed schema copy or
modify the server checkout. It seeds dependency resolution from the supplied
server's Cargo.lock, preserving its serde/serde_json versions. Build output is
under `/tmp`.

At initial inspection, AQ's read-only `server.deployment` command reported both
`deployed_commit` and `source_revision` as
`62546762fa1bf38b69e0fe8e4faf87507ce489b9`, with no open deployment. The supplied
server checkout is pinned to that exact revision. The acceptance evidence is a
test against the deployed revision's own schema and validator, **not** a live
POST or a database retention test. Worker rollout is a separate owner decision
(3ee789af) and is outside this task.

On rechecking the retained task on 2026-12-26, `aq server deployment` instead
reported deployed/source revision `f80e1f10bf5650eda4e277d17418c3b781548881`,
with no open deployment. The mounted server checkout remains pinned to
`62546762`. To verify the newer deployed revision, the following exact source
inputs were retrieved without credentials:

- `https://raw.githubusercontent.com/aq-platform/aq-server/f80e1f10bf5650eda4e277d17418c3b781548881/crates/aq-environments/src/worker.rs`
- `https://raw.githubusercontent.com/aq-platform/aq-server/f80e1f10bf5650eda4e277d17418c3b781548881/Cargo.lock`

They were staged under `/tmp/aq-server-f80e1f10` with their repository-relative
paths. `python3 scripts/check-ready-server-contract.py /tmp/aq-server-f80e1f10`
exited 0: all five schema/fixture tests passed against those deployed sources.
The complete `worker.rs` also compares byte-for-byte equal to the mounted
`62546762` file (`cmp` exited 0), so the contract citations and schema hash above
apply unchanged. This is the deployed-revision schema evidence for criterion 3;
no live route POST or worker rollout was performed.

### Verification of the typed ready change

Rust checks in this sandbox use the following environment, with caches and build
artifacts outside the retained worktree:

```sh
export CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target CARGO_INCREMENTAL=1
export RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc
export RUSTDOC=/opt/aq-rust/sdk/opt/rust/bin/rustdoc
```

- `python3 scripts/check-ready-server-contract.py /aq/projects/a22afccc-d61a-5f77-aef8-9fd73311c68a`:
  exit 0, five tests passed (four original server schema tests plus the worker
  fixture). Extracted schema SHA256:
  `ce7fdf66b91398585cee6d4939d74cae5f97fffedba6f0b70a6c8b2fa1f14124`.
- `cargo test -p aq-environment-builder --locked --all-features --lib node::`:
  exit 0, all 14 tests passed; the broad run also passed all 26
  environment-builder library tests.
- `/tmp/aq-target/debug/deps/docker_local_backend-fa0a0a3554624805 --exact admitted_template_ready_request_matches_server_contract_fixture --nocapture`:
  exit 0, one test passed. This is the binary built by the broad Cargo suite
  command in this worktree; it was run directly while that command continued
  through the unrelated worker library tests.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`:
  exit 0.
- `cargo fmt --all -- --check`: exit 0.
- `rustfmt --edition 2024 --check crates/aq-worker/tests/docker_local/launch_policy.rs`:
  exit 0 (the test module is included with `include!`).
- `python3 scripts/build-budget.py --base-dir /aq/main`: exit 0; full comparison
  against supplied main `18ebfe1b1d5b186d1dc1b9d394c402c304bb7f19`, baseline
  `/aq/main`, 105 integration binaries, limit/ceiling 105.
- `python3 scripts/check-timing-assertions.py`: exit 0, 1016 tracked Rust files,
  using a temporary Git index under `/tmp` loaded from AQ's read-only `head` and
  `GIT_WORK_TREE=/aq/work`; the managed worktree itself has no `.git`.

The full command
`cargo test -p aq-worker -p aq-environment-builder --locked --all-features --no-fail-fast`
exits 101 with exactly the four environment-dependent failures listed below,
all reproduced by the comparison commands on supplied main. All other enabled
tests pass, including the worker's 445 library tests (33 qualification tests
ignored), all 26 environment-builder tests, all seven `admitted_template_` tests,
and both worker doctests. The Docker backend target reports 125 passed,
1 failed (the host socket prerequisite), and 9 ignored. No ignored physical,
Docker/image, or named-readonly qualifications were forced on.

Required hosted CI on the published revision is pending AQ publication; it was
not run against an old published head in place of these retained source changes.

AQ's checkout notes identify the supplied Git snapshot as frozen. `git -c
safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor
main head` exits 0; `base` and `main` name the supplied main revision above,
while retained task `head` is `61d741dc760e85b2fd88c50d9f7c70dea05504bf`.
The supplied main is already an ancestor of that task commit. No supplied merge
or conflict paths remain to resolve. No commit or push
was performed. AQ owns publication, any integration of a subsequently fetched
main, and hosted CI on the published revision. Worker rollout is outside scope.
The read-only query `curl --fail --silent --show-error
https://api.github.com/repos/aq-platform/aq-worker/commits/main` also returned
`18ebfe1b1d5b186d1dc1b9d394c402c304bb7f19` during this recheck, matching the
supplied main already in the task's ancestry; no additional merge was needed.

Supplied-main environment comparison was executed in `/aq/main`, using the same
Rust environment above except `CARGO_TARGET_DIR=/tmp/aq-main-target` (a private
build directory). Each of these exact commands exits 101 with the named
sandbox prerequisite missing:

```sh
cargo test -p aq-worker --locked --all-features --bin aq-worker host_terminal::tests::real_host_shell_survives_detach_resizes_and_ends_only_its_own_socket
cargo test -p aq-worker --locked --all-features --test controller_cli service_enroll_refuses_an_invalid_machine_key_before_any_request
cargo test -p aq-worker --locked --all-features --test docker_local_backend refuses_socket_not_owned_by_current_user
cargo test -p aq-worker --locked --all-features --test sandbox_security agent_user_cannot_read_permit_or_proxy_key
```

The errors, in that order, are `host home absent`, `HOME is not set`,
`no root-owned socket available on this host to test the owner check`, and
`exec: docker: not found`. The four test source files are also byte-for-byte
identical to supplied main. No environment fixtures or unrelated tests were
changed to bypass those prerequisites.
