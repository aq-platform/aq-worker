# Worker recovery retention evidence — 2026-12-05

Pinned assignment: d85f8350-c479-5b4a-b79f-a2411bc1441e, revision 2.

The added retention scenario imports an actual Git bundle through checksum-pinned
`aq-git`, obtains an execution grant through the native preparation pipeline, and
creates a real result channel containing an unacknowledged submission. It invokes
`service recover-checkout` with a changed enrolled node and, separately, a hold
naming another attempt. Both refuse with their specific ownership error.

Initial reads and each refusal/retry compare the actual active retention handle
and its inspection response, checkout directory identity, clean HEAD and source
bytes, pending submission identity and bytes, absent acknowledgment, and complete
journal bytes/result history. Four unsafe copy-backs reuse one stopped sandbox
fixture and produce zero additional result records. A separate safe pipeline
still admits an offered assignment and records its execution grant. The supervisor
test also makes both healthy slots finish another assignment and run again while
the unsafe slots remain held.

The unrelated `InvalidRequest("not a docker-local sandbox")` regression initially
failed: recovery classified it as `copy_back_refused`. The retained test now passes.
Archive parsing and download-size refusals have a distinct `ArchiveRefused` variant;
generic invalid requests, transport failures and changed-container errors propagate
for retry. A backend test exercises both expanded-tree and wire-size caps and checks
that the sandbox identity and stopped state survive each refusal. Existing staged
source and credential exclusion tests remain unchanged and pass.

Final check environment and exact commands (from `/aq/work`):

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
export AQ_GIT_TEST_BINARY=/opt/aq/bin/aq-git
export AQ_GIT_TEST_SHA256=3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2
export AQ_WORKER_TEST_BINARY=/tmp/aq-target/debug/aq-worker

cargo test -p aq-worker --locked --all-features --test docker_local_backend stopped_archive_limits_are_content_refusals_and_preserve_the_sandbox
# PASS: 1 test; this integration-test build also produced the worker CLI above.
cargo test -p aq-worker --locked --all-features --lib recovery_refusals_preserve_durable_retention_and_pending_result_identity -- --ignored --nocapture
# PASS: 1 test, final run 21.88 s; explicitly ran the opt-in pinned-binary test.
cargo test -p aq-worker --locked --all-features --lib native::runner::recovery::tests
# PASS: 18 tests, including pending submission, staging and credential exclusions.
cargo test -p aq-node-service --locked --all-features --lib restart_holds_unsafe_slots_and_keeps_serving_the_others
# PASS: 1 test, with virtual time rather than a real 600-second sleep.
cargo test -p aq-worker --locked --all-features --bin aq-worker service::recover_checkout::tests
# PASS: 2 tests, preserving original-checkpoint and single-stopped-sandbox restrictions.
cargo fmt -- --check
# PASS.
python3 scripts/build-budget.py
# PASS: 105 test binaries; worker library 67,952 lines; ceilings checked without origin/main.
```

The pre-fix red command was:

```sh
cargo test -p aq-worker --locked --all-features --lib a_refused_copy_back_is_held_and_every_retry_leaves_the_work_untouched
# Expected FAIL (exit 101): unrelated InvalidRequest returned copy_back_refused instead of an error.
```

During fixture development a JSON macro recursion error prevented compilation once.
Initial pinned runs also failed during setup because `/usr/bin/git` was absent,
and then because the child CLI had no XDG state setting or HOME fallback. The fixture
now uses the repository's supported Git selector and private XDG settings; final
commands above pass.

The supplied main tree was compared using the existing budget functions as well:

```sh
python3 - <<'PY'
import runpy, tomllib
from pathlib import Path
m = runpy.run_path('scripts/build-budget.py')
current = m['measure']()
base = m['measure'](Path('/aq/main'))
policy = tomllib.loads(Path('build-budget.toml').read_text())
base_policy = tomllib.loads(Path('/aq/main/build-budget.toml').read_text())
base_state = (base[0], base[1], base_policy)
errors = []
m['check_test_binaries'](current[0], policy['test_binaries']['max'], base_state, errors)
errors.extend(m['check_libraries'](current[1], policy['lib_lines'], '/aq/main', base_state))
assert not errors, errors
print('Filesystem main comparison: PASS')
PY
# PASS: 105 binaries versus 105; 67,952 worker library lines versus 67,971.
```

Shared stopped-sandbox setup is in `tests/support/recovery_archive.rs`, reused by
the existing recovery tests and the new durable-journal scenario. New tests use
existing test executables. No production code was moved, no build budget was edited,
and build/cache output is outside the captured worktree. The source diff was reviewed
against `/aq/main`.

Real slots intentionally quarantined in this session: **none**.
Real slots automatically recovered in this session: **none**.
The supervisor fixture distinguishes held slots 1/2 (`sandbox_absent` and
`copy_back_refused`) from automatically settled slots 3/4 (`Reported` and `Salvaged`).

Limits: no live Docker daemon recovery or production slot mutation was performed.
Sandbox inventories/archives and the coordinator are deterministic doubles; Git
import, checkout, retention, result storage, journal reads and CLI ownership checks
are real. The pinned retention test is opt-in because it requires explicit external
binaries. The complete workspace test suite was not run.

```sh
cargo clippy -p aq-worker -p aq-node-service -p aq-sandbox-archive --locked --all-features --all-targets -- -D warnings
# PASS (exit 0), 3m 26s; no warnings.
```
