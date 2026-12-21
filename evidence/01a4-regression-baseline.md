# 01a4 final-message regression verification

Task: `84a0156f-0000-4000-8000-00000000024e`, checked 2026-12-21.

* Baseline: `4ac1f5f2586fb47b79a38f7d5bb575a906e352a5`.
* Main: `364131c962c04ff91bd147f29eaf544a0781fccd`, the merge of PR #359.
* `/aq/main` was tested unchanged. `/aq/work` has the same production source,
  with the test additions in this change. The delivery SHA is not assigned yet.
* Each checkout used its own target directory, with incremental builds enabled
  by the repository profiles. No task-branch commit or publication was made.

## Original tests

The two final-message regressions in `tests/support/recovery_source.rs` are:

* `unclaimed_native_stop_posts_final_text_after_retention_and_replays_without_a_second_comment`
* `unclaimed_final_message_failures_never_hold_retained_source_or_change_the_stop`

On the baseline, an overlay containing only these tests and their added
`WorktreeSlot` fixture helpers failed compilation with exit **101**, eight
errors (`E0432`, `E0599`), and **no tests executed**. The missing APIs are
`retain_unclaimed_after_restart`, `UnclaimedStopReport`, the runner's
`final_message` module, `PostStatus`, and `ResultStopCause::unclaimed_outcome`.
This is not counted as behavioral regression evidence. Copying their production
implementations into a shim would invalidate that comparison.

That baseline invocation was
`cargo test -p aq-worker --locked --all-features --lib unclaimed` in
`/tmp/01a4-baseline`, with `CARGO_HOME=/tmp/aq-cargo-home` and
`CARGO_TARGET_DIR=/tmp/aq-target-baseline`.

On unchanged main, the following command exited **0**, with **5 passed, 0 failed**,
including both named regressions:

```sh
cd /aq/main
export CARGO_HOME=/tmp/aq-cargo-home
export CARGO_TARGET_DIR=/tmp/aq-target-clean-main
cargo test -p aq-worker --locked --all-features --lib unclaimed
```

PR #359 added no `native_source` test hunks. The supporting command
`cargo test -p aq-worker --locked --all-features --test native_source` ran in
`/aq/work` and exited **0**, with **8 passed, 0 failed**.

## Behavioral comparison

The added tests call the existing `reconcile_native` entry point twice, each
time reopening the persisted journal and opening a real agent channel against
a loopback issuer and comment service. Source custody is established first by
the existing Git push and acknowledged terminal-retention APIs. Thus failure
cannot be attributed to the separate source-retention fix missing on baseline.

All four names have prefix
`native::runner::recovery::tests::source_retention::recovery_final_message::`:

| Test suffix | Baseline | Main production + test additions |
| --- | --- | --- |
| `unclaimed_recovery_claude_natural_replays_one_comment` | FAIL | PASS |
| `unclaimed_recovery_claude_slot_freed_replays_one_comment` | FAIL | PASS |
| `unclaimed_recovery_codex_natural_replays_one_comment` | FAIL | PASS |
| `unclaimed_recovery_codex_slot_freed_replays_one_comment` | FAIL | PASS |

The exact comparison commands were:

```sh
cd /tmp/01a4-baseline
export CARGO_HOME=/tmp/aq-cargo-home
export CARGO_TARGET_DIR=/tmp/aq-target-baseline
cargo test -p aq-worker --locked --all-features --lib unclaimed_recovery_

cd /aq/work
export CARGO_TARGET_DIR=/tmp/aq-target
cargo test -p aq-worker --locked --all-features --lib unclaimed_recovery_
```

Baseline: **exit 101; 0 passed, 4 failed**. Each failed at
`recovery_final_message.rs:175`:

```text
assertion `left == right` failed: <harness>/<trigger>: recovery must post the final message
  left: 0
 right: 1
```

Main production with these test additions: **exit 0; 4 passed, 0 failed**.
Each case observed two requests with the same per-attempt operation ID and
identical sanitized, fenced, clipped body, but one stored comment. Each also
asserted retained source custody, no slot retention hold, no result claim or
report, and byte-identical process stop observations after both recoveries.

The baseline overlay changed only:

* `crates/aq-worker/tests/support/recovery_source.rs`: the `with_routes` fixture
  hook/module declaration from this change, plus the existing main test helper
  `leave_unpushed_and_uncommitted_work` (the only additional fixture shim needed).
* `crates/aq-worker/tests/support/recovery_final_message.rs`: copied unchanged
  from this change. `cmp` succeeded. SHA-256:
  `7c0a26f678d95059105b65166c327319e75367853d4ae94d8302897ad8cfd81c`.

No production implementation, manifest, lockfile, or dependency was overlaid.
`git diff --check` on that overlay exited **0**.

An initial trial omitted the fake daemon's `/volumes` response and failed during
fixture reconciliation on both versions. That fixture was corrected before the
comparison above; those earlier failures are not counted as regression evidence.

After the correction, the broader focused command in `/aq/work`,
`cargo test -p aq-worker --locked --all-features --lib unclaimed`, exited **0**:
**9 passed, 0 failed**.

## Other local checks

All commands ran in `/aq/work` with `CARGO_HOME=/tmp/aq-cargo-home` and
`CARGO_TARGET_DIR=/tmp/aq-target` for compilation:

| Command | Outcome |
| --- | --- |
| `cargo clippy -p aq-worker --locked --all-features --tests -- -D warnings` | Exit 0 |
| `cargo fmt -- --check` | Exit 0 |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0; full comparison with `/aq/main`, 105 binaries, limit/ceiling 105 |

The build-budget baseline is main
`364131c962c04ff91bd147f29eaf544a0781fccd`. The diff was reviewed; only the
two test files and this evidence file differ from that checkout. No build
output is under `/aq/work`.

Refreshing main through AQ returned that same commit. The supplied head already
contains it: `git -c safe.directory=/aq/git-source --git-dir=/aq/git-source
merge-base --is-ancestor main head` exited **0**. No merge or conflict resolution
was needed, and no unresolved paths or conflict markers were found.

## Limits and delivery

These are synthetic stopped-journal recovery tests with loopback services, not
live provider sessions or an OS process restart. The mock comment service
implements operation-ID deduplication; hosted server persistence was not probed.
Observation-engine production source is unchanged, including digest-only content
references.

Publication, merge of the test strengthening, and required hosted CI on its exact
delivery SHA remain for AQ. No hosted CI run ID or delivered SHA is available
for this unpublished change; neither is claimed green here.
