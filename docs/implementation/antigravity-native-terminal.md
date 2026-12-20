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
