# OpenCode result path and change-report investigation

Assignment: a7c3e5f1-2b4d-4e6a-9c8b-0f1e2d3c4b5a.
Baseline supplied by the runner: 977bd16dfc9b7dc1a93a78b078d3098c79101926 (`/aq/main`).

## Preserved incident references

The assignment identifies aq-playbooks qualification task
ffb0a5c8-a3dc-462d-8238-dc294017dc5c, attempt
d7063184-fdec-57da-a0e8-e9fec3125805, result
00076ec7-4690-4305-a7db-5125c6dec25e and published head
ffacc82a7befd94ba40804651d75196892472e74 on aq-platform/aq-playbooks PR #31.
The reported additions were a literal
`$AQ_AGENT_RESULT_DIR/submissions/request.json` and `readme-task.txt`, despite
`Changes: none`. The prior investigation is task
291919a4-f7a8-40d7-a67f-698918c98a04, attempt c0a7fbcb, result ffff7ed8,
comment 3148ab32; the related operator bundle is d26cbd97.
These references are supplied evidence, not newly fetched observations.
No original evidence was modified and no qualification probes were dispatched.

## Cause in the pinned source

`native/launch/claude_docker/prepare.rs::adapter` exports the result directory
only to the **node driver**. The OpenCode recipe environment,
`packaging/worker/restore-harness.py` bundle launcher and
`aq-handoff-note::harness::OPENCODE_RUNNER` do not export either result variable
to OpenCode. The runner exports the sandbox launch environment and reads
`/aq/in/prompt` on stdin. It does not shell-expand that file. The bundle recipe
identifies its result producer as `node_driver_stream_json_final_message_v1`;
it does not install an in-sandbox result client channel.

Before this fix, `sandbox_driver::input_entries` passed the full centrally
rendered startup prompt through to `aq-sandbox-archive::inputs::entries`.
That included `aq-agent-result-local/artifacts/startup.md`, which told the agent
to write to the unexpanded variable path. `entries` appended a contradictory
runner note saying the client and variables were unavailable. An OpenCode
structured write tool has no shell expansion step: using the supplied string
as a relative path creates the literal directory below `/aq/work`. The staged
runner regression confirms the variables are unset and prompt variable bytes
reach the fake executable unchanged; it does not invoke a model or real tool.
The prior investigation's tool reproduction is supplied evidence for the
structured-write step. The original deployed bundle/environment and original
tool transcript are not present in this sandbox, so their exact historical
bytes remain unverified.

`aq-handoff-note::stream::verify_claim` checked only claims of changes when
copy-back found none. The reverse was accepted. `conclusion_of` put the agent's
claim in `Changes:` even when `Copied:` listed actual changes. Publication is
independent: `native/result/source.rs::push` calls `Node::finish_result`, which
stages the checkout with `git add --all` and pushes the frozen commit. Thus a
false no-change claim could be successful while both added files were retained
and published. The OpenCode Docker-double regression exercises this case.
The historical attempt's individual copy-back events are unavailable here.

A second detection weakness is that `sync_tree` reports writes relative to the
current node copy, not the launch tree. Repeating copy-back after the node copy
already contains edits returns no writes even though those edits will be in the
published tree. A local regression exercises that state. This is not evidence
that the historical attempt used this path; current intermediate Git recording
uses a scratch worktree, not the live source files.

## Change

The shared docker-local input builder in `aq-sandbox-archive` removes the exact
centrally rendered result-client startup module before delivering the prompt,
preserving the task and adding the existing node-owned runner protocol. The
input builder refuses sandbox result-variable overrides. Result channel
creation enforces canonical paths disjoint from the captured workspace in
`aq-agent-client::completion::storage::ChannelStorage::create`; that remains
the only result-submission channel.

The shared copy-back validator refuses both literal variable spellings
(`$AQ_AGENT_RESULT_DIR` and `${AQ_AGENT_RESULT_DIR}`) before writes. This also
covers intermediate source snapshots and recovery, which use the same validator.
The archive code validates the returned trees before writing and compares the
retained primary and writable sibling trees with their launch snapshots.
The comparison includes additions, removals, content and mode changes.
Observed changes lead the bounded result summary, with the original agent claim
retained for diagnosis. A `Changes: none` claim with observed changes is marked
incomplete and writes a failed exit record. Source may still be retained for
review; it cannot be silently reported as a successful no-change result.
The implementation is shared by OpenCode, Codex, Claude and Antigravity.

## Checks from the initial attempt

All Cargo commands use `CARGO_TARGET_DIR=/tmp/aq-target`. No live provider, shared service,
credential access, qualification redispatch, commit or push is part of these checks.

- `export CARGO_TARGET_DIR=/tmp/aq-target` before Cargo builds/tests.
- `cargo test -p aq-handoff-note -p aq-sandbox-archive --locked --lib`:
  final rerun exit 0; 38 handoff tests and 75 archive tests passed; one existing
  archive test ignored because it requires a real sandbox daemon/template.
  The first run exited 101: 37 handoff tests passed and the new assertion about
  preserved Markdown failed. The existing parser removes leading Markdown;
  the assertion was corrected to compare its parsed claim. The behavior under
  test (rejecting a dirty no-change claim) already worked in that first run.
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend opencode_`:
  exit 0; 12 passed, 99 filtered out. Includes both new incident regressions
  and the staged runner environment/stdin check. No live provider was used.
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend sandbox_driver_`:
  exit 0; 17 passed, 94 filtered out. Includes writable sibling isolation,
  shared source copy-back, login refusal, and all-harness prompt/environment checks.
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend channel_is_required_named_in_env_and_its_credential_guarded`:
  exit 0; 1 passed, 110 filtered out. Checks the final trimmed-startup-module
  handling and refuses either result-variable override for all four harnesses.
- `cargo fmt -- --check`: initial checks exited 1 with formatting differences;
  `cargo fmt` applied formatting. Final check exit 0.
- `python3 scripts/build-budget.py --base-dir /aq/main`: full comparison,
  baseline `/aq/main`, supplied revision above. Exit 1: integration test binaries
  remain 105/105, but the worker library is 65,283 lines versus main's 65,260 (+23). `build-budget.toml` was not edited; no code
  was removed or moved merely to lower the line count, as the assignment forbids.

- `cargo clippy -p aq-worker --locked --all-features --test docker_local_backend -- -D warnings`:
  exit 0; no warnings.

The full workspace suite, live Docker/provider qualification and historical
bundle inspection were not run. The retained source diff was reviewed against
`/aq/main` using Python `difflib.unified_diff` because this checkout has no `.git`.

## Delivery retry checks

The unchanged budget check reproduced the initial 65,283-line failure. The
retry gives the archive crate responsibility for filtering its launch inputs
and for applying and comparing its captured trees. The driver uses one launch
snapshot for staging and copy-back.

- `python3 scripts/build-budget.py --base-dir /aq/main` exited 0 against supplied
  revision `977bd16dfc9b7dc1a93a78b078d3098c79101926`. It reported 65,254 worker
  library lines (limit 65,260) and 105 integration test binaries (limit 105).
- `cmp /aq/main/build-budget.toml build-budget.toml` exited 0.
- `python3 -B -m unittest discover -s scripts/tests -p test_build_budget.py -v`
  exited 0 with 10 tests passing.
- `python3 scripts/package-admission.py --check` exited 0.
- `cargo fmt --all -- --check` exited 0 after formatting.
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend opencode_`
  exited 0 with 12 tests passing. The runner test observed both result variables
  unset. The driver regressions refused the literal result path before copy-back
  and marked the dirty no-change claim incomplete.
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend -- sandbox_driver_ channel_is_required_named_in_env_and_its_credential_guarded`
  exited 0 with 17 tests passing, including prompt and environment checks for
  each of the four docker-local harnesses.
- `cargo test -p aq-handoff-note -p aq-sandbox-archive --locked --lib` exited 0
  with 113 tests passing. The live-daemon warm-container test remained ignored.
- `cargo clippy -p aq-worker -p aq-handoff-note -p aq-sandbox-archive --locked --all-features --lib --test docker_local_backend -- -D warnings`
  exited 0 without warnings.

The retry used `CARGO_TARGET_DIR=/tmp/aq-target` and `CARGO_HOME=/tmp/aq-cargo`.
The live provider, full workspace suite and historical environment were outside
these local checks. No qualification probes were redispatched.
