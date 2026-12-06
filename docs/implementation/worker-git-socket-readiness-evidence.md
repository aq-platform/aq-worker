# Owned aq-git socket startup readiness — 2026-12-06

Assignment `aeb95925-063c-5a5c-9b89-299c60116c28`, content revision 7.
This verification supersedes the previous attempt's evidence. The runner reports
retained task revision `989e17ed02694b1f5882ac528b95de1737223ee8` with main
`a7356d0529bab0a6763850d287bb9e8a3ef9482b` integrated at startup. This sandbox
has no `.git`; those revision identities are runner-provided. `/aq/main` is the
runner's read-only copy of that main revision.

## Change and deterministic fixtures

The retained `wait_for_service` change waits for the existing path validator to
succeed before constructing the client. It preserves the five-second readiness
deadline, five-ms polling, child-exit detection, startup-error cleanup and all
socket type, effective UID ownership, permission, symlink and private-root
checks. `GitClient::new` still validates again before exchanging capabilities.
Capabilities errors after successful validation fail immediately. Child arguments,
inherited umask and installed worker service settings are unchanged.

The startup tests are included in the existing library test binary. A synchronous
retry callback forces missing path → listener with mode 0755 → mode 0600. The
second retry proves that the invalid socket was sampled without any connection;
only the trusted endpoint receives a capabilities request. Other fixtures test a
permanently invalid socket against the actual five-second deadline, child exit
synchronized with a poll, non-socket files, symlinks and non-private roots.
The foreign-owner branch cannot run here: `/proc/self/uid_map` contains only
`0 1000 1`, so UID 1 is unmapped and chown returns EINVAL. The first startup run
failed (4 passed, 1 failed) because the fixture accepted only EPERM as an
unavailable ownership probe. This attempt also recognizes EINVAL for that probe;
all other chown errors still fail the test. The production ownership validator
is unchanged. The foreign-owner case remains explicitly unverified here.

A checksum-pinned Python child fixture exercises the supervisor's ordinary
arguments, inherited umask, capabilities handshake and drop/reap behavior. This
fixture listens before chmod, matching the listening socket returned by Rust's
`UnixListener::bind`; a trusted fixture path therefore cannot appear before its
listener is ready. This attempt retains the production fix, adjusts only the
ownership fixture's handling of unmapped UIDs, and refreshes verification evidence.

Source identities (`sha256sum crates/aq-worker/src/source.rs crates/aq-worker/tests/source/service_startup.rs`):

- `source.rs`: `24cb0d327b268b1bcca1ddbeef9233bde924b19e0ff96d4ef1cd624cb76e0b29`
- Startup fixtures: `da4698a60b70df123a2bee9f9b2331e63f4940f08bcb93b3867c1515caf772bf`

## Executable pins and focused verification

All commands below run from `/aq/work`, without a timeout. Build artifacts and
downloads remain outside the captured worktree:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
umask 0022
```

The shell initially used 0077; every test command explicitly selects the normal
worker service umask 0022, without changing any service configuration.
`rustc --version` reports 1.96.1; `cargo --version` reports 1.96.1.

```sh
cargo test -p aq-worker --locked --all-features --lib source::service_startup -- --nocapture
# Initial run: FAIL (exit 101), 4 passed, 1 failed: unmapped UID chown returned EINVAL.
# Rerun after fixture correction: PASS, 5 passed, 0 failed; 5.01 s.
# Foreign-owner branch unavailable (EINVAL).
cargo test -p aq-worker --locked --all-features --test source
# PASS: 15 passed, 0 failed, 4 ignored; 1.68 s.
# Also freshly builds /tmp/aq-target/debug/aq-worker from this supplied tree.
```

External aq-git is `/opt/aq/bin/aq-git`, v0.2.0, source revision
`e75f7b4bc36a83ae5001fefa0d5f87618e87ad4a` according to `/opt/aq/pins.json`.
The installed digest matches that pin. This is the available pinned executable,
not deployed revision `4881cfa5` from the incident. The deterministic fixture
explicitly reproduces its bind-before-chmod ordering.

```sh
export AQ_GIT_TEST_BINARY=/opt/aq/bin/aq-git
export AQ_GIT_TEST_SHA256=3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2
export AQ_WORKER_TEST_BINARY=/tmp/aq-target/debug/aq-worker
umask 0022
umask
# 0022
sha256sum "$AQ_GIT_TEST_BINARY" "$AQ_WORKER_TEST_BINARY"
# aq-git:    3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2
# aq-worker: 12bd59ded2523935d8380b952f6a2aae238b06e1b492ae0cfee842057814c7a9
cargo test -p aq-worker --locked --all-features --lib recovery_refusals_preserve_durable_retention_and_pending_result_identity -- --ignored --nocapture
# PASS: explicitly ran the ignored test; 1 passed, 0 failed; 9.15 s.
```

The recovery test starts both disposable Git services under ordinary inherited
settings and preserves durable retention and pending result identity through
recovery refusals. It uses the freshly built worker, not the installed executable.

## Budget check and limitations

```sh
python3 scripts/build-budget.py --base origin/main
# PASS: 105 integration binaries; aq-worker lib 67,970 <= ceiling 70,125.
# Without Git metadata, this command checks ceilings only.
```

The supplied-main comparison reproduces the previous CI failure:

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
# FAIL (exit 1): aq-worker grows from 67,952 to 67,970 lines (+18).
# Integration binaries remain 105.
```

Per the explicit task instruction, `build-budget.toml` was not edited, and no code
was removed or moved merely to lower the line count. The failed ratchet remains
an outstanding required-check limitation; the ceiling-only pass does not clear it.

No deployed `4881cfa5` executable, foreign-owner fixture, complete workspace suite,
or four unrelated ignored source tests were exercised. No production slot or
service was mutated. No commit, push, AQ result submission or task-state operation
was performed.

## Additional checks and review

```sh
cargo test -p aq-node-service --locked --all-features --lib installed_unit_runs_the_worker_with_umask_0022
# PASS: 1 passed, 0 failed; installed unit retains UMask=0022.
cargo fmt -- --check
# PASS (exit 0).
cmp build-budget.toml /aq/main/build-budget.toml
# PASS (exit 0): budget file unchanged.
test ! -d /aq/work/target
# PASS: no build output directory in the captured workspace.
```

```sh
cargo clippy -p aq-worker --locked --all-features --lib --test source -- -D warnings
# PASS (exit 0), no warnings.
```

Reviewed the production source diff against `/aq/main` and both added files in
full (`diff -u` against main or `/dev/null`). `diff -qr /aq/main .` reports only
`source.rs`, the startup fixture module and this evidence file; exit 1 denotes
those expected differences. The production source is unchanged from the retained
task implementation. This attempt changes only ownership fixture portability and
this evidence file. No source was removed or moved to satisfy the budget.
