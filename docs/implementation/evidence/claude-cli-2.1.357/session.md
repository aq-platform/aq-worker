# Claude Code 2.1.357 qualification

Assignment: `a25ffd20-cffb-5da0-9668-9015636c74fe`.
Worker baseline and AQ-fetched main: `c6dc09e0d0296757ec06e6434a408e6044aeec07`.
Read `AGENTS.md`, `.aq/PRIME.md` and `docs/operations/harness-cli-update.md`.
AQ supplied a managed source tree with no prepared merge or conflict paths;
main, base and head initially matched. No Git commits or pushes were made from
this sandbox; AQ owns delivery. Versions remain provisional until delivery.

## Release and mapper verification

`python3 -B scripts/harness-release-check.py` succeeded on 2026-12-24. The live
feed had advanced to Claude 2.1.358 (also reported newer Codex and OpenCode).
The assignment explicitly pins 2.1.357, so only that release was applied.

Downloaded the exact assignment archive with:

```sh
curl -fL --retry 2 https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.357.tgz -o /tmp/claude-2.1.357/release.tgz
```

Python `hashlib.file_digest` and `tarfile` checks confirmed:

- Archive SHA-256: `d6171f94a00222373b9d7ee93b5c052f1d89776c0b549e55e286626a1c430c56`.
- Member: `package/claude`, a regular file of 326443696 bytes.
- Binary SHA-256: `13a0a73b1ffac5dd027d6ae91715fe2d23f5c64d6a48ddf70b7012f9ece5dc62`.
- The archive contains only the executable, package metadata, LICENSE and README;
  there are no separate Claude companion helper binaries.

`/tmp/claude-2.1.357/claude --version` exited 0 and printed
`2.1.357 (Claude Code)`. `/tmp/claude-2.1.357/claude --help` exited 0;
its output is retained in `help.txt`. Assertions against that output checked
all 12 mapper flags: `-p`/`--print`, `--output-format`, `--verbose`,
`--input-format`, `--model`, `--permission-mode`, `--setting-sources`,
`--settings`, `--strict-mcp-config`, `--no-session-persistence`,
`--disable-slash-commands`, `--effort`. The help includes `stream-json`, `text`,
`acceptEdits`, `bypassPermissions` and effort levels low/medium/high/xhigh/max.
Active fixture versions and live-test defaults now use the catalog; the exact
recipe snapshot was advanced to 2.1.357. Historical rejection fixtures remain
historical. No model, parser, or mapper behavior was changed.

Downloaded the matching existing Codex 0.177.3 platform npm archive to check
that the unchanged shared runtime helper pins still match:

```sh
curl -fL --retry 2 https://registry.npmjs.org/@openai/codex/-/codex-0.177.3-linux-x64.tgz -o /tmp/claude-2.1.357/codex-companions.tgz
```

Streaming SHA-256 and length checks of its
`package/vendor/x86_64-unknown-linux-musl/` members passed:

| Helper | Bytes | SHA-256 |
| --- | ---: | --- |
| `bin/codex-code-mode-host` | 58931736 | `3ce2ec422fe8b673d2ca02e5248c317429c8366bd85fa7f279c89a6d4612412a` |
| `codex-path/rg` | 5220648 | `a60f4ad2206cb0234c077d9789231fd8a0f9895ff2e2dbbb3d2c944dc14b2613` |
| `codex-resources/bwrap` | 492984 | `da9054d94cd60449bc998be430706ccd9d3fb8a1fcde0df86cbf134150e2848a` |

## Publications and server handoff

Catalog package 0.1.4 and sandbox admission 0.3.9 replace 0.1.3 and 0.3.8.
Updated exact dependencies, the lockfile and the worker admission docker-local
table. Profile, recipe and adapter IDs remain version-free, and recipe
versions remain unchanged. Earlier release archives/manifests are retained byte-identically.

`python3 -B scripts/package-admission.py` and its `--check` succeeded:

| Publication | Archive SHA-256 |
| --- | --- |
| `aq-harness-catalog-0.1.4.tar.gz` | `6c7c6641824f84708caa04ef32770af6ff3810740f4e1b50f234ef511c3380a8` |
| `aq-admission-0.3.9.tar.gz` | `72ece77846bf7420309fd07d3be959fa12fdda2d943a4cbd9573abdd5c6ac615` |

`python3 -B scripts/vendor-harness-catalog.py --output /tmp/aq-server-vendor/aq-harness-catalog-0.1.4`
succeeded. Verified every vendor file against its publication member and every
publication member/archive against its manifest hash. Publications under
`protocol/releases/` are the retained transfer artifacts; `/tmp` is disposable.

The aq-server repository is not mounted or authorized in this checkout.
Requested companion integration from the supervisor (message
`e606d2b0-990b-497a-8c2e-c4655b797c64`). Server vendoring, Definitions installation,
and server catalog/routing checks are **not verified here**. In aq-server:

1. Extract the complete catalog 0.1.4 and sandbox admission 0.3.9 publications
   into its vendor tree; update exact dependencies/root patch and lockfile.
2. Refresh adapter and recipe Definitions using `aq-worker ms1-definitions`
   from the delivered worker revision and its deployed feature mode. The image
   recipe digest is `464d2e58fc3f09e07e71d5657ed1530aaeb36d6a83d511ae1f97ffccf5d58d53`;
   the provider-records bundle recipe digest is
   `8a349a9a76011f0b32e4ae6ca985079ac90630efd14621fb0fad89d328d66ccc`.
   Update the server admission Claude docker-local row to the same image
   recipe digest as the worker admission table.
3. Run that repository's catalog and routing checks before release.

## Operator delivery gate

This change qualifies source artifacts; deployment is pending. Follow
`docs/operations/template-rollout.md` and `docs/operations/install-service.md`:

1. Build/publish immutable sandbox/template and matching helper bundles from the
   delivered revision; scan and allowlist their exact digests. A worker-only
   restage keeps the old template and does not upgrade its embedded Claude.
2. Roll out matching server/worker catalog and admission versions together.
   Regenerate native executor configuration and installed Definitions; update
   queued/manual helper paths, install on the selected node and restart service.
3. With provider records, select the catalog bundle and await verified
   installation. Inspect inventory version, digest, runnable and unsupported
   models before routing.
4. Verify a **fresh worker-launched session** on the upgraded node and retain
   sanitized observation/parser evidence. CLI help alone does not verify a
   session, account access, or observation compatibility.
5. Retain the prior immutable server/worker release, sandbox/template and helper
   bundle assets for rollback. Do not remove them during this cutover.

No node, registry, deployment service or provider account was exercised here.
The operator must record the new immutable digests and fresh-session evidence.

## Local checks

Build environment: `export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo CARGO_INCREMENTAL=1 RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc`.
All downloads, compiler output and caches stayed under `/tmp`. The initial
Cargo invocation stopped before compiling because HOME was unset; setting
CARGO_HOME fixed it. An intermediate formatting check caught one wrapped
expression in a fixture; it was corrected and the check passed.

- `python3 -B -m unittest discover -s scripts/tests -p test_harness_tools.py -v`: exit 0, 10 tests passed.
- `python3 -B -m unittest discover -s scripts/tests -p test_package_sandbox.py -v`: exit 0, 20 tests passed, including catalog pin materialization, Claude input checks, checksum/symlink rejection and sandbox contexts.
- `cargo fmt --all -- --check`: exit 0 after fixture changes.
- `python3 -B scripts/package-admission.py --check`: exit 0; both new publications match.
- `python3 -B scripts/build-budget.py --base-dir /aq/main`: exit 0, full comparison against runner main `c6dc09e0d0296757ec06e6434a408e6044aeec07`, baseline `/aq/main`; 105 integration binaries, limit/ceiling 105.
- Checked all 34 prior publication files against `/aq/main`: byte-identical. Other harness catalog entries, Claude metadata, archive member/platform and recipe IDs/versions are unchanged.

The first worker test attempts used the installed `/usr/local/bin/rustc` shell
wrapper and failed compilation: `CARGO_BIN_EXE_aq-worker` was not defined.
Confirmed that `/bin/sh` drops hyphenated environment names with a harmless
probe; Cargo supplies binary paths under exactly such names. Subsequent worker
checks use the SDK compiler directly (same rustc 1.96.1), preserving Cargo's
binary-path variables without any repository workaround.

A real archive installation also passed: invoked the shipping
`packaging/worker/install-harness.py` installer function with pins materialized
by `packaging/sandbox/catalog_pins.py` and the downloaded Claude archive.
`/tmp/claude-2.1.357/installed/claude --version` exited 0 with
`2.1.357 (Claude Code)`. No sandbox image build/deployment is claimed.

The mandatory no-default-features native CLI checks encounter two unrelated
preflight failures: `native_commands_name_missing_installation_paths` and
`opencode_offer_uses_preflighted_native_executor_pins` require a host profile
whose required agent channel now needs `project_environments`. That feature is
disabled in both mandated modes. The failure is `upgrade_required` with
`project_environments=false, channel_environment_try=false`. Confirmed the
preflight implementation in `crates/aq-worker/src/native/launch/claude_docker.rs`
is byte-identical to `/aq/main`; it was not changed to bypass the gate.

An intermediate provider test run overlapped another Cargo invocation that
replaced the binary with the image-mode worker. Its two additional recipe
mismatches are invalid evidence; the worker modes are rerun sequentially after
all other Cargo jobs finish. Final results below supersede that intermediate run.

Final compiled Definitions are retained as `definitions-image.json` and
`definitions-bundle.json`. Both exports succeeded:

```sh
cargo run -p aq-worker --locked --no-default-features --bin aq-worker -- ms1-definitions
cargo run -p aq-worker --locked --no-default-features --features provider_records --bin aq-worker -- ms1-definitions
python3 -B scripts/check-worker-image-recipes.py /tmp/claude-definitions-bundle.json
```

The repository recipe checker exited 0 for all image/bundle recipes and the
Antigravity native recipe. Independently checked the image export's recipe
IDs, versions, body SHA-256 and CLI versions against every catalog image row.
These exports were built in the managed tree without a Git revision stamp;
regenerate/install Definitions from the actual delivered worker revision.

Other Rust checks completed:

- `cargo test -p aq-harness-catalog --locked --lib`: exit 0, 3 passed.
- `cargo test -p aq-node-service --locked --features provider_records --lib harness_bundles`: exit 0, 15 passed (154 filtered).
- `cargo test -p aq-protocol --locked --lib`: exit 0, 9 passed.
- `cargo test -p aq-worker --locked --no-default-features --test sandbox_security claude_docker_local_recipe_bytes_are_pinned`: exit 0, 1 passed (12 filtered).
- `cargo test -p aq-worker --locked --no-default-features --features provider_records --test sandbox_security claude_docker_local_recipe_bytes_are_pinned`: exit 0, 1 passed (12 filtered).
- `cargo clippy -p aq-harness-catalog --locked --lib -- -D warnings`: exit 0.

Test output, without compiler build logs, is retained in `checks.txt`.

Final worker runs were sequential, with no competing Cargo job:

- `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli`: exit 101; native CLI 33 passed, 2 failed, 2 ignored.
- `cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli`: exit 101; native CLI 34 passed, 2 failed, 2 ignored.
- Both failures in each mode are exactly the two preflight feature-gate failures named above. All catalog, recipe/Definitions, parser hash, admission and packaged recipe tests in the native CLI suite passed. The two ignored tests require packaged-worker/rollback assets.
- Cargo stops after the failing native CLI binary, so runtime coverage was run separately: `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle` and `cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle`: both exit 0, 7 passed each.
- `cargo fmt --all -- --check`: exit 0 after the sequential run.

The two feature-gate failures are unresolved and the full worker test criterion
is **not met**. Server vendoring/routing and a fresh deployed worker session
are also not verified; operator delivery remains pending. Hosted CI on the
retained revision must run after AQ publishes it. No hosted check was claimed
against the uncommitted managed tree.

## Final integration and diff review

AQ fetched main again immediately before handoff and reported
`c6dc09e0d0296757ec06e6434a408e6044aeec07`.
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main head`
exited 0; main and task head still match, so no merge or conflict resolution
was needed. No unresolved source paths or additional main sync are known.
Reviewed the source/fixture diff against `/aq/main` and the release manifests;
checked all changed text paths for conflict markers and confirmed prior
releases/other harnesses are preserved. No target directory or downloaded
executable was retained in the source tree. Versions remain provisional.
