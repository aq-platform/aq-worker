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

The node sends these checks with its `/v1/worker/environments/ready` report:

```json
{
  "ready": [],
  "checks": [{
    "digest": "<admitted digest>",
    "image": "<admitted image reference>",
    "state": "not_pulled",
    "failure": {"kind": "uncertain", "error": "GET <image inspect route>: HTTP 500"}
  }]
}
```

Success has `state: "pulled"`; failure kinds are `absent`, `uncertain` and
`failed`. `Held::report` also exposes the typed snapshot locally. A server that
refuses the additive field with HTTP 400/422 receives the legacy ready payload;
the worker logs that incompatibility once and stops probing until restart.
Server acceptance, persistence and display of `checks` require integration
verification: server source is not part of this authorized workspace. The local
HTTP double verifies the emitted report and the older-schema fallback.

## Verification outcomes

Cargo artifacts and downloads were kept outside the worktree:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo CARGO_INCREMENTAL=1
```

The sandbox's shell compiler shim drops hyphenated environment variable names,
including `CARGO_BIN_EXE_aq-worker`. The first broad test attempt therefore failed
compilation. The completed retry used the bundled compiler and rustdoc directly,
after restoring the runner's `/aq/in/env`:

```sh
export RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc
export RUSTDOC=/opt/aq-rust/sdk/opt/rust/bin/rustdoc
```

- `cargo test -p aq-environment-builder --locked --all-features --lib node::`:
  exit 0, 11 passed.
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend admitted_template_`:
  exit 0, 5 passed. All five also passed in the broad retry.
- `cargo test -p aq-worker -p aq-environment-builder --locked --all-features --no-fail-fast`:
  exit 101 in the completed direct-compiler retry; 1,116 passed, 2 failed,
  61 ignored across 46 top-level result groups (nested child test summaries
  excluded). Environment-builder's full suite passed all 23 tests. The worker
  library passed 443 tests and its main binary passed 116 tests.
- `cargo fmt -- --check`: exit 0.
- `rustfmt --edition 2024 --check crates/aq-worker/tests/docker_local/launch_policy.rs`:
  exit 0; this file is included by a macro, so it is checked explicitly.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`:
  exit 0.
- `python3 scripts/build-budget.py --base-dir /aq/main`: exit 0, full comparison
  against `/aq/main`, 105 integration test binaries, limit 105 and ceiling 105.
  Supplied and freshly fetched main:
  `ac0bfbc55f2f28a1417212eef0f87ec7cfb4817c`.

The two runtime failures are in unchanged tests, confirmed identical to main:

- `docker_local_backend::refuses_socket_not_owned_by_current_user`,
  `tests/docker_local/admission.rs:35`: "no root-owned socket available on this
  host to test the owner check".
- `sandbox_security::agent_user_cannot_read_permit_or_proxy_key`,
  `tests/sandbox_security.rs:201`: `scripts/test-b6b-root.sh` cannot execute
  `docker` (`docker: not found`).

Neither fixture was changed or bypassed. The broad suites need rerunning in an
environment with these prerequisites. Ignored live qualifications were not run.
The Git-dependent timing script could not enumerate this Git-free worktree; its
same assertion detector passed a Git-free scan of all 1,014 non-vendored Rust
files. The scoped source scan found no conflict markers, trailing whitespace or
unexpected files; `build-budget.toml` is unchanged.

AQ's final main fetch returned the supplied revision, which is already an
ancestor of the task head. There is no pending merge or unresolved conflict path
at handoff. No task commit, push, PR publication or hosted CI was performed here.
Desktop incident confirmation and server retention/display of the typed checks
remain unverified; the supervisor requests were unanswered at handoff.
