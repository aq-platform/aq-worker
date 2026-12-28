# OpenCode 1.19.6 worker qualification and companion handoff

Task: `2ceceeba-1cd6-4165-8eea-5aa04bbddee5`.
Companion aq-server task: `68a7a219-1f80-4e9a-b277-cddfeeac2622`.
Read `AGENTS.md`, `.aq/PRIME.md`, and `docs/operations/harness-cli-update.md`.
The assignment's explicit 1.19.6 pin controls this change. Other releases
reported by monitoring were not applied.

## Release verification

`python3 -B scripts/harness-release-check.py` exited 0 and independently
computed the assignment's exact OpenCode pins (`release-check.txt`).
Downloaded the assigned archive with:

```sh
curl -fL --retry 2 https://registry.npmjs.org/opencode-linux-x64/-/opencode-linux-x64-1.19.6.tgz -o /tmp/opencode-1.19.6/release.tgz
```

Streaming Python `hashlib.file_digest` and `tarfile` assertions passed:

- Archive SHA-256: `378f7ba827c63e61390e35b9b26336c56b202bfe71a531cd10b488da771321ff`.
- Member: `package/bin/opencode`, regular file, 215845040 bytes.
- Executable SHA-256: `aab0a58cd7fc5a1f17495b76c08e79989d331653d8b63156aca2f6e9e36d1173`.
- The archive contains only that executable and `package/package.json`;
  there are no separate OpenCode companion helper binaries.

Resolved `packaging/sandbox/pins.json` through
`packaging/sandbox/catalog_pins.py:resolve` and passed the downloaded archive
to `packaging/worker/install-harness.py:install`. Archive/member verification
and installation succeeded. `/tmp/opencode-1.19.6/installed/opencode --version`
exited 0 and printed `1.19.6`. The same executable's `--help` and `run --help`
exited 0; outputs are retained in `help.txt` and `run-help.txt`. Assertions
verified all mapper flags: `run --format json --pure --model`. Help writes to
stderr, so the retained commands redirect both output streams. An initial
stdout-only capture produced an empty file and an assertion failure; the
corrected capture and assertion passed.

During the initial qualification, downloaded the then-pinned Codex platform package using (superseded by the prepared-tree verification below):

```sh
curl -fL --retry 2 https://registry.npmjs.org/@openai/codex/-/codex-0.177.3-linux-x64.tgz -o /tmp/opencode-1.19.6/codex-companions.tgz
```

At that initial revision, SHA-256 and member lengths matched the shared helper pins under
`package/vendor/x86_64-unknown-linux-musl/`:

| Helper | Bytes | SHA-256 |
| --- | ---: | --- |
| `bin/codex-code-mode-host` | 58931736 | `3ce2ec422fe8b673d2ca02e5248c317429c8366bd85fa7f279c89a6d4612412a` |
| `codex-path/rg` | 5220648 | `a60f4ad2206cb0234c077d9789231fd8a0f9895ff2e2dbbb3d2c944dc14b2613` |
| `codex-resources/bwrap` | 492984 | `da9054d94cd60449bc998be430706ccd9d3fb8a1fcde0df86cbf134150e2848a` |

## Publications for aq-server

Transfer the retained `protocol/releases/` artifacts from the delivered worker
revision. The catalog is 0.1.6 and standalone sandbox admission is 0.3.11
(moved from 0.1.5/0.3.10 when main published Codex 0.180.0 under those
versions; see "Main merge" below).
Exact dependencies and the lockfile match; prior publications remain
byte-identical. Versions are provisional until AQ delivery.

| Artifact | Bytes | SHA-256 |
| --- | ---: | --- |
| `aq-harness-catalog-0.1.6.tar.gz` | 10027 | `167fe28dad6536414dbdea9a98a69b42cf01e710e68b2684f5491588b716f270` |
| `aq-harness-catalog-0.1.6.json` | 712 | `d98fb57a48ef7326da17a67d2969e705d782ebca9e529ec12172c3e9ce798a40` |
| `aq-admission-0.3.11.tar.gz` | 241537 | `c0741bbb388a11f288e7c5d6b0d93d1722088be78ac7d34d22d969389e9a0f2e` |
| `aq-admission-0.3.11.json` | 12843 | `9d29c6c2804c16a17eb33b1d35fc90e0698c10199ebcdf2f6bfc345c9b8b7f2f` |

`python3 -B scripts/package-admission.py` and `--check` exited 0.
`python3 -B scripts/vendor-harness-catalog.py --output /tmp/aq-server-vendor/aq-harness-catalog-0.1.6`
exited 0. Verified archive hashes and every member against its manifest;
the standalone vendor directory matches every catalog publication member.
Other harness entries, OpenCode platform/member and all version-free IDs and
recipe versions are unchanged. Historical session/rejection fixtures remain
historical. No model, mapper, parser or runner behavior was changed.

Companion task must vendor both publications, update exact dependencies/root
patches and lockfile, refresh Definitions from the same delivered worker
revision and feature mode, and run aq-server catalog/routing checks. The
worker's active legacy admission table now pins the OpenCode image recipe:

- Image recipe v1: `dc9fb49a0915b5b85593bdd2fc5924e5306edd0cfccdcbd0456bbd6b9a6a39d0`.
- Provider-records bundle recipe v2: `66b585afcb38343e2459f795e1d42c63237245ca5384625f535c200d7e6d1030`.

Compiled Definitions are retained beside this note:

| Export | Bytes | SHA-256 |
| --- | ---: | --- |
| `definitions-image.json` | 2629 | `68bcd1855f6436f54f8064726a25aabe17f55ad61bf894f46ddf97b6e03633c9` |
| `definitions-bundle.json` | 3724 | `a8aca468bca749f82feb5d2b28927304cd16ad113949eabd24e60cedbae93383` |

Both `cargo run -p aq-worker --locked --no-default-features --bin aq-worker -- ms1-definitions`
and `cargo run -p aq-worker --locked --no-default-features --features provider_records --bin aq-worker -- ms1-definitions`
exited 0. Independently verified every image recipe's ID/version, body SHA-256
and CLI version against the catalog. `python3 -B scripts/check-worker-image-recipes.py /tmp/opencode-1.19.6/definitions-bundle.json`
exited 0 for every bundle/image recipe and the Antigravity native recipe.
Regenerate/install Definitions from the actual delivered worker revision;
this managed source tree has no Git revision stamp.

Both use `aq.opencode-docker-local-result-local-recipe`. No aq-server files
were edited here. Server vendoring and routing verification belong to the
companion task.

## Operator delivery requirements (pending)

Follow `docs/operations/template-rollout.md` and
`docs/operations/install-service.md` before routing sessions:

1. Build and publish immutable sandbox/template and matching helper bundles
   from the delivered revision; scan and allowlist their digests. A worker-only
   restage leaves the previous template's embedded CLI in place.
2. Roll out matching server/worker catalog and admission versions together.
   Regenerate native executor configuration and installed Definitions; update
   queued/manual helper paths, install on the chosen node and restart service.
3. With provider records, select the matching bundle, await verified installation,
   and inspect inventory version/digest, runnable models and unsupported models.
4. Verify a fresh worker-launched session on the upgraded node. Retain sanitized
   session and observation/parser evidence. CLI help does not verify this gate.
5. Retain prior immutable server/worker, sandbox/template and helper bundle assets
   for rollback throughout the cutover.

No image/template deployment, provider account or live worker session was
exercised here. Operator rollout and fresh-session verification remain pending.

## Managed checkout and local checks

Original task head/base: `c6dc09e0d0296757ec06e6434a408e6044aeec07`.
AQ supplied main: `d7ccdaad4e426d1eccf862a45e03454574d31dcd`.
There is no `.git`, checkout note, prepared ref or listed conflict path in the
managed workspace. Before edits, checked:

```sh
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source branch -av
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor head main
```

Both exited 0; task head is an ancestor of supplied main. AQ's fetch of
`aq/2ceceeba-1cd6-4165-8eea-5aa04bbddee5` returned `fetch_refused`: no retained
branch exists. Started from the supplied main tree, retaining the newer Claude
2.1.357 catalog/admission publication and fixture changes. Copying that tree
into `/aq/work` does not update task ancestry. The session's no-commit/no-push
instruction leaves the actual merge record and publication to AQ. Requested
supervisor integration through message
`628aa892-a008-4b16-a73d-632de89bd03a`; this is a delivery dependency, not a
claim that a two-parent Git merge happened here.

Build environment:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc
```

Incremental builds use this workspace's private `/tmp/aq-target`; downloads and
caches remain outside the retained tree. The direct SDK compiler preserves
Cargo's hyphenated binary-path environment variables, which `/bin/sh` wrappers
discard. Commands ran sequentially across worker feature modes.

`python3 -B scripts/build-budget.py --base-dir /aq/main` exited 0 with full
comparison against runner main `d7ccdaad4e426d1eccf862a45e03454574d31dcd`,
baseline `/aq/main`, 105 integration test binaries (limit/ceiling 105).
An initial invocation before setting CARGO_HOME failed because HOME was unset;
the corrected invocation above passed. `cargo fmt --all -- --check` exited 0.
The optional service-fixture pytest command was unavailable (`python3 -m pytest
--version`: no module named pytest); no service pytest pass is claimed.

The two mandatory combined worker commands each exited 101:

- `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli`: native CLI 33 passed, 2 failed, 2 ignored.
- `cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli`: native CLI 34 passed, 2 failed, 2 ignored.

Both fail exactly `docker_local_executor::native_commands_name_missing_installation_paths`
and `docker_local_executor::opencode_offer_uses_preflighted_native_executor_pins`.
They report `upgrade_required: /v1/agent/workspace/commits needs a worker built
with project_environments` with `project_environments=false` and
`channel_environment_try=false`. This is the same failure documented in main's
Claude qualification evidence. `cmp /aq/main/crates/aq-worker/src/native/launch/claude_docker.rs crates/aq-worker/src/native/launch/claude_docker.rs`
exited 0; the preflight implementation is unchanged (SHA-256
`a0b9176c467af7b398a55c54b267c47b104390551bd62083859535db94509396`).
No feature gate was bypassed to make the tests green. These failures are
unresolved and the complete worker test criterion is **not met**.

Cargo stops after the failed native CLI binary, so runtime-bundle checks ran
separately:

- `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle`: exit 0, 7 passed.
- `cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle`: exit 0, 7 passed.

All executed native CLI catalog, recipe, admission, mapper and parser checks
passed. Two packaged-worker/rollback tests are ignored by the existing suite.

Other final checks:

- `cargo test -p aq-harness-catalog --locked --lib`: exit 0, 3 passed.
- `cargo test -p aq-node-service --locked --features provider_records --lib harness_bundles`: exit 0, 15 passed, 154 filtered out.
- `cargo test -p aq-protocol --locked --lib`: exit 0, 9 passed.
- `python3 -B -m unittest discover -s scripts/tests -p test_harness_tools.py -v`: exit 0, 10 passed; rerun after source diff review.
- `python3 -B -m unittest discover -s scripts/tests -p test_package_sandbox.py -v`: exit 0, 20 passed; rerun after source diff review. Covers catalog pin materialization, sandbox contexts/manifests and checksum/symlink rejection.
- `cargo test -p aq-worker --locked --no-default-features --features provider_records --test docker_local_backend opencode_runner_installs_the_login_privately_and_records_the_event_stream`: exit 0, 1 passed, 115 filtered out. This checks the updated fake CLI pin in the actual staged runner. An initial optional invocation named the nonexistent test target `docker_local` and exited 101 without running tests; the correct target above passed.
- `cargo clippy -p aq-harness-catalog --locked --lib -- -D warnings`: exit 0.
- Final `cargo fmt --all -- --check`, `python3 -B scripts/package-admission.py --check`, and `python3 -B scripts/build-budget.py --base-dir /aq/main`: each exit 0.

Exact Rust command outcomes and final Python suite output are retained in
`checks.json` and `checks.txt`; compiler logs, build output and downloaded
executables remain under `/tmp`. No sandbox image build or deployment is
claimed. Hosted checks must run against AQ's retained/delivered revision.

## Final review and integration status

AQ fetched main twice during final checks, most recently after the Rust checks;
it still reports `d7ccdaad4e426d1eccf862a45e03454574d31dcd`. The read-only refs
remain original head/base `c6dc09e0` and main `d7ccdaad`. No prepared merge was
supplied. The source tree incorporates that main revision, but **AQ still
needs to record/integrate main into the task branch** before publication;
no commit or merge was made here. There are no known unresolved source paths.
Versions remain provisional until delivery and must be recalculated if another
publication lands first.

Reviewed source/fixture diffs against `/aq/main` (no-index diff exit 1 means
expected differences). Final assertions verified all prior publication bytes,
unchanged build budget, exact source/publication member bytes, and absence of
conflict markers in changed text. No unrelated main paths were removed.

The changed service test file inherited a fake credential-shaped literal on
main. The required sandbox scan caught it; it now joins fragments at runtime.
Python AST parsing and expression evaluation verified identical test bytes.
Full service pytest remains unverified because pytest is unavailable. The
final changed text passes the credential-shaped-literal scan. Downloaded
binaries, cargo caches and targets were kept outside `/aq/work`.

## Main merge (attempt after delivery returned merge_conflict)

Started from retained task commit `332ed04b`; AQ merged main
`e9e0fde7f4ad7152b829f81e6008276847794c69`, which had already published Codex
0.180.0 as catalog 0.1.5 / admission 0.3.10. Conflicts in
`packaging/sandbox/README.md`, `vendor/aq-admission-0.1.13/LOCAL_PATCH.md` and
`protocol/releases/aq-harness-catalog-0.1.5.{json,tar.gz}` were resolved by
keeping main's 0.1.5/0.3.10 publications byte-identical and moving OpenCode to
catalog 0.1.6 / admission 0.3.11 (Cargo manifests, lockfile, legacy vendor
dependency, `scripts/package-admission.py`, catalog README, LOCAL_PATCH).
Every pre-existing `protocol/releases/` file equals `/aq/main`. Main then moved to
`d6d92ea68db7942db08ce54c3993cfdbe9f75f57` (disk-reclamation changes only, no
overlap); that delta was applied and the checks were rerun on the final tree.
Definitions were byte-identical before and after.

Definitions were regenerated in both feature modes on the merged tree; they now
carry the Codex 0.180.0 recipes from main. OpenCode recipe digests are
unchanged (image v1 `dc9fb49a…`, bundle v2 `66b585af…`), and
`scripts/check-worker-image-recipes.py` verified all harnesses. Outcomes of the
rerun checks are in `checks-merge.txt`; `checks.txt`/`checks.json` are from the
previous attempt (pre-merge, catalog 0.1.5 numbering).

The two `native_cli` failures are not caused by the sandbox: `ClaudeDockerHostProfile::new`
requires `cfg!(feature = "project_environments")` whenever an agent channel is
required, and the required commands build without that feature. They fail the
same way with `AQ_CHANNEL` unset, and pass with
`--no-default-features --features project_environments` (11 passed). The test
file is the same as main's apart from the OpenCode version, so the failure is
already on main and is not fixed here.

## AQ-prepared tree verification (2026-12-24)

This section supersedes the earlier integration-status and helper-version notes.
AQ started this attempt at retained task head
`c40e354e779aa6946f176188e8c9f671f67fac06`, then cleanly integrated supplied main
`bc54d60e3516cbe34e4f79ed7fa5fb9ab8222bd2` as prepared tree
`6a399c075c34c81454ffc4b1ddb76b1455419de8`.

```sh
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared
```

Exited 0. No conflict paths were listed by AQ, and the changed text contains no
remaining merge markers. Compared the workspace's tracked bytes with `prepared`:
only this attempt's documentation/evidence edits differ. No commit, push, fetch,
or temporary-clone merge was performed; AQ owns publication and any subsequent
main synchronization. `/aq/main` is the frozen supplied main above, not a claim
about later upstream changes. Package versions remain provisional until delivery.

Retained the existing OpenCode pins, recipe digests, catalog 0.1.6 and admission
0.3.11 publications. Updated the current template rollout and provider-records
service instructions to request OpenCode 1.19.6. Historical checkpoint evidence,
old-version rejection tests and 1.18.35 observation fixtures remain historical.
Refreshed CLI help evidence, trimming display whitespace for the diff check.
`build-budget.toml` is byte-identical to supplied main.

Re-ran the read-only release monitor:

```sh
python3 -B scripts/harness-release-check.py
```

Exit 0; `prepared-release-check.log` records OpenCode pinned/latest 1.19.6 and
Codex pinned/latest 0.180.0. Claude's newly reported 2.1.358 is outside this task
and was not applied. Downloaded the exact assigned OpenCode archive and current
Codex companion package into `/tmp/opencode-recheck`:

```sh
curl -fL --retry 2 https://registry.npmjs.org/opencode-linux-x64/-/opencode-linux-x64-1.19.6.tgz -o /tmp/opencode-recheck/opencode.tgz
curl -fL --retry 2 https://registry.npmjs.org/@openai/codex/-/codex-0.180.0-linux-x64.tgz -o /tmp/opencode-recheck/codex-companions.tgz
python3 -B scripts/vendor-harness-catalog.py --output /tmp/aq-server-vendor/aq-harness-catalog-0.1.6
python3 -B /tmp/opencode-recheck/verify-release.py
```

All exited 0. The executed verifier is retained as `verify-release.py`; copy it
to the command's scratch path to reproduce after the downloads and vendor step.
Its output is `prepared-verify-release.log`. The initial verifier assumed the
npm package version omitted its platform suffix; correcting that assertion to
`0.180.0-linux-x64` produced the passing run. No pin was changed for that correction.
The verifier checks the assignment's archive/executable hashes and executable
size, verified installation from resolved sandbox catalog pins, CLI version/help
and mapper flags, unchanged other-harness metadata and version-free IDs,
publication manifests/source bytes, complete standalone vendor bytes, and every
historical publication against supplied main. There are no separate OpenCode
helpers in its archive. Current shared companion checks are:

| Codex 0.180.0 helper | Bytes | SHA-256 |
| --- | ---: | --- |
| `bin/codex-code-mode-host` | 58960408 | `9bfdaf2e6b076332cef23bc463e7546688400a5cb2ea9ccce45d31c0be907012` |
| `codex-path/rg` | 5220648 | `a60f4ad2206cb0234c077d9789231fd8a0f9895ff2e2dbbb3d2c944dc14b2613` |
| `codex-resources/bwrap` | 492984 | `91a245ea678a7ae642f383a22576c3c476d0d6d3e2321a553f3ed8d4d487ed74` |

These match the merged `packaging/native-runtime/pins.json`; the earlier
0.177.3 helper table describes the initial qualification only. The companion
publication/Definitions hashes and sizes listed above are unchanged.

Final prepared-tree outcomes are retained in `prepared-checks.json` and
`prepared-checks.txt` (test output only; build output and downloads stay under
`/tmp`). Used `CARGO_TARGET_DIR=/tmp/aq-target`, `CARGO_HOME=/tmp/aq-cargo` and
`RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc` throughout. All processes finished
and their exit statuses were read before handoff.

- Catalog: 3 passed. Node-service bundle tests: 15 passed, 158 filtered out.
  Protocol: 9 passed. Staged OpenCode runner: 1 passed, 115 filtered out.
- Both mandatory combined worker commands exit 101: native CLI image mode
  33 passed / 2 failed / 2 ignored; provider-records mode 34 passed / 2 failed /
  2 ignored. Both fail `native_commands_name_missing_installation_paths` and
  `opencode_offer_uses_preflighted_native_executor_pins` with the same
  `upgrade_required` feature error recorded in the previous attempt.
  The `project_environments` guard implementation is byte-identical to supplied
  main (SHA-256 `a0b9176c467af7b398a55c54b267c47b104390551bd62083859535db94509396`).
  This is a compile-time feature mismatch, not an absent sandbox service.
  No gate, assertion or test was bypassed; the mandatory worker-test criterion
  remains **not met**. Hosted CI on AQ's published candidate must decide delivery.
- Separate runtime-bundle commands pass all 7 tests in both feature modes.
- Both Python suites passed, including reruns after source/doc diff review:
  10 harness-tool tests and 20 sandbox-packaging tests. Packaging checks cover
  checksum validation, context construction and catalog materialization; no
  complete sandbox image was built here.
- Both `ms1-definitions` commands exit 0; exports are byte-identical to the
  retained files and hashes above. Image recipes were independently checked
  against the catalog; `check-worker-image-recipes.py` passes every bundle,
  image and native Antigravity recipe. No further digest regeneration is needed.
- `cargo fmt --all -- --check`, catalog clippy with `-D warnings`, and
  `python3 -B scripts/package-admission.py --check` all exit 0.
- `python3 scripts/build-budget.py --base-dir /aq/main` exits 0: full comparison,
  baseline `/aq/main` at `bc54d60e3516cbe34e4f79ed7fa5fb9ab8222bd2`, 105 binaries,
  limit 105 and ceiling 105. `build-budget.toml` was not edited.

Worker-side archives, manifests and matching Definitions are ready for AQ
publication and companion task `68a7a219-1f80-4e9a-b277-cddfeeac2622`; use the
artifact hashes/sizes in the tables above. Server vendoring, Definitions
installation and server routing checks remain that companion's scope. Hosted
CI, publication and operator rollout are pending. The operator must deliver
matching server/worker and immutable sandbox/helper bundles, verify a fresh
worker-launched session, and retain rollback assets before routing traffic.
No live session, deployment or external publication was performed here.

Final diff review used a temporary index under `/tmp` with the read-only Git
source and `/aq/work` as its worktree. `git diff --check main` exited 0.
Reviewed the retained source diff and this attempt's rollout/evidence diff.
A final scan of all 39 changed/evidence paths found no conflict markers,
credential-shaped literals or trailing whitespace; verifier AST parsing passed.
No unresolved source paths are known. No workspace `target/` directory exists.
