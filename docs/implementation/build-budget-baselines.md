# Build-budget baseline checks

The invocation audit found the executable budget check in the lint job of
`.github/workflows/check.yml`, with full Git history, and local commands in
`AGENTS.md` and `.aq/PRIME.md`. The workflow now explicitly selects
`--base origin/main` and runs the deterministic Python regression tests first.
The contributor and AQ instructions document both Git and checkout baselines.
No Rust targets, budget thresholds, or socket-readiness code changed.

Evidence from `/aq/work`, 2026-12-06. The runner identifies the read-only,
Git-free `/aq/main` as commit
`2052f6f5c7879e31f047e654eb40e72ec945f199`. This revision identity is supplied
by the runner; the script measures that directory rather than authenticating it.
`CARGO_TARGET_DIR=/tmp/aq-target` was exported for workspace measurement commands.

| Command | Exit | Baseline and observed result |
| --- | --- | --- |
| `python3 -B -m unittest discover -s scripts/tests -p test_build_budget.py -v` | 0 | 10 tests passed; isolated Cargo/Git fixtures under `/tmp/build-budget-test-*`. |
| `python3 scripts/build-budget.py --base-dir /aq/main` | 0 | Full comparison with `/aq/main` at the runner revision above: worker 67,952 / baseline 67,952 lines, ceiling 70,125; integration targets 105 / baseline 105. |
| `python3 scripts/build-budget.py --base refs/aq-observer/missing-baseline` | 1 | Requested ref unavailable; identified it and suggested fetching or supplying the verified checkout. No success result. |
| `python3 scripts/build-budget.py` | 1 | Default `origin/main` unavailable in this Git-free sandbox; identified it and suggested corrective commands. |
| `python3 scripts/build-budget.py --base-dir /tmp/aq-build-budget-missing-input` | 1 | Requested directory missing; identified the directory and required a real baseline. |
| `python3 scripts/build-budget.py --ceilings-only` | 0 | No baseline; explicitly labeled static-only scope. Worker 67,952 / ceiling 70,125, integration targets 105 / ceiling 105. |
| `cmp /aq/main/build-budget.toml build-budget.toml` | 0 | Threshold file unchanged. |

Fixtures run the same source through the default command, CI's explicit
`--base origin/main` with `GITHUB_ACTIONS=true`, an explicit commit ref, and
`--base-dir <verified-base>`. The base directory is copied from the fixture's
committed tree before edits, without `.git`. Git output must identify both ref
and resolved commit; checkout output must identify the actual absolute path.
The tests assert these individual exit codes and measurements:

| Fixture source / base | Full comparison exits (all entry points) | Other checks |
| --- | --- | --- |
| 8 or 7 library lines / base 8; ceiling 12 | 0 | Unchanged and reduced counts pass. |
| 9 library lines / base 8; ceiling 12 | 1 | Explicit ceilings-only exits 0 and labels its limited scope. |
| 2 integration targets / base 1; ceiling 3 | 1 | Ratchet rejects growth below ceiling. |
| 13 library lines, 2 test targets; ceilings raised from 12 to 13 and 3 to 4 | 0 | Existing explicitly approved-increase calculation retained. |
| 14 library lines; raised ceiling 13 | 1 | Raised allowance still enforced. |
| 11 unratcheted library lines; target 10 | 1 | Static library target retained. |
| `autotests = false` with unbuilt `tests/one.rs` | 1 | Also fails ceilings-only. |

Additional assertions cover static ceiling violations (exit 1), missing Git
refs (exit 1), missing budget/manifest files and invalid baseline TOML (exit 1),
and conflicting CLI modes (exit 2). The permission-denied test injects an OS
`PermissionError` because tests run as root: the CLI main function returns 1,
identifies the baseline and unreadable input, and emits no success message.
The Git-free checkout test also verifies that measuring the baseline leaves its
files unchanged.

The live Git-ref workspace comparison could not run because this sandbox has no
`.git`; real Git-ref behavior was exercised by the temporary fixture repos.
GitHub Actions itself and the Rust build/test suite were not run. The changed
logic is Python and uses only offline Cargo metadata, not compilation.
