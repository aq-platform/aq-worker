# Owned aq-git socket startup readiness — 2026-12-06

Assignment `aeb95925-063c-5a5c-9b89-299c60116c28`, content revision 14.
This verification supersedes previous attempts. The runner identifies the retained
checkout as `dcc5f7eeba591578ea591ae3ad8f991df95d0709` and supplies current main
`2052f6f5c7879e31f047e654eb40e72ec945f199` at `/aq/main`. Neither tree has Git
metadata here; these revision identities are runner-provided, not locally verified.
No rebase, commit, push or result-client submission was performed.

## Source change and deterministic fixtures

The retained readiness fix waits for `validate_git_paths` to succeed before
constructing the client. The five-second readiness deadline, five-ms polling,
child-exit detection, startup-error cleanup and all socket type, effective UID
ownership, permission, symlink and private-root checks remain intact.
`GitClient::new` validates again before exchanging capabilities; capabilities
errors after successful validation fail immediately.

This attempt moves the existing `spawn_service` helper, unchanged apart from
public visibility, into `aq-node-git::service`. The worker calls it after its
existing executable pin and root checks. Its arguments, null standard streams,
inherited umask, parent-death signal and parent PID check are unchanged. This
relocation offsets readiness code growth without weakening validation or changing
`build-budget.toml`.

The existing library test binary includes `tests/source/service_startup.rs`.
Its synchronous retry callback forces missing path → bound listener with mode
0755 → mode 0600. The second retry proves the invalid socket was sampled without
connecting; only the trusted endpoint receives a capabilities request. Other
fixtures cover a permanently invalid socket against the actual five-second
deadline, child exit synchronized with a poll, non-socket files, symlinks and
non-private roots. A checksum-pinned Python child verifies ordinary supervisor
arguments, inherited umask, capabilities and drop/reap behavior. It listens before
chmod, matching Rust's `UnixListener::bind` ordering.

The foreign-owner probe reports EINVAL here because UID 1 is unmapped in this
sandbox. This branch was not exercised; the production ownership validator is
unchanged. Other fixture errors still fail the test.

Source identities (`sha256sum`):

- `crates/aq-worker/src/source.rs`: `2a2fe97d9a5ea855e8697533122c2d9efe9241d4cb81a3d1dfc5df43efe598cc`
- `crates/aq-node-git/src/service.rs`: `01459868db4c626e4dfa775954de49e7cc21af83fe3b5d76da2bdc8ed8fb89f1`
- `crates/aq-worker/tests/source/service_startup.rs`: `da4698a60b70df123a2bee9f9b2331e63f4940f08bcb93b3867c1515caf772bf`

## Executable pins and focused checks

All commands ran from `/aq/work`, without timeout, with:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo CARGO_INCREMENTAL=1
umask 0022
find crates protocol vendor -type f \( -name '*.rs' -o -name Cargo.toml \) -exec touch {} +
```

Refreshing local source/manifest timestamps forced a rebuild of this supplied tree
rather than trusting retained artifacts. Downloads and build outputs stay under
`/tmp`. `rustc --version` and `cargo --version` both report 1.96.1.

```sh
cargo test -p aq-worker --locked --all-features --lib source::service_startup -- --nocapture
# PASS, exit 0: 5 passed, 0 failed; 5.01 s after 1m 01s rebuild.
# Foreign-owner probe unavailable (EINVAL).
cargo test -p aq-worker --locked --all-features --test source
# PASS, exit 0: 15 passed, 0 failed, 4 ignored; 1.59 s.
# Also rebuilt /tmp/aq-target/debug/aq-worker from this tree.
export AQ_GIT_TEST_BINARY=/opt/aq/bin/aq-git
export AQ_GIT_TEST_SHA256=3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2
export AQ_WORKER_TEST_BINARY=/tmp/aq-target/debug/aq-worker
umask 0022
umask
# 0022
sha256sum "$AQ_GIT_TEST_BINARY" "$AQ_WORKER_TEST_BINARY"
# aq-git:    3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2
# aq-worker: 1712af7f7e97852f418442d9edbef89688cd62e058f8b174f44433de19438295
stat -c '%y %n' "$AQ_WORKER_TEST_BINARY"
# 2026-12-06 03:24:01.849974196 +0000 /tmp/aq-target/debug/aq-worker
cargo test -p aq-worker --locked --all-features --lib recovery_refusals_preserve_durable_retention_and_pending_result_identity -- --ignored --nocapture
# PASS, exit 0: 1 passed, 0 failed; 10.19 s.
cargo test -p aq-node-service --locked --all-features --lib installed_unit_runs_the_worker_with_umask_0022
# PASS, exit 0: 1 passed, 0 failed.
```

The external aq-git is v0.2.0, revision
`e75f7b4bc36a83ae5001fefa0d5f87618e87ad4a` according to `/opt/aq/pins.json`.
Its digest matches that pin. Deployed incident revision `4881cfa5` is unavailable;
the deterministic fixture reproduces its bind-before-chmod ordering. The ignored
recovery test ran with the freshly built worker and ordinary caller umask, starting
both disposable Git services and verifying retained durable and pending identities.

## Build budget against supplied current main

Before repair: 67,970 aq-worker library lines. After relocation and formatting:
67,938, below current main's 67,952. Integration test binaries remain 105.
The retained source was reconstructed by reversing the helper relocation in memory,
and its SHA256 matched the previous retained source exactly:
`24cb0d327b268b1bcca1ddbeef9233bde924b19e0ff96d4ef1cd624cb76e0b29`.
Counting that reconstructed file with the unchanged other library files confirmed
67,970, a net reduction of 32 lines. No production behavior was removed.

```sh
git rev-parse --verify 'origin/main^{commit}'
# Unavailable, exit 128: not a git repository.
python3 scripts/build-budget.py --base origin/main
# PASS, exit 0, but explicitly reports no origin/main: ceilings only.
```

The ceiling-only result is insufficient. The following command ran the actual
budget script's entire main check, substituting its missing Git-ref loader with
measurements from the runner-supplied main tree. It checks test targets, unbuilt
test files, and library ratchets without changing the script or either tree:

```sh
python3 - <<'PY'
import runpy, sys, tomllib
from pathlib import Path
budget = runpy.run_path('scripts/build-budget.py')
base = Path('/aq/main')
tests, lines, _ = budget['measure'](base)
policy = tomllib.loads((base / 'build-budget.toml').read_text())
def supplied_main(ref):
    assert ref == 'origin/main'
    print('build-budget: using runner-supplied /aq/main (2052f6f5c7879e31f047e654eb40e72ec945f199)')
    return tests, lines, policy
budget['main'].__globals__['base_state'] = supplied_main
sys.argv = ['scripts/build-budget.py', '--base', 'origin/main']
raise SystemExit(budget['main']())
PY
# PASS, exit 0:
# build-budget: using runner-supplied /aq/main (2052f6f5c7879e31f047e654eb40e72ec945f199)
# build-budget: comparing with origin/main
# build-budget: integration test binaries 105 (limit 105, ceiling 105)
# build-budget: aq-worker lib 67938 lines (limit 67952, ceiling 70125, target 40000)
# build-budget: OK
```

## Other validation and review

```sh
cargo fmt -- --check
# PASS, exit 0, after fixing initial wrapping reported by fmt.
cmp protocol/execution-v2.schema.json crates/aq-worker-protocol/fixtures/execution-v2.schema.json
# PASS, exit 0.
cmp protocol/conformance-v2.json crates/aq-worker-protocol/fixtures/conformance-v2.json
# PASS, exit 0.
python3 scripts/package-admission.py --check
# PASS, exit 0: 120 files, SHA256 89cc29b239d849ac968d3a57d86420961062009dc966928d47fd91411132e1d8.
cmp build-budget.toml /aq/main/build-budget.toml
# PASS, exit 0: budget unchanged.
test ! -d /aq/work/target
# PASS, exit 0: no captured build output directory.
```

Full workspace tests and four unrelated ignored source tests were not run.
Production slots and installed service configuration were not mutated.

```sh
cargo clippy -p aq-worker --locked --all-features --lib --test source -- -D warnings
# PASS, exit 0: no warnings; includes the changed aq-node-git dependency.
```

Reviewed the production diffs against `/aq/main`, the relocated helper and this
updated evidence. Verified the relocated function matches the original helper
apart from visibility. `diff -qr /aq/main .` reports only worker `source.rs`, the
retained startup fixture, node-git `lib.rs`/`service.rs`, and this evidence file.
The startup fixture is unchanged from the retained task implementation. Only the
helper relocation, its worker call site, the module export and this evidence were
edited in this attempt.
