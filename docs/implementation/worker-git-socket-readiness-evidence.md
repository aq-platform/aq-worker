# Owned aq-git socket startup readiness — 2026-12-06

Assignment `aeb95925-063c-5a5c-9b89-299c60116c28`, content revision 3.
The runner identifies the supplied worker/main source as
`6086bedeff6d5418d468de7bc2f5165b673071bb`; this sandbox has no `.git`, so
that revision is runner-provided rather than independently resolved with Git.

`wait_for_service` now waits for the existing path validator to succeed before
constructing the client. It retains the five-second readiness deadline, five-ms
poll interval, child-exit detection, and startup-error child cleanup. The client
still validates again before its capabilities exchange. Socket type, effective
UID ownership, permission, symlink and private-root checks are unchanged. Child
arguments, inherited umask and installed worker service settings are unchanged.
Capabilities errors after successful path validation still fail immediately;
this change retries path readiness, not protocol refusals.

The unit tests are included in the existing library test binary. A synchronous
retry callback makes initialization deterministic: first the path is missing,
then a listener is bound with mode 0755, then chmod makes it 0600. The second
retry proves the non-private socket was sampled and that no connection reached
it. Only the trusted socket receives a capabilities request. A separate fixture
keeps mode 0755 permanently and exercises the real five-second deadline without
accepting a connection. Other fixtures cover child exit synchronized with a poll,
regular-file and symlink endpoints, non-private roots and foreign socket ownership
(the ownership branch reports unavailable here: UID 0 lacks chown privilege). A checksum-pinned
child fixture verifies the supervisor's ordinary arguments, inherited umask,
capabilities handshake and drop/reap behavior. That fixture uses `/usr/bin/python3`.

External aq-git: `/opt/aq/bin/aq-git`, v0.2.0, source revision
`e75f7b4bc36a83ae5001fefa0d5f87618e87ad4a` according to `/opt/aq/pins.json`.
SHA256 verified with `sha256sum /opt/aq/bin/aq-git`:
`3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2`.
This is the available pinned executable, not the deployed `4881cfa5` named in
the incident. The deterministic fixture explicitly reproduces bind-before-chmod.

All cargo commands use `/tmp/aq-target` and `/tmp/aq-cargo`, outside the captured
worktree, and run without a timeout. Verification explicitly sets umask 0022;
the sandbox shell initially had 0077. No production or real slot was mutated.

The initial startup test run compiled successfully, then failed two of five
fixtures: the fixture's temporary root inherited 0755 under umask 0022, and the
foreign-owner setup attempted an unavailable `chown`. The fixture now explicitly
sets its root to 0700 and reports lack of ownership-changing privilege rather than
failing setup. Three tests (deadline, child exit and supervisor settings) passed
on that first run. The first formatting check reported formatting differences;
`cargo fmt -p aq-worker` applied them.

Budget verification:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
python3 scripts/build-budget.py
# PASS: 105 integration binaries; aq-worker library 67,970 <= 70,125 ceiling.
# No origin/main history exists in this sandbox; this checks ceilings only.
```

A separate comparison using the same budget functions and the runner-supplied
`/aq/main` is below. It fails the shrink-only ratchet: 67,970 vs 67,952 lines
(+18), with the same 70,125 ceiling. Test binary count stays 105. Per the task's
explicit instruction, no code was removed or moved to lower the count, and
`build-budget.toml` was not changed. An initial diagnostic-print variant of this
comparison also raised `KeyError` by looking up the ceiling at the wrong TOML
level; the corrected comparison completed and reported the ratchet failure.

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
print(f'Worker library: {base[1]["aq-worker"]} -> {current[1]["aq-worker"]}')
print(f'Test binaries: {base[0]} -> {current[0]}')
for error in errors:
    print(error)
raise SystemExit(bool(errors))
PY
# FAIL (exit 1): aq-worker library grows by 18 lines versus /aq/main.
```

Focused verification (run from `/aq/work`):

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
umask 0022
cargo test -p aq-worker --locked --all-features --lib source::service_startup -- --nocapture
# Final PASS: 5 passed, 0 failed; 5.01 s. Foreign-owner branch unavailable (EPERM).
cargo test -p aq-worker --locked --all-features --test source
# PASS: 15 passed, 4 opt-in tests ignored; 2.26 s after compilation.
# This integration-test build also freshly built /tmp/aq-target/debug/aq-worker.
cargo fmt -- --check
# Final PASS, exit 0.
```

Fresh worker executable SHA256 from
`sha256sum /opt/aq/bin/aq-git /tmp/aq-target/debug/aq-worker`:
`bf7e3a55d3c0740fad6a2f55342d5b387bc5b2a09572eb7f0273baed34f0d8a0`.
It was built from the runner-provided worker revision above plus this task's
source changes; no installed worker executable was reused for recovery testing.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
export AQ_GIT_TEST_BINARY=/opt/aq/bin/aq-git
export AQ_GIT_TEST_SHA256=3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2
export AQ_WORKER_TEST_BINARY=/tmp/aq-target/debug/aq-worker
umask 0022
sha256sum "$AQ_GIT_TEST_BINARY" "$AQ_WORKER_TEST_BINARY"
# PASS: both digests match the recorded values above.
cargo test -p aq-worker --locked --all-features --lib recovery_refusals_preserve_durable_retention_and_pending_result_identity -- --ignored --nocapture
# PASS: explicitly ran the ignored test; 1 passed, 0 failed, 15.26 s.
```

The recovery test starts both disposable Git services with ordinary inherited
settings and preserves durable retention and pending result identity through the
recovery refusals. No private-umask workaround was used.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
umask 0022
cargo test -p aq-node-service --locked --all-features --lib installed_unit_runs_the_worker_with_umask_0022
# PASS: 1 passed, 0 failed; installed unit retains UMask=0022.
```

Limits: no deployed `4881cfa5` executable was available; the installed pinned
v0.2.0 was used. The foreign-owner negative fixture could not run without chown
privilege, but the existing owner validator is unchanged. Four unrelated opt-in
source tests and the complete workspace suite were not run. No live Docker daemon
or production-service mutation was performed. The supplied-main budget comparison
fails the shrink-only ratchet as documented above; the ceiling-only command passes.
Source diff was reviewed against `/aq/main`; only socket readiness, its tests,
and this evidence record differ. No commit, push or AQ task-state operation ran.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
umask 0022
cargo clippy -p aq-worker --locked --all-features --all-targets -- -D warnings
# PASS (exit 0), no warnings.
test ! -d /aq/work/target
# PASS: no build output directory in the retained worktree.
```
