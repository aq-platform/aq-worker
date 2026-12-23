# PR description: retry stale admission inputs without blaming the harness

A native reserve/collect refusal previously became `LaunchFailure` with
`stage=preparation`, so a healthy node could be marked `node_harness_launch_failing`
when pinned inputs or the capability snapshot changed between offer and preparation.
The worker now recognizes these definite 409 refusals, releases pre-launch resources,
re-publishes its current scoped capability inventory, and polls again. Other
preparation failures keep their previous behavior. Execution history and uncertain
requests retain their existing holds.

`admission_race_limit` in native configuration defaults to 3 and must be positive.
It bounds consecutive races for the same task during an admission polling session,
including replacement offer and attempt IDs. A different task resets the count.
The Nth race produces the typed `AdmissionRaceExhausted` error and a distinct decline.

## Worker/server wire contract

For a retryable admission refusal, return HTTP 409 and a JSON object with
`code` (or `error`) equal to `pinned_phase_execution_inputs_changed` or
`capability_snapshot_changed`. A specific code takes precedence over free text.
For compatibility with existing servers that return generic `Conflict`/`conflict`
or no code, the worker also accepts an exact `reason` (or `message`) of
`pinned phase execution inputs changed` or `capability snapshot changed`.
Other values, substring matches, and other HTTP statuses are not admission races.

The worker uses the existing authenticated `POST /v2/worker/launch-failure`
request shape, with no new field:

```json
{"attempt_id":"<attempt UUID>","stage":"admission_race","error":"admission inputs changed"}
```

This releases the current stale offer before renewed inventory and polling. After
N consecutive races it instead declines with `stage=admission_race_exhausted`;
`error` carries bounded diagnostic text. The supervisor also recognizes this typed
exhaustion independently of `LaunchFailure`. Neither case uses `stage=preparation`.

**Server integration required:** treat `admission_race` and
`admission_race_exhausted` as pre-launch admission declines, release their offered
or preparing claims, and exclude BOTH from harness launch-failure counters and
`node_harness_launch_failing` poll decisions. The endpoint name alone must not
classify a decline as a harness failure. This PR does not modify aq-server.

Regression coverage injects both recognized conflicts at reserve and late collect,
checks release/renewal/re-admission, exercises configured exhaustion, and keeps
unrelated 409 and non-409 errors on the preparation launch-failure path.

## Validation and delivery

Rust checks used `CARGO_HOME=/tmp/aq-cargo` and
`CARGO_TARGET_DIR=/tmp/aq-target`. Commands and completed outcomes:

```sh
cargo test -p aq-worker --locked --all-features --lib admission_race
# 4 passed, including both reserve/collect reasons, exhaustion, unrelated errors,
# and refusal to release an existing execution grant; final rerun passed.
cargo test -p aq-worker --locked --all-features --lib native::runner:: --no-fail-fast
# 123 passed.
cargo test -p aq-worker --locked --all-features --test native_control
# 18 passed.
cargo test -p aq-node-service --locked --all-features --lib
# 168 passed, 1 ignored; includes structural matching, exhaustion delivery and held slots.
cargo clippy -p aq-worker -p aq-node-service --locked --all-features --lib -- -D warnings
# Passed, exit 0.
cargo fmt -- --check
# Passed, exit 0.
python3 scripts/build-budget.py --base-dir /aq/main
# Passed, exit 0: 105 integration test binaries, limit 105; full /aq/main comparison.
python3 -B -m unittest discover -s tools/packaging/tests -p test_prepare_native_inputs.py -v
# 6 passed.
```

Packaging checks used Python 3.12.16 installed under `/tmp`, with pytest 8.3.5
and its dependencies also under `/tmp`:

```sh
export PATH=/tmp/aq-python-runtime/python/bin:$PATH
PYTHONPATH=/tmp/aq-python PYTHONDONTWRITEBYTECODE=1 python3 -m pytest packaging/service/tests/test_install.py packaging/worker/tests/test_worker_ctl.py -q -p no:cacheprovider
# 212 passed, 2 skipped; exit 0.
PYTHONPATH=/tmp/aq-python PYTHONDONTWRITEBYTECODE=1 python3 -m pytest tools/packaging/tests/test_native_runtime.py -q -k 'git_runtime or image_tamper or stripped_env or probe_rejects or pinned_download or aq_git' -p no:cacheprovider
# 32 passed, 1 skipped, 17 deselected; exit 0.
```

The initial installer run on the sandbox's Python 3.11.2 had 7 failures, 205
passes and 2 skips; the same 7 failures reproduced on untouched `/aq/main`.
That Python lacks `tarfile.extractall(filter=...)`. The newer interpreter resolved
all seven without repository changes to packaging.

AQ re-fetched main at `bd75094c7fce4e7c48ed9cd77b633defb809470d` before
handoff; the supplied head is already that revision. The read-only history check
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main head`
succeeded. No merge or conflict resolution is needed, and no conflict markers
remain in changed source. No commits or pushes were made by this worker.

AQ publication, applying this PR description, required hosted CI on the published
head, and the separately routed aq-server accounting change remain pending.
