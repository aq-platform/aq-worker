# Focused checks, Codex CLI 0.180.0

All Rust commands used `CARGO_TARGET_DIR=/tmp/aq-target` and
`RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc`. The sandbox's
`/opt/rust/bin/rustc` is a `/bin/sh` wrapper, and `sh` drops environment names
that are not shell identifiers, so `CARGO_BIN_EXE_aq-worker` never reached
rustc. `native_cli` then fails to compile, on unmodified main
`c6dc09e0` too. The override runs the same rustc 1.96.1 binary directly. CI's
toolchain is unaffected.

| Exact command | Result |
| --- | --- |
| `python3 -B scripts/harness-release-check.py` | codex pinned=0.177.3 latest=0.180.0; pins equal the ticket |
| `cargo test -p aq-harness-catalog --locked --lib` | PASS 3 |
| `cargo test -p aq-worker --locked --no-default-features --no-fail-fast --test runtime_bundle --test native_cli` | runtime_bundle PASS 7; native_cli 33 pass, 2 fail, 2 ignored |
| same with `--features provider_records` | runtime_bundle PASS 7; native_cli 34 pass, 2 fail, 2 ignored |
| `cargo test -p aq-worker --locked --no-default-features --features project_environments,provider_records --test native_cli docker_local_executor` | PASS 11, 2 ignored |
| `cargo test -p aq-node-service --locked --features provider_records --lib harness_bundles` | PASS 15 |
| `cargo test -p aq-node-service --locked --features provider_records --lib template_allowlist` | PASS 5 |
| `cargo test -p aq-protocol --locked --lib` | PASS 9 |
| `cargo test -p aq-observation-engine --locked --test normalizers` | PASS 33 |
| `cargo test -p aq-observation-store --locked --test readers` | PASS 8 |
| `cargo test -p aq-codex-mapper -p aq-harness-catalog --locked --lib` | PASS 19 + 3 |
| `cargo test -p aq-handoff-note --locked --lib` | PASS 46 |
| `cargo test -p aq-admission@0.3.9 --locked --test preparation_refresh` | PASS 14 |
| `cargo test -p aq-admission@0.1.13 --locked` | `control::frozen_six_source_and_publication_bytes_match_the_exact_archived_baseline` FAILS (`src/lib.rs` digest); same failure on unmodified main |
| `python3 -B -m unittest discover -s scripts/tests -p test_harness_tools.py -v` | PASS 10 |
| `python3 -B -m unittest discover -s scripts/tests -p test_package_sandbox.py -v` | PASS 20 |
| `python3 scripts/package-admission.py` then `--check` | aq-admission-0.3.9 `72ece778…`, aq-harness-catalog-0.1.4 `88eb17e0…`; check exit 0 |
| `python3 -B scripts/vendor-harness-catalog.py --output /tmp/aq-server-vendor/aq-harness-catalog-0.1.4` | exit 0; sha256 equals the 0.1.4 release archive |
| `cargo fmt --all -- --check` | exit 0 |
| `python3 scripts/build-budget.py --base-dir /aq/main` | OK, 105 binaries (limit 105), full comparison with `/aq/main` (`c6dc09e0`) |
| `scripts/qualify-codex-observation.py` on the offline 0.180.0 rollout (see session.md) | exit 0; all eight checks true |

The two `native_cli` failures are
`docker_local_executor::native_commands_name_missing_installation_paths` and
`docker_local_executor::opencode_offer_uses_preflighted_native_executor_pins`.
They fail identically on unmodified main. The Claude docker-local host requires
`project_environments` when the agent channel is required, and the
`--no-default-features` commands do not enable that feature. They are not
related to the Codex version.
