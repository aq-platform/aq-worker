# Codex usage attribution candidate

Task: `3b9e7c41-2a6d-4f18-8c05-9d1e4a7b2f63`.

A Codex `turn_context` with a valid model now clears `context_gap`. A context
without a model leaves the gap in place. Unknown `event_msg` subtypes produce no
facts and preserve the model; malformed records and unsupported top-level
records still produce gaps. Usage retains its native cumulative counter basis.

Two tests were added to the existing observation-engine normalizers binary:

- `codex_model_context_recovers_after_malformed_or_unsupported_record` checks
  unattributed usage before recovery and restored attribution after model context.
- `codex_recorded_stream_keeps_models_and_deltas_sum_to_final_totals` uses the
  existing sanitized Codex 0.166.0 recording, injecting unknown auxiliary events
  between records. All four usage facts name `gpt-6.1-sol`. Differences between
  cumulative snapshots equal the recording's last-usage counters and sum to
  115,950 input, 85,760 cache-read, zero cache-write, 1,060 output and 66 reasoning
  tokens. Existing tests and non-Codex golden cases are unchanged.

Codex parser identity artifacts were regenerated with
`cargo run -p aq-observation-engine --locked --example export` (exit 0).

## Source candidate

Identifier:
`aq-worker-0.5.1-codex-usage-candidate-sha256:3480779c33ea622aa7a423d449d89b905be9cec30ed19a667e713b52ea0e972c`

Archive: `protocol/releases/aq-worker-0.5.1-codex-usage-candidate-source.tar.gz`.
Manifest: `protocol/releases/aq-worker-0.5.1-codex-usage-candidate-source.json`.

The 4,093,931-byte archive contains a source snapshot under
`aq-worker-0.5.1-codex-usage-candidate/`, including the workspace manifests, crates,
vendor dependencies, admission and pinned protocols, packaging, scripts, tools,
and the recording included by the Gemini test binary. Each of its 1,884 regular
files has a SHA-256 digest and size in the manifest. Archive and file digests were
verified against the exact workspace bytes. No build outputs or runtime control
files are included. Cargo metadata resolves all 26 workspace members from the
extracted candidate with `--offline --no-deps`.

This sandbox has no Git metadata or candidate-publishing command. This is a
local source candidate for re-vendoring; no commit, push, registry publication,
or aq-server change was performed.

## Validation

All builds use `CARGO_TARGET_DIR=/tmp/aq-target`; subsequent downloads and caches
use `CARGO_HOME=/tmp/aq-cargo`.

- `cargo test -p aq-observation-engine --locked`: 24 tests passed after artifact
  regeneration. The initial run failed on the expected Codex parser-digest drift
  before regeneration.
- `cargo fmt -- --check`: passed after formatting the new tests (the initial
  formatting check reported the new tests' formatting).
- `python3 scripts/build-budget.py`: passed; 105 test binaries and 67,973 worker
  library lines. With no `origin/main`, this checks ceilings only.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`:
  passed (exit 0, 5m 03s).
- `python3 /tmp/aq-verify-worker-candidate.py`: passed; verified the archive SHA-256,
  all 1,884 file digests and byte-for-byte equality with the workspace, rejected
  runtime/build paths, and extracted only validated regular-file paths. The first
  verification/extraction attempt hit this Python version's unsupported
  `TarFile.extractall(filter=...)` argument; the subsequent metadata command then
  failed because extraction had not happened. The corrected verifier and metadata
  command both passed.
- `cargo metadata --manifest-path /tmp/aq-candidate-source/aq-worker-0.5.1-codex-usage-candidate/Cargo.toml --offline --no-deps --format-version 1`:
  passed (26 workspace members; `CARGO_TARGET_DIR=/tmp/aq-candidate-target`).

Cargo reported workspace `export` example output-name collisions. These are
outside this change; no example targets were changed.

- `cargo test --workspace --locked --all-features`: failed (exit 101). The changed
  observation-engine tests passed, including both new regressions. The later
  `aq-worker` binary test target finished with 57 passed, two failed, one ignored:
  - `host_terminal::tests::real_host_shell_survives_detach_resizes_and_ends_only_its_own_socket`:
    `host home absent`; `HOME` is unset in this sandbox.
  - `manual_stream::tests::managed_pane_resizes_only_for_its_current_writable_controller`:
    tmux mouse query returned empty output instead of `on` (`tmux 3.3a` installed).
  These are outside the normalization change. No terminal implementation or test
  was modified. Cargo stopped at this target, so later workspace integration and
  doc tests did not run. Explicitly ignored provider/runtime qualification tests
  were not enabled. The full workspace-test acceptance item remains unmet here.
- Final focused check: `cargo test -p aq-observation-engine --locked --all-features`:
  passed (exit 0; 24 tests, zero failures).

The source and test diffs were reviewed using `diff -u` against pre-edit copies;
Git diff is unavailable because this sandbox has no `.git` metadata.

## CI repair (pull-request `tests` job)

The pull-request run of the required `tests` check failed in the `aq-worker` bin
tests while the push run of the same commit passed. The cause is a race in
`manual_stream::tests::managed_pane_resizes_only_for_its_current_writable_controller`:
it read tmux's `mouse` option as soon as `ready` arrived, but `mouse on` is set
by the separately spawned viewer process. The test now polls that option (up to
5 s). No production code changed. The candidate archive and manifest were re-cut
with the corrected test file (only that member differs from the first cut), so
the identifier above supersedes `46c777e6...`; all 1,884 files were re-verified
against the workspace.
