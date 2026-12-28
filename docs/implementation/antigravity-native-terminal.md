# Antigravity native terminal

The native docker-local recipe uses the pinned Antigravity CLI 1.5.25
interactive interface. Earlier recipes keep their stream-json invocation.
The public launch argument is a fixed instruction to use `read_file` on
`/aq/in/prompt`. The task remains in the existing input mount. No task text
passes through shell syntax, CLI flags or synthetic terminal keystrokes.

The runner uses a fresh private home, the existing credential transport, the
assigned workspace and the pinned model. Native AQ container sessions pass
`--dangerously-skip-permissions` so tool permission questions, including reads
from mounted task inputs, do not stall unattended work. This approves all CLI
tool requests. The container, its mounts and AQ grants enforce access limits.
CLI permission prompts are not an isolation boundary. The legacy stream
runner keeps its original argument list. AQ seeds the CLI's local
first-run cache using the state seen with optional sharing unchecked. The
runner does not change the account or accept a consent prompt. The terminal
reflects agy's UI, which may include status summaries even with
`showThinking` off. Input and resize reach the CLI through its own PTY. Both
output channels pass through the same credential filter. A token refresh
must leave a readable login before that terminal can continue forwarding.

## Life cycle and receipt

The runner installs [CLI hooks](https://antigravity.google/docs/hooks/) in
the private home. A local Unix socket accepts bounded JSON from same-owner
clients. The runner validates the initial task, root conversation, model,
workspace and exact private transcript path. Hook and transcript data must
be treated as untrusted sandbox input. The CLI and tools run under the
same identity. This evidence cannot confer authority outside the attempt.

* `SessionStart` binds the conversation. A missing initial hook times out.
* `PostToolUse` must report a successful read of the task file with actual
  line data. The matching transcript entry must be a completed read. The
  hook and the transcript record may arrive in either order: the CLI can
  flush the tool step and deliver the next `PostInvocation` first.
* An idle `NO_TOOL_CALL` Stop without a confirmed read ends with stop-marker
  subtype `error_task_file_unconfirmed`. The message names one of these codes:
  `task_file_not_read` (no `read_file` of the task file was reported),
  `task_file_read_failed` (the read returned an error or no line data) or
  `task_file_read_unmatched` (the transcript has no completed read at the
  reported step).
* `PostInvocation` and `Stop` advance a bounded record reader. Only
  observed per-call counters, tool names and step metadata enter the live
  projection. A missing thinking-token count stays unknown. The CLI's
  transcript has no independent cumulative usage total.
* A successful `Stop` requires an idle root, no continuation or error,
  `NO_TOOL_CALL` and a nonblank completed final planner response. The runner
  rechecks the final record before extracting the answer. It never extracts
  an answer from screen text, prompt content or tool output. The existing
  login publication check also covers the final answer.
* An unsuccessful idle `Stop` reports `Antigravity idle Stop failed` with
  `termination_reason` and `error` from that bound hook. Missing fields are
  labelled `absent`; empty fields are labelled `empty`. A provider error takes
  precedence over the task-file handshake, even if no read was attempted.
  Hook input remains bounded to 1 MiB. Diagnostics stay in the private result
  path: original and refreshed login markers are masked before transcript
  publication, and an unreadable current login withholds the diagnostic.
  The driver applies its existing secret redaction before its 256-byte
  diagnostic cap and 500-byte conclusion cap. Free-form diagnostics do not
  enter live observations or the terminal, and cannot supply a final answer.
* The runner requests normal exit with at most three bounded Ctrl-D presses
  after the hook. An early process exit cannot fabricate a successful result.

The native projection uses the existing Antigravity observation format.
The new launch recipe records the change in producer. The observation engine
still receives the attempt's projected records only. It never opens the
private `brain` tree. Prompt content, tool arguments and tool output stay out
of the projection. The final answer belongs in the existing result channel.

## Local verification

Run `cargo test --locked -p aq-antigravity-mapper --all-features`. Tests cover
PTY input and display, login marker updates, root binding, read denials,
interruption, terminal transcript integrity and usage deduplication. An
isolated 1.5.25 probe with a scripted loopback provider should show the
native model, tool activity and final reply. Check a clean exit, one private
assistant marker, the two model calls for a single read plus final reply,
and no raw task content in projected records. A signed-in qualification must
verify that the provider allows CLI hooks. A visible reply alone is insufficient.

## Desktop exit-1 investigation (2026-12-21)

Task `8c8f52a9-7a48-4786-acc3-c5e60e8c5357` cites desktop node
`863c386e-d38b-49a7-88c1-42bee4d9e4dc`, aq-git attempts gen6 `3013016c`
and gen8 `6e0574e4-7b95-5de0-8f4f-5c858be71845`, and result
`482a062f-84e3-4cb9-af8a-ca7ba0847cac`. Its previous repair attempt
`34a389a7-4483-579e-aa48-1e7ad23a3ba6` also returned only
`Antigravity ended without a successful idle Stop`.

On supplied main `ab8d674f8477580e2225dc32057b64bedafa5919`, that exact
message has one emitter: `Session::receive` in the native interactive mapper.
It is reached **after** a bound root Stop with `fullyIdle=true` and
`continuationActive=false`, when termination is not `NO_TOOL_CALL` or the
error field is not empty. Thus the message does not establish a spawn failure
or even an absent Stop: it discards the reason for an unsuccessful Stop.
`finish` then writes an error marker and returns 1 even if agy exited 0.
An error with `NO_TOOL_CALL` and no confirmed read was additionally misreported
as a task-file failure. Both diagnostic defects are corrected here.

The fake-CLI regression `fake_cli_failed_stop_preserves_reason_in_the_failure_marker`
runs the installed Perl hook command through the real Unix socket server and
`finish`. Before the fix it failed with the exact generic message above.
It now checks denial before task-file read, unavailability with `NO_TOOL_CALL`,
interruption and absent fields. The login diagnostic test checks masking of
both login versions, withholding during an unreadable refresh, and exclusion
of free-form errors from live observations.

The historical node's underlying provider/install failure is **not established**
by those generic receipts. No node journal, original hook error, release/boot
inventory, template digest or credential-grant receipt was mounted. The scoped
task thread contains only the generic previous-attempt result; direct review
of the referenced result returned HTTP 400. Sanitized receipts were requested
from the supervisor. Operator follow-up must correlate these same attempts
with worker release/boot, adapter fingerprint, template/CLI pin and grant
validation, then inspect the Stop termination reason and error. Do not infer
a missing login, grant or CLI install from exit 1 alone. No credential or live
node configuration was changed. A fresh authorized run after publication is
needed to diagnose the historical failure if the original hook was not retained.

AQ supplied identical `base`, `head` and `main` refs at `ab8d674f`; ancestry
was verified. No merge is needed against that supplied main. Later upstream
changes and publication remain AQ's responsibility.

Checks used `CARGO_TARGET_DIR=/tmp/aq-target` and `CARGO_HOME=/tmp/aq-cargo`:

| Command | Outcome |
| --- | --- |
| `cargo test --locked -p aq-antigravity-mapper --all-features --lib fake_cli_failed_stop_preserves_reason_in_the_failure_marker` before the fix | Exit 101, 1 failed with the exact generic production message |
| `cargo test --locked -p aq-antigravity-mapper --all-features --lib` after the fix | Exit 0, 27 passed |
| `cargo test --locked -p aq-sandbox-archive --all-features --lib cli_error::tests` | Exit 0, 4 passed, including redaction before clipping and structured error conclusions |
| `cargo clippy --locked -p aq-antigravity-mapper --all-features --all-targets -- -D warnings` | Exit 0 |
| `cargo fmt -- --check` | Exit 0 |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0, full comparison with `/aq/main`, 105 binaries against limit 105 |
| `cargo test -p aq-worker --locked --all-features --test docker_local_backend antigravity` | Exit 101 before tests: unchanged `tests/docker_local/checkpoint.rs:101` requires compile-time `CARGO_BIN_EXE_aq-worker`, unavailable here |

No worker integration test pass, hosted CI pass, live desktop repair or exact
operator credential/install remediation is claimed. The original desktop
root cause remains unverified; the diagnostic fix is ready for AQ publication.
