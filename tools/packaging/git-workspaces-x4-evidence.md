# Git workspaces X4: worker capabilities and aq-git pin (2026-12-18)

Worked from supplied main `227badd77303c366989a8de35142fa07026d54c8` (`/aq/main`,
no Git history mounted). Rust 1.96.1, Git 2.56.0, Python 3.11.2.
`CARGO_TARGET_DIR=/tmp/aq-target`. The real client runtime `/tmp/gitrt` holds
Git LFS 3.8.1 from the pinned release archive (SHA256
`e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`) and a link
to Git 2.56.0. pytest 9.2.0 came from PyPI wheels under `/tmp`.

## What changed

- `aq_node_git::features` probes `lfs_v1` and `submodule_v1` independently from
  the actual trusted runtime:
  - `lfs_v1` needs `git --version`, a `git-lfs` that Git selects from the trusted
    path, and a pointer for fixed bytes that equals an independent SHA-256.
  - `submodule_v1` needs a docker-local worker-to-daemon mount mapping covering
    the Git root.
  - Every report hashes the executables and carries a runtime fingerprint.
- Both registration paths now register exactly the proven features at
  version 1, replacing any configured claim. These are `run-native` admission
  and the node service. The register request and reply validate the two records
  outside the frozen legacy allowlist, as aq-server does.
- `aq-worker git-features --native-config` prints the report and the
  capabilities a registration would advertise.
- The native image pins aq-git `90af085f77e0d96a46d4750c97cfe1b7d48d758e`
  (protected `main`, `correctness` check `success`; archive SHA256
  `d757b86bf27c35c1be53d670f0a50c5b1f5359c0cc149f8816f3fc9a73c92835`, Git 2.56.0
  `git archive --format=tar.gz`).
  - The packager binds the archive to that commit and records it in `build.json`.
  - `smoke.py` refuses a stale aq-git or an unsupported source contract, and
    records `git-capabilities.json` (source commit, digest, binary digest,
    contract, Git/LFS probes).

## Recorded peers

- `crates/aq-worker/tests/fixtures/source-feature-registration.json`: aq-server
  main `c54e3390` registration contract (accepted and refused documents).
- `tools/packaging/tests/fixtures/aq-git-capabilities-90af085.json`: real
  `capabilities` reply of the binary built here from the pinned archive.
  - Binary SHA256 `3329a7d13898b4be692e3a9015607dbda396161cdce35e3f402b937b8b8a8ccc`,
    4879584 bytes, `aq-git 0.2.0`.
- `tools/packaging/tests/fixtures/aq-git-capabilities-v0.2.0.json`: the same
  from tag v0.2.0 (`e75f7b4b`).
  - Binary SHA256 `057d6b28654842b16e170bd28bfb2c00117ee0adf3fe6233981cb5d742faeaaa`,
    also `aq-git 0.2.0`. The contract check refuses it.

## Checks run here (all passed unless stated)

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-node-git --locked --lib features::` | 8 passed |
| `AQ_TEST_GIT_RUNTIME=/tmp/gitrt cargo test -p aq-node-git --locked --lib features::tests::real -- --nocapture` | 1 passed; real client proven, git-lfs SHA256 `8bf08ae9…7597c` |
| `PATH=/tmp/gitrt/bin:$PATH AQ_TEST_GIT_RUNTIME=/tmp/gitrt cargo test -p aq-node-git --locked --lib` | 102 passed. Without git-lfs on PATH the pre-existing `staging_covers_code_only…` test fails in its helper (main has the same dependency; CI runners ship git-lfs). |
| `cargo test -p aq-worker --locked --all-features --lib git_features` | 7 passed |
| `cargo test -p aq-worker --locked --all-features --test native_http` | 24 passed (registration round trips) |
| `cargo test -p aq-worker --locked --all-features --test native_cli` | 36 passed (includes `git_features`) |
| `cargo test -p aq-worker --locked --all-features --bin aq-worker service::tests` | 33 passed |
| `cargo fmt --all -- --check` | clean |
| `cargo clippy -p aq-node-git -p aq-worker --all-targets --all-features --locked -- -D warnings` | clean |
| `cargo check --locked -p aq-worker --bin aq-worker --features project_environments` | ok |
| `python3 scripts/build-budget.py --base-dir /aq/main` | exit 0, 105 of 105 |
| `python3 -B -m pytest tools/packaging/tests/test_native_runtime.py -q -k '… or aq_git'` | 31 passed, 1 skipped (real binary needs `AQ_TEST_AQ_GIT`) |
| `AQ_TEST_AQ_GIT=<built 90af085> … -k real_aq_git` | 1 passed |
| `AQ_TEST_AQ_GIT=<built v0.2.0> … -k real_aq_git` | failed as intended: `stale aq-git: missing source operations [...]` |
| record flow with real aq-git, Git and LFS (`probe_node_git_binaries`, `probe_aq_git_contract`, `git_capability_evidence`, `verify_offline_lfs_clean_filters`) | ok; logo fixture 1048576 bytes `fbbab289…7c83`, revision 2 1048586 bytes `1b9c85b5…c926` |

The full `test_native_runtime.py` file has 3 failures that occur identically on
unmodified `/aq/main` (packager context tests need a Git checkout; codex pin
`version` key). They are outside CI's `-k` selection and this task.

## Not run here (pending external runs)

- **Native image build and smoke.** The new `--record` evidence and the final
  unprivileged smoke run only in `docker build` of `packaging/native-runtime`.
  There is no Docker socket here, and no existing CI job builds this image.
- **Packaged `run-native` qualification.** Not run: the deterministic fixture
  agent, the native test service for authenticated source and restart, and the
  upgrade/rollback drill with pending journals.
- **Combined parent/child build and measurements.** Not run: a combined build
  reading a full child LFS asset, two slots sharing bytes, and cold, warm and
  disk-pressure runs measuring disk, peak memory, transfer counts and restore
  times.
- **Live server.** Registration was checked only against recorded aq-server
  fixtures, not a live server.
