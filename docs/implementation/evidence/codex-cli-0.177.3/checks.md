# Focused checks

Rust commands used `CARGO_TARGET_DIR=/tmp/aq-target`; Python caches and the
locally installed pytest dependencies stayed under `/tmp`.

| Exact command | Result |
| --- | --- |
| `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli` | PASS: native_cli 28, runtime_bundle 7 |
| `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle` | PASS: 7 after removing the negative probe |
| `cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli` | PASS: native_cli 28, runtime_bundle 7 |
| `python3 /tmp/aq-codex-update/check-version-guard.py` | PASS: temporarily injected a production constant containing the catalog version; `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle codex_version_has_no_independent_source_literal` failed with exit 101 and the expected independent-pin assertion; probe removed in finally |
| `cargo test -p aq-observation-engine --locked --test normalizers` | PASS: 29, including the new real-session fixture |
| `cargo test -p aq-codex-mapper -p aq-harness-catalog --locked --lib` | PASS: 19 mapper tests, 1 catalog test |
| `cargo test -p aq-admission@0.3.3 --locked --test preparation_refresh` | PASS: 14 |
| `cargo test -p aq-node-service --locked --features provider_records --lib template_allowlist` | PASS: 5 |
| `cargo test -p aq-node-service --locked --features provider_records --lib harness_bundles::tests` | PASS: 9 |
| `cargo test -p aq-session-host --locked --lib observed::executable::tests` | PASS: 3, 1 explicitly ignored actual-ELF test (run separately below) |
| `AQ_TEST_NATIVE_CODEX_ELF=/tmp/aq-codex-update/codex-x86_64-unknown-linux-musl AQ_TEST_NATIVE_CODEX_SHA256=09896056e5ecc23fa753f5bc300cdde6bf0226f5d09aa2fe9f3e7271bfc72d5e cargo test -p aq-session-host --locked --lib actual_native_codex_image_is_sealed_and_charged_without_execution -- --ignored` | PASS: 1, using the real verified release ELF |
| `cargo run -p aq-observation-engine --locked --example codex_qualification_replay < /tmp/aq-codex-update/session-home/sessions/2026/12/12/rollout-2026-12-12T06-27-00-01a268ee-f159-71b0-bb8a-df653d916770.jsonl` | PASS: original unsanitized exec rollout parsed; one cumulative Astra usage record, zero gaps |
| `/tmp/aq-target/debug/examples/codex_qualification_replay < /tmp/aq-codex-update/session-home/sessions/2026/12/12/rollout-2026-12-12T06-29-35-01a268f1-536f-76d3-a0e0-66f0407afc40.jsonl` | PASS: original unsanitized TUI rollout parsed; one cumulative Astra usage record, zero gaps |
| `cargo clippy -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli -- -D warnings` | PASS: exit 0 |
| `cargo fmt --all -- --check` | PASS |
| `rustfmt --edition 2024 --check vendor/aq-admission-0.1.12/tests/preparation_refresh.rs` | PASS |
| `python3 scripts/build-budget.py --base-dir /aq/main` | PASS: full comparison at runner main 0342db018a654e005098aaa7bbf5714f969b56f8; baseline printed as checkout /aq/main; 105 test binaries and 65,302 worker library lines, both unchanged; exit 0 |
| `python3 /tmp/aq-codex-update/verify-pins-and-ids.py` | PASS: archive/binary/helper hashes, sizes, versions, required CLI flags, and unchanged profile/recipe IDs against /aq/main |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 -m unittest discover -s scripts/tests -p test_e0_qual_definitions.py` | PASS: 6, 2 skipped |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 -m unittest discover -s tools/qualification/tests -p test_e0_native_inputs.py` | PASS: 7 |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 -m unittest discover -s tools/qualification/tests -p test_codex_docker_probe.py` | PASS: 4 |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 -m unittest discover -s tools/qualification/tests -p test_e0_native_environment.py` | PASS: 4 |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 -m py_compile scripts/qualify-codex-observation.py scripts/e0-qual/definitions.py scripts/observe-e0-native-inputs.py tools/qualification/probe-codex-docker.py tools/qualification/probe-e0-native-environment.py` | PASS |
| `PYTHONPATH=/tmp/aq-python-packages PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 -m pytest -p no:cacheprovider tools/packaging/tests/test_native_runtime.py` | 15 PASS, 2 FAIL: this sandbox's Python 3.11.2 rejects `tarfile.extractall(filter='data')` in the unchanged packaging script; no unrelated fix made |

The initial native-runtime unittest discovery failed because pytest was absent.
Pytest was subsequently installed only under `/tmp`, producing the packaging
results above. An initial Docker-probe unit test expected the former argv; its
expectation was updated for the new receipt-derived version argument, and the
rerun passed. Initial formatting/build-budget checks were corrected; the final
results above pass. An in-flight initial worker build could not resolve the
newly added `syn` test dependency; fresh resolved/locked reruns passed.

`cargo test -p aq-admission@0.1.13 -p aq-admission@0.3.3 --locked --test preparation_refresh`
failed package selection: the vendored 0.1.13 package is excluded from workspace
test targets. The successful worker `native_cli` tests exercise that vendored
policy's current-version acceptance and previous-version rejection. The
protocol package's preparation suite was run separately as listed above.
Vendored admission 0.1.12 was updated as requested but was not independently
built/tested as a standalone package.

Live provider commands, version output, sanitized first rollout records,
notification evidence and the missing full worker/Docker check are recorded in
[session.md](session.md). No Docker image, server vendoring or node deployment
was performed in this workspace.

## Earlier repair attempt (publication approach superseded below)

The retained delivery failed `python3 scripts/package-admission.py --check`
with `publication drift: aq-admission-0.3.3.tar.gz` (exit 1). The admission
source had switched its policy to the catalog constant, but the deterministic
publication still contained the previous policy. Running
`python3 scripts/package-admission.py` regenerated the archive and receipt;
`python3 scripts/package-admission.py --check` then passed (exit 0), with
archive SHA-256 `3b6b48d7af2fc7e64e5fae8aa06a9ca3d99911a196141f34a79dfd0921e92d19`.
The runbook now includes regeneration, the publication drift check, workspace
Clippy and the downstream admission catalog dependency.

Revalidation used `export CARGO_TARGET_DIR=/tmp/aq-target`, kept downloads
under `/tmp/aq-codex-update`, and compared against runner main
`0342db018a654e005098aaa7bbf5714f969b56f8` at `/aq/main`.

| Exact command | Result in this repair attempt |
| --- | --- |
| `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli` | PASS: native_cli 28, runtime_bundle 7; exit 0 |
| `cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli` | PASS: native_cli 28, runtime_bundle 7; exit 0 |
| `python3 /tmp/aq-codex-update/verify-pins-and-ids.py` | PASS: independently downloaded release and npm helper hashes/sizes, version, all five recipe flags, and unchanged catalog/profile/recipe IDs against `/aq/main`; exit 0 |
| `cargo fmt --all -- --check` | PASS; exit 0 |
| `python3 scripts/build-budget.py --base-dir /aq/main` | PASS: full comparison with checkout `/aq/main`, 105 integration test binaries, 65,302 worker library lines; exit 0 |
| `python3 -B -m unittest discover -s scripts/tests -p test_build_budget.py -v` | PASS: 10; exit 0 |
| `python3 -B -m unittest discover -s scripts/tests -p test_ci_push_policy.py -v` | PASS: 12; exit 0 |
| `cmp protocol/execution-v2.schema.json crates/aq-worker-protocol/fixtures/execution-v2.schema.json` | PASS; exit 0 |
| `cmp protocol/conformance-v2.json crates/aq-worker-protocol/fixtures/conformance-v2.json` | PASS; exit 0 |
| `cargo test -p aq-observation-engine --locked --test normalizers` | PASS: 29, including the retained real session fixture; exit 0 |
| `cargo test -p aq-codex-mapper -p aq-harness-catalog --locked --lib` | PASS: mapper 19, catalog 1; exit 0 |
| `cargo test -p aq-admission@0.3.3 --locked --test preparation_refresh` | PASS: 14; exit 0 |
| `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | PASS; exit 0 |
| `cargo check --locked -p aq-worker --bin aq-worker --features project_environments` | PASS; exit 0 |
| `test -s docs/operations/harness-cli-update.md` | PASS; exit 0 |
| `command -v docker` | Exit 1: Docker executable unavailable |
| `test -S /var/run/docker.sock \|\| test -S /run/docker.sock` | Exit 1: neither Docker socket available |

The live session evidence above is retained from the original attempt; this
repair attempt independently checked the release executable but did not run
another provider session. Full worker-to-Docker qualification, server vendoring,
image publication and node rollout remain unperformed here.


## Publication and observation artifact repair (third attempt)

The earlier 0.3.3 regeneration described above was superseded: published
0.3.3 must not change. Both its archive and JSON manifest now match runner main
`0342db018a654e005098aaa7bbf5714f969b56f8` byte-for-byte. The admission crate,
workspace consumers, lockfile and publication script now select **0.3.4**.
The new companion catalog publication is **aq-harness-catalog 0.1.0**.
Admission (including vendored 0.1.12/0.1.13) references the catalog by exact
version only; the consumer root resolves it using `[patch.crates-io]`.
No extracted package manifest needs hand editing.

Reproduced the retained failure with
`cargo test -p aq-observation-engine --locked --test artifacts`: exit 101,
1 passed / 1 failed, `capabilities.json drift`. Regenerated using the crate's
`cargo run -p aq-observation-engine --example export` (exit 0; also refreshed
the lockfile for admission 0.3.4). Only the Codex parser digest and dependent
normalized event hashes changed. Synthetic provenance and qualification claims
remain unchanged. The real fixture and live session evidence were retained;
this attempt did not repeat a provider call.

`python3 scripts/package-admission.py` generated the new admission and catalog
archive/hash manifests. `python3 scripts/package-admission.py --check` passed.
Admission archive SHA-256:
`a6e2379b7ce45c6983748092105b3565f0fc22ac0f0e4a54fc1822ecca2049ae`.
Catalog archive SHA-256:
`9334f41567897b89c75dbe335ab556bd5f439ce32c35de73e4d74e418e12bbe8`.

Standalone proof used this setup from the repository root (Python 3.11):

```sh
python3 - <<'PYSETUP'
from pathlib import Path
import shutil, tarfile
root = Path('/tmp/aq-admission-standalone')
(root / 'vendor').mkdir(parents=True, exist_ok=True)
for name in ['aq-admission-0.3.4', 'aq-harness-catalog-0.1.0']:
    with tarfile.open(f'protocol/releases/{name}.tar.gz') as archive:
        archive.extractall(root / 'vendor')
for name in ['aq-lifecycle-protocol', 'aq-session-protocol']:
    shutil.copytree(Path('crates') / name, root / 'vendor' / name,
                    dirs_exist_ok=True)
(root / 'src').mkdir(exist_ok=True)
(root / 'src/lib.rs').write_text('pub use aq_admission::*;\n')
(root / 'Cargo.toml').write_text('''[package]
name = "admission-standalone-check"
version = "0.0.0"
edition = "2024"
[dependencies]
aq-admission = { path = "vendor/aq-admission-0.3.4", version = "=0.3.4" }
[patch.crates-io]
aq-harness-catalog = { path = "vendor/aq-harness-catalog-0.1.0" }
aq-lifecycle-protocol = { path = "vendor/aq-lifecycle-protocol" }
aq-session-protocol = { path = "vendor/aq-session-protocol" }
''')
PYSETUP
export CARGO_TARGET_DIR=/tmp/aq-standalone-target
cargo check --manifest-path /tmp/aq-admission-standalone/Cargo.toml
```

Result: exit 0, `Finished dev profile` in 55.32s; all AQ crate paths in the
compiler output are below `/tmp/aq-admission-standalone/vendor/`. Lifecycle
and session sources are the already-existing independent protocol crates,
copied unchanged. A second check added unchanged copies of the modified
vendored 0.1.12 and 0.1.13 sources as `aq-admission-old12` and
`aq-admission-old13` exact-version path dependencies to this consumer:

```sh
python3 - <<'PYOLD'
from pathlib import Path
import shutil
root = Path('/tmp/aq-admission-standalone')
for version in ['0.1.12', '0.1.13']:
    name = f'aq-admission-{version}'
    shutil.copytree(Path('vendor') / name, root / 'vendor' / name,
                    dirs_exist_ok=True)
p = root / 'Cargo.toml'
p.write_text(p.read_text().replace('[patch.crates-io]', '''aq-admission-old12 = { package = "aq-admission", path = "vendor/aq-admission-0.1.12", version = "=0.1.12" }
aq-admission-old13 = { package = "aq-admission", path = "vendor/aq-admission-0.1.13", version = "=0.1.13" }
[patch.crates-io]'''))
PYOLD
export CARGO_TARGET_DIR=/tmp/aq-standalone-target
cargo check --manifest-path /tmp/aq-admission-standalone/Cargo.toml
```

Result: exit 0, `Finished dev profile` in 16.74s, including all three
admission versions and the shared catalog in the temporary vendor tree.

The new docker-local image recipe digest is
`78a73f84885dc2831af173eca344c269e8191025055b89c00c3d352d4d19564c`
(previous `453e000ecaa7f18d8c575fe37e03e2bcb875e45e94abcd4b55f789478111bbd9`); the bundle recipe digest is
`eded195b6b01b2120f168a5a8a77ab9e0907f3a8e9135c635fcb476b67f78ee4`.
Profile and recipe IDs stay unchanged. aq-server must re-vendor
`vendor/aq-harness-catalog` and admission **0.3.4**, update root dependency
patches and Definitions, and run its conformance checks. Operators must deploy
a rebuilt sandbox image/template or verified desired bundle, matching worker,
helpers and Definitions, restart the worker and check a new session. No server
vendoring, image publication, node rollout, or worker-to-Docker live session
was performed here; Docker and both conventional sockets are unavailable.

Third-attempt focused and lint results (`CARGO_TARGET_DIR=/tmp/aq-target`):

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli` | exit 0; 28 passed / 0 ignored, 7 passed / 0 ignored |
| `cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli` | exit 0; 28 passed / 0 ignored, 7 passed / 0 ignored |
| `cargo test -p aq-observation-engine --locked --test normalizers --test artifacts` | exit 0; 2 passed / 0 ignored, 29 passed / 0 ignored |
| `cargo test -p aq-codex-mapper -p aq-harness-catalog --locked --lib` | exit 0; 19 passed / 0 ignored, 1 passed / 0 ignored |
| `cargo test -p aq-admission@0.3.4 --locked --test preparation_refresh` | exit 0; 14 passed / 0 ignored |
| `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | exit 0 |
| `cargo check --locked -p aq-worker --bin aq-worker --features project_environments` | exit 0 |
| `python3 /tmp/aq-codex-update/verify-pins-and-ids.py` | Exit 0: exact assigned release URL/pins, independently downloaded archive and executable hashes, length, version, required flags, unchanged catalog and mapper IDs vs `/aq/main` |
| `python3 -B -m unittest discover -s scripts/tests -p test_build_budget.py -v` | Exit 0: 10 passed |
| `python3 -B -m unittest discover -s scripts/tests -p test_ci_push_policy.py -v` | Exit 0: 12 passed |
| `cmp protocol/releases/aq-admission-0.3.3.json /aq/main/protocol/releases/aq-admission-0.3.3.json` | Exit 0: byte-identical |
| `cmp protocol/releases/aq-admission-0.3.3.tar.gz /aq/main/protocol/releases/aq-admission-0.3.3.tar.gz` | Exit 0: byte-identical |
| `cmp protocol/execution-v2.schema.json crates/aq-worker-protocol/fixtures/execution-v2.schema.json` | Exit 0 |
| `cmp protocol/conformance-v2.json crates/aq-worker-protocol/fixtures/conformance-v2.json` | Exit 0 |
| `cargo fmt --all -- --check` | Exit 0 |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0: full comparison at runner main 0342db018a654e005098aaa7bbf5714f969b56f8, baseline checkout `/aq/main`, 105/105 binaries, 65,302/65,302 worker lib lines |
| `cargo test --workspace --locked --all-features` | Exit 101: all reached observation tests passed; later worker binary host-terminal test failed with `host home absent` because this sandbox omits HOME |
| `env HOME=/root cargo test -p aq-worker --locked --all-features --bin aq-worker host_terminal::tests::real_host_shell_survives_detach_resizes_and_ends_only_its_own_socket` | Exit 0: 1 passed, with the existing account's configured home (not a source change) |
| `env HOME=/root cargo test --workspace --locked --all-features` | Exit 101: host-terminal test now passes; later `docker_local_backend::refuses_socket_not_owned_by_current_user` cannot find a required root-owned system socket (94 passed, 1 failed, 5 ignored in that binary) |
| `command -v docker` | Exit 1: no Docker executable |
| `test -S /var/run/docker.sock \|\| test -S /run/docker.sock` | Exit 1: neither Docker socket exists |
| `test -s docs/operations/harness-cli-update.md` | Exit 0 |

The full-suite retry used `/root`, the existing account's configured home from
`pwd.getpwuid(os.getuid()).pw_dir`, solely to restore its normal HOME setting.
The remaining failure probes `/run/dbus/system_bus_socket`,
`/run/systemd/private`, `/run/systemd/notify` and `/run/udev/control`; none of
the required root-owned sockets exists in this isolated sandbox. No source or
system socket was changed for these unrelated environment requirements.
The full workspace suite therefore did **not** pass, and binaries after its
Docker admission failure were not reached by that invocation. All focused
Codex checks above completed successfully. No further broad rerun was made.

Reviewed the source and generated artifact diffs against saved pre-edit copies,
and checked restored publication bytes against `/aq/main`; this supplied tree
has no `.git` directory. Build output stayed under `/tmp`, and no commit or
push was performed. Full worker-to-Docker qualification remains unavailable;
original direct Astra and worker-argument replay evidence is retained in
`session.md`, not represented as a full worker launch.

Integration-test Python bytecode caches were moved from
`packaging/sandbox/__pycache__` to `/tmp/aq-sandbox-pycache` before handoff.


## CI prerequisite failure investigation (fourth attempt)

The retained tree starts from task commit
`4ce98f3d75addc03477803c89b33d8d904744b80`, with the runner's clean integration
of main `0342db018a654e005098aaa7bbf5714f969b56f8`. The supplied workspace has
no Git metadata. Source diffs were read against the verified `/aq/main` tree;
no further production source correction was indicated by the latest CI failure.

Fetched the failing job's public HTML with:

```sh
curl -fsSL https://github.com/aq-platform/aq-worker/actions/runs/48947789132/job/150547682126 -o /tmp/aq-ci-job.html
```

Exit 0. The job's annotation identifies **step 5**,
`sudo apt-get update && sudo apt-get install -y tmux`, as the failing command
(exit **100**, 2026-12-12 07:36:36–07:36:46 UTC). Step 6 (Docker pull) and
step 7 (`cargo test --workspace --locked --all-features`) both have conclusion
`skipped`. Thus this particular failed delivery did not execute Rust tests.
The individual step-log endpoint returned HTTP 404 (curl exit 22), and the
page requires sign-in for full logs; the underlying apt error was not available.
No workflow or unrelated package-installation changes were made.

Independently downloaded and extracted the release again with the commands
in `session.md`. `sha256sum` confirmed archive
`bd983f2a0525cef736287e86eccc741b51867252eea891ecc2967ad6c83e191a` and executable
`09896056e5ecc23fa753f5bc300cdde6bf0226f5d09aa2fe9f3e7271bfc72d5e`;
`stat -c %s` returned `300445368`; the executable's `--version` returned
`codex-cli 0.177.3`. Each command exited 0.

Recreated `/tmp/aq-codex-update/verify-pins-and-ids.py` as a local verification
helper. It checks the exact assigned catalog URL/member/hashes/size, the downloaded
bytes, all five flags in `--help`, unchanged harness adapter/profile and recipe
IDs/versions against `/aq/main`, both mapper artifact IDs, and immutable admission
0.3.3 publication bytes. The corrected helper exited 0. Its first invocation
encountered a KeyError because the interactive artifact uses `profile` instead
of `recipe`; it was corrected to compare both optional fields before rerunning.
This helper does not reverify the separate npm helper download; that evidence
remains from the earlier attempts above.

No new provider call was made. The original real Astra rollout, sanitized
fixture and direct/worker-argv evidence in `session.md` remain unchanged.
`command -v docker` and `test -S /var/run/docker.sock || test -S /run/docker.sock`
each exited 1. Full worker-to-Docker qualification remains unavailable; no
substitute model would resolve the missing Docker launch path.


Fourth-attempt verification used `export CARGO_TARGET_DIR=/tmp/aq-target`.
Subsequent Python subprocess caches used `PYTHONPYCACHEPREFIX=/tmp/aq-pycache`.

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli` | Exit 0: native_cli 28 passed; runtime_bundle 7 passed, including the version-literal guard |
| `cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli` | Exit 0: native_cli 28 passed; runtime_bundle 7 passed |
| `cargo test -p aq-observation-engine --locked --test normalizers --test artifacts` | Exit 0: normalizers 29 passed; artifacts 2 passed |
| `cargo test -p aq-codex-mapper -p aq-harness-catalog --locked --lib` | Exit 0: mapper 19 passed; catalog 1 passed |
| `cargo test -p aq-admission@0.3.4 --locked --test preparation_refresh` | Exit 0: 14 passed |
| `python3 scripts/package-admission.py --check` | Exit 0: admission 0.3.4 and catalog 0.1.0 match their deterministic publications |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0: full comparison; printed baseline checkout `/aq/main`, runner main 0342db018a654e005098aaa7bbf5714f969b56f8; 105/105 test binaries and 65,302/65,302 worker library lines |
| `cargo fmt --all -- --check` | Exit 0 |
| `test -s docs/operations/harness-cli-update.md` | Exit 0; reviewed the steps against the retained change |
| `env HOME=/root cargo test --workspace --locked --all-features` | Exit 101: worker binary tests had 105 passed, 1 failed, 2 ignored; failure described below; later test binaries were not reached |
| `cmp crates/aq-worker/src/bin/aq-worker/service/recover_receipts/tests.rs /aq/main/crates/aq-worker/src/bin/aq-worker/service/recover_receipts/tests.rs` | Exit 0: failing test source is unchanged against main |

The full-suite failure was
`service::recover_receipts::tests::archive_scan_fails_closed_for_missing_ambiguous_corrupt_and_changed_history`,
at `crates/aq-worker/src/bin/aq-worker/service/recover_receipts/tests.rs:479`:
`Result::unwrap()` received `Err(history_unavailable)`. This differs from the
third attempt's missing system-socket failure: this invocation stopped earlier,
in the worker binary tests. All reached observation artifact and normalizer
tests passed. No recovery/history source was edited for this CLI task.


Final checks in this attempt:

| Exact command | Outcome |
| --- | --- |
| `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | Exit 0 |
| `env HOME=/root cargo test -p aq-worker --locked --all-features --bin aq-worker service::recover_receipts::tests::archive_scan_fails_closed_for_missing_ambiguous_corrupt_and_changed_history` | Exit 0: 1 passed, 107 filtered out |

The archive-history test passes when run alone; the cause of its failure in
the full suite was not determined. The full suite remains a failed check;
no broad retry or unrelated source fix was made. CI must still rerun its
required checks after its failed apt prerequisite.

This attempt changes only this evidence document. The retained production
change centralizes the accepted Codex version in the catalog, updates image
and helper pins and recipe digests, extends the rollout parser and real-session
fixture, and supplies immutable admission 0.3.4/catalog publications and the
update runbook. Reviewed the retained source diff against `/aq/main` and this
evidence diff against its pre-edit copy. Build output and downloads stayed
outside the worktree; no commit or push was performed.

The downstream actions remain: aq-server must re-vendor
`vendor/aq-harness-catalog` and admission 0.3.4 and refresh Definitions. Operators
must deploy matching worker, Definitions, image/template and helper bundle,
restart the node worker, and verify a fresh worker-launched Astra session.
No server vendoring, image publication, node rollout or full worker-to-Docker
qualification was performed in this sandbox.

The focused runtime tests created `packaging/sandbox/__pycache__`; it was
moved to `/tmp/aq-fourth-attempt-sandbox-pycache` before handoff. The final
worktree contains no target, Python bytecode-cache or pytest-cache directories.
