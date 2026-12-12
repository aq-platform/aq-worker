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

## Required-check repair and retained-tree revalidation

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
