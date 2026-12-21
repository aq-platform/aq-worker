# 01a4 final-message regression verification

Task: `84a0156f-0000-4000-8000-00000000024e`, checked 2026-12-21.

## Original verification on main 364131c9

The sections through "Limits and delivery" below record the previous attempt.
The read-only main and checkout names refer to that attempt; the current
checkout and required-check status are recorded in the revalidation section.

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

## Revalidation after AQ integrated main

This attempt starts from retained task commit
`976bcf52409776953e02238ad0e6447595fd32b4`, with AQ's clean integration of
main `be2fe3ae1f3f889f8d7650389a839adef905fd39` supplied as prepared commit
`5bf07b207f05faee2b8dca5c31ee5889bda33906`.

Both ancestry checks exited **0**:

```sh
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor 364131c962c04ff91bd147f29eaf544a0781fccd main
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared
```

Thus supplied main contains PR #359, and AQ has already integrated that main
into the task branch. No additional merge, commit, push, or publication was
performed. AQ must refresh/integrate again if main moves before delivery.

`diff -qr --exclude=.git /aq/main /aq/work` exited **1**, listing only the two
test files above and `evidence/`. Production code is identical to supplied main.
The supplied test diff was reviewed;
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source diff --check main prepared`
exited **0**.
All three task paths were inspected and contain no merge conflict markers;
there are no unresolved paths.

The fresh baseline checkout was made with
`git -c safe.directory=/aq/git-source clone --no-local /aq/git-source /tmp/01a4-baseline`
and `git -C /tmp/01a4-baseline checkout --detach 4ac1f5f2` (both exit **0**).
Only the route/module hook from `git diff main prepared --
crates/aq-worker/tests/support/recovery_source.rs`, the unchanged regression
file, and the test-only `leave_unpushed_and_uncommitted_work` helper were
overlaid. The helper is an additional `impl WorktreeSlot` block. No original
post-fix tests or production APIs were copied. `cmp` of the regression files
and `git -C /tmp/01a4-baseline diff --check` both exited **0**; the identical
regression file still has SHA-256
`7c0a26f678d95059105b65166c327319e75367853d4ae94d8302897ad8cfd81c`.

### Local revalidation

On baseline `4ac1f5f2586fb47b79a38f7d5bb575a906e352a5`, with
`CARGO_HOME=/tmp/aq-cargo` and `CARGO_TARGET_DIR=/tmp/aq-target-baseline`:

```sh
cargo test --manifest-path /tmp/01a4-baseline/Cargo.toml -p aq-worker --locked --all-features --lib unclaimed_recovery_
```

This exited **101**, with **0 passed, 4 failed** in 3.77 seconds after compilation.
All four fully qualified test names in the behavioral-comparison table above
failed at `recovery_final_message.rs:175:9`, each with
`recovery must post the final message`, `left: 0`, `right: 1`. No compilation or
fixture failure is counted in these four failures.

In `/aq/work`, with `CARGO_TARGET_DIR=/tmp/aq-target`,
`cargo test -p aq-worker --locked --all-features --lib unclaimed` exited **0**:
**9 passed, 0 failed**, including all four `unclaimed_recovery_` regressions,
the two original final-message tests, and three existing no-claim outcome/source
tests. Test execution took 16.67 seconds after the first build.

The supporting checks ran in `/aq/work`; compilation for these uses
`CARGO_HOME=/tmp/aq-cargo` and `CARGO_TARGET_DIR=/tmp/aq-target`:

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-worker --locked --all-features --test native_source` | Exit 0; 8 passed, 0 failed |
| `cargo test -p aq-worker --locked --all-features --test native_materials` | Exit 0; 4 passed, 0 failed |
| `cargo clippy -p aq-worker --locked --all-features --tests -- -D warnings` | Exit 0 |
| `cargo fmt --all -- --check` | Exit 0 |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0; full comparison with supplied main `be2fe3ae`, 105 binaries, limit/ceiling 105 |

The local `native_materials` run includes both tests named in the hosted failure
below. That failure was **not reproduced locally**; the hosted result is still
failed and no fix to material handling or its tests is claimed.

### Required hosted checks

The runner reports that required checks **failed** on retained commit
`976bcf52409776953e02238ad0e6447595fd32b4`, GitHub Actions run
**50892986173**, job **157093869170**:
<https://github.com/aq-platform/aq-worker/actions/runs/50892986173/job/157093869170>.
The failing test names were
`installation_is_exact_durable_private_replay_without_secret_in_receipt`
(`material replay cannot revive expiry`) and
`root_symlinks_boot_mismatch_capacity_and_unknown_staging_refuse`
(missing `.pending` directory), in the `native_materials` binary; cargo exited
**101**. These tests are outside this task's regression coverage and have not
been edited. Their source is byte-identical to supplied main (SHA-256
`1634e0691faa77e78c7241411c9ae101af197c7ce258d85dc4b17a40a5607baf`).

This failed hosted run is not evidence of green CI. Merge/publication of the
test strengthening and required CI passing on the exact delivered revision
remain **pending** for AQ. No new hosted run was requested against an older
published tree, and no result was submitted manually.

## Revalidation after the second hosted failure

The supplied retained task commit is
`b3301f7b8da63ef3c612b94b685ef41913829e70`. AQ cleanly integrated main
`bbf1594d953e47dc7cd784ed95a6b5a20912d6d8` into prepared commit
`9764e53f55288d77c4c9f80d4c66c2b8d0f9fbed` before this attempt.
The following commands both exited **0**:

```sh
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor 364131c962c04ff91bd147f29eaf544a0781fccd main
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared
```

Thus main still contains PR #359 and the supplied task tree includes main.
`diff -qr --exclude=.git /aq/main /aq/work` exited **1**, listing only
`recovery_source.rs`, `recovery_final_message.rs`, and `evidence/`.
Production code matches supplied main. The full task diff was reviewed;
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source diff --check main prepared`
exited **0**, and no conflict markers were found in the three task paths.
No unresolved paths were identified. No commits, pushes, or publication were
performed; AQ must integrate any later main movement before delivery.

Required hosted CI on `b3301f7b8da63ef3c612b94b685ef41913829e70`
**failed**, run **50901699610**, job **157123678027**:
<https://github.com/aq-platform/aq-worker/actions/runs/50901699610/job/157123678027>.
The test
`service::recover_checkout::terminal_retention::tests::service_loop::terminal_retention_service_loop_reuses_the_slot_and_keeps_both_generations`
timed out at `service_loop.rs:345` (`Elapsed(())`); cargo exited **101**.
That test's source is byte-identical to supplied main (`cmp` exited **0**).
It is outside this task's regression coverage and has not been edited.

Current local checks use `CARGO_HOME=/tmp/aq-cargo` and
`CARGO_TARGET_DIR=/tmp/aq-target` in `/aq/work`:

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-worker --locked --all-features --lib unclaimed` | Exit 0; 9 passed, 0 failed; test execution 15.91 s |
| `cargo test -p aq-worker --locked --all-features --test native_source` | Exit 0; 8 passed, 0 failed |
| `cargo test -p aq-worker --locked --all-features --bin aq-worker terminal_retention_service_loop_reuses_the_slot_and_keeps_both_generations` | Exit 0; 1 passed, 0 failed; test execution 2.52 s |
| `cargo clippy -p aq-worker --locked --all-features --tests -- -D warnings` | Exit 0 |
| `cargo fmt --all -- --check` | Exit 0 |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0; full comparison with main `bbf1594d`, 105 binaries, limit/ceiling 105 |

All four strengthened tests listed in the behavioral-comparison table passed
in the nine-test run, along with both original final-message tests. This run
tests supplied main production code with only this task's test additions.
The regression file remains unchanged, SHA-256
`7c0a26f678d95059105b65166c327319e75367853d4ae94d8302897ad8cfd81c`.

The terminal-retention timeout was **not reproduced locally**. This does not
supersede the failed hosted run or claim that its cause was fixed.

### Fresh test-only baseline comparison

A new checkout at `/tmp/01a4-baseline` was created with
`git -c safe.directory=/aq/git-source clone --no-local /aq/git-source /tmp/01a4-baseline`
and `git -C /tmp/01a4-baseline checkout --detach 4ac1f5f2` (both exit **0**).
Its exact revision is `4ac1f5f2586fb47b79a38f7d5bb575a906e352a5`.
The overlay was again limited to the fixture route/module hook, the unchanged
regression file, and an additional test-only `impl WorktreeSlot` containing
`leave_unpushed_and_uncommitted_work`. No production code was copied.
`git -C /tmp/01a4-baseline diff --check` and `cmp` of the regression file
against `/aq/work` both exited **0**. The baseline overlay diff was reviewed.

With `CARGO_HOME=/tmp/aq-cargo` and the separate
`CARGO_TARGET_DIR=/tmp/aq-target-baseline`, this command ran:

```sh
cargo test --manifest-path /tmp/01a4-baseline/Cargo.toml -p aq-worker --locked --all-features --lib unclaimed_recovery_
```

It exited **101**, with **0 passed, 4 failed** (test execution 2.37 s after
compilation). All four names in the behavioral-comparison table failed at
`recovery_final_message.rs:175:9`: `recovery must post the final message`,
`left: 0`, `right: 1`. Thus all four current regressions fail behaviorally on
the baseline and pass with the supplied main production implementation.

The retained test strengthening still requires AQ publication/merge and green
required hosted CI on the exact delivered revision. Run **50901699610** remains
failed; no later green run or delivery SHA is claimed. This attempt changes only
this evidence file; the two retained test source changes are unchanged. The
synthetic recovery and mock-server limitations above still apply.
