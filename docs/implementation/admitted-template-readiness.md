# Admitted-template readiness and repeated warnings

Task: `f4d25245-3445-4f88-b303-49995a220728` (desktop digest prefix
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

The typed snapshot stays worker-local through `Held::report`; failure logs include
structured digest, image, state and failure fields. The ready request contains
only `{"ready": [...]}`. The current server's `Ready` schema uses
`deny_unknown_fields`, so no checks field or compatibility probe is sent.
A separate server extension for accepting, retaining and displaying typed checks
is a follow-up; live desktop confirmation is also a separate follow-up task.

`admitted_template_reference_succeeds_when_bare_digest_inspect_is_404` additionally
proves that a bare digest lookup can return 404 while the configured launch
reference succeeds. This is a tested reference mismatch hypothesis, not evidence
that the desktop daemon has that mismatch.

## Verification in this attempt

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

Live desktop confirmation and the server extension remain separate follow-ups.
