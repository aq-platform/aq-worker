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

## Pending after the first attempt

- **Native image build and smoke.** The new `--record` evidence and the final
  unprivileged smoke run only in `docker build` of `packaging/native-runtime`.
  There is no Docker socket here, and the first attempt had no CI job for this image.
- **Packaged `run-native` qualification.** Not run: the deterministic fixture
  agent, the native test service for authenticated source and restart, and the
  upgrade/rollback drill with pending journals.
- **Combined parent/child build and measurements.** Not run: a combined build
  reading a full child LFS asset, two slots sharing bytes, and cold, warm and
  disk-pressure runs measuring disk, peak memory, transfer counts and restore
  times.
- **Live server.** Registration was checked only against recorded aq-server
  fixtures, not a live server.

## Successor qualification (2026-12-18)

AQ supplied the retained task commit `c9879d99d2ff5f802bd7a0e08ba0fe9792b35fa2`
with main `94965621727566d2121848fe930c9f6d1216c619` already integrated. The
retained patch SHA-256 was
`f36f010c3726b5f4c6e6f7248194ee94f2f76c152df0a714cbadd815775fe8b6` and
`git apply --reverse --check /tmp/aq-x4-retained.patch` succeeded before editing.
The integrated checkout had no conflict markers. Read-only Git history was
unavailable. The build-budget comparison used the runner's `/aq/main`.

The new X4 fixtures use separate bare parent, child and ordinary sibling
repositories. Child A and a later revert share the original 1,048,576-byte
object with SHA-256
`fbbab289f7f94b25736c58be46a994c441fd02552cc6022352e3d86d2fab7c83`.
Child main has the 1,048,586-byte revision with SHA-256
`1b9c85b5c8df1a268097a1025205d65da5b1c0511bb8d8a5c0d4df0a0405c926`.
The fixture inspects Git blobs, cache bytes and checkout identities. A warm
request for the other revision and a request with a wrong credential are both
refused. The local archive replay includes the child asset on input and verifies
that neither the pointer nor the raw asset enters the parent history.
Checkpoint and stopped retention each restore the original gitlink under a
fresh grant. The ordinary sibling continues to have a clean checkout with its
original bytes.

The actual local versions were Rust 1.96.1, Git 2.56.0, Git LFS 3.8.1 and
Python 3.11.2. A fresh download reproduced all eight pinned native inputs.
The aq-git binary built locally from `90af085f77e0d96a46d4750c97cfe1b7d48d758e`
reported `aq-git 0.2.0`, SHA-256
`ede6c2df75f022e638e64dd98dac1e941754c48471d3357a1cfa350e32ca23c3`.
Its source archive SHA-256 was
`d757b86bf27c35c1be53d670f0a50c5b1f5359c0cc149f8816f3fc9a73c92835`.
The Git LFS executable SHA-256 was
`8bf08ae98ff83773430ce8f45b9156dcf7699ee1de65ae4a388e746e9dd7597c`.
The contract probe reported `verified_range_v1` and
`committed_declarations_v1` and produced the capability record.

Test context: `CARGO_TARGET_DIR=/tmp/aq-target`,
`AQ_TEST_GIT_RUNTIME=/tmp/aq-x4-git-runtime`. The two ignored CLI cases used
`AQ_X4_INSTALL=/tmp/aq-x4-install` (locally assembled binaries) and
`AQ_X4_ROLLBACK_WORKER=/tmp/aq-x4-rollback-target/debug/aq-worker`.
The rollback binary reported `aq-worker 0.5.1+94965621727566d2121848fe930c9f6d1216c619`,
SHA-256 `35fc6dbf09c6abfa0916aea5e81aea682e6a79b58a41f88c1e54e5be0644fc6a`.
The observed candidate CLI reported `aq-worker 0.5.1+dev`, SHA-256
`34e5c21a60d5f5596a91935ce768f6f756fd66bc8b0d8ac1477503618f395fee`.
The pending journal SHA-256 was
`54a0fc62fa4f8a0d483897b2728446751842eecf3c1076f2bb58dfba1fc58b8b`
before upgrade, on the candidate and after rollback.

| Check | Result |
| --- | --- |
| `python3 -B scripts/prepare-native-runtime-inputs.py --git /usr/local/bin/git /tmp/aq-x4-prepared-public` | Exit 0, eight exact input digests verified |
| `python3 -B -m unittest discover -s tools/packaging/tests -p test_prepare_native_inputs.py -v` | 6 passed |
| `PYTHONPATH=/tmp/aq-x4-python AQ_TEST_AQ_GIT=/tmp/aq-x4-install/aq-git python3 -B -m pytest -o cache_dir=/tmp/aq-x4-pytest tools/packaging/tests/test_native_runtime.py -q -k 'git_runtime or image_tamper or stripped_env or probe_rejects or pinned_download or aq_git or native_tmux_build'` | 34 passed, 16 deselected |
| `cargo test -p aq-node-git --locked --lib lfs::checkpoint_tests -- --nocapture` | 7 passed with real Git LFS |
| `cargo test -p aq-worker --locked --all-features --test native_cli x4_ -- --ignored --nocapture` | 2 passed, registration and rollback journal preservation |
| `cargo test -p aq-worker --locked --all-features --lib pinned_git_native_source_http_import_retention_and_clean_workspace -- --ignored --nocapture` | 1 passed with the real pinned aq-git binary and authenticated native transport |
| `cargo test -p aq-node-git --locked --lib features::` | 8 passed |
| `cargo test -p aq-node-git --locked --lib workspaces::tests` | 15 passed |
| `cargo test -p aq-worker --locked --all-features --lib git_features` | 7 passed |
| `cargo test -p aq-worker --locked --all-features --test docker_local_backend x4_authenticated_combined_source_cold_warm_pressure -- --ignored --nocapture` | 1 passed, including local parent retention and both restores |
| `cargo fmt --all -- --check` | Exit 0 |
| `cargo clippy -p aq-worker --locked --all-features --test native_cli --test docker_local_backend -- -D warnings` | Exit 0 |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0, 105 of 105 integration-test binaries |

The source fixture reported cumulative allocated bytes for node state and
process high-water RSS. The disk-pressure case used a per-attempt reservation
cap of 3,145,757 bytes. Timings cover checkout and hydration to the observed
outcome. The Docker case additionally reports its sandbox cgroup peak,
staged snapshot sizes and the actual returned archive sizes.

| Local phase | Allocated bytes | Process peak RSS bytes | Largest reaped child peak RSS bytes | LFS object transfers | LFS bytes transferred | Elapsed ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Cold | 2,826,240 | 32,907,264 | 29,884,416 | 1 | 1,048,576 | 2,165 |
| Warm, different commit | 4,100,096 | 33,009,664 | 30,474,240 | 0 | 0 | 1,667 |
| Pressure refused | 4,337,664 | 33,259,520 | 30,474,240 | 0 | 0 | 1,122 |
| Pressure retry | 6,438,912 | 33,882,112 | 31,064,064 | 1 | 1,048,586 | 1,540 |
| Restore live checkpoint | 9,961,472 | 36,700,160 | 33,816,576 | 0 | 0 | 1,962 |
| Restore stopped result | 11,231,232 | 36,700,160 | 34,013,184 | 0 | 0 | 2,030 |

The CI workflow builds and checks the unprivileged standalone image before
exporting its image ID, archive digest and runtime manifests. The Docker case
is `cargo test -p aq-worker --locked --all-features --test docker_local_backend
x4_packaged_combined_build_checkpoint_cancel_and_restore -- --ignored --nocapture`.
Docker and the image are unavailable in this sandbox. The physical build,
mount enforcement, Docker/cgroup measurements and container cancellation
remain pending in CI. The packaged CLI admission fixture offers no live work.
The product run with packaged `run-native`, a granted attempt and the real
server remains external. No live installation or server operation was made.
