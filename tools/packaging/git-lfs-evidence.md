# Git LFS L5 local evidence

The supplied task tree included the initial native-runtime LFS pin and smoke
fixture. This change completes trusted node setup, worker/service packaging,
negative-path tests and CI execution. No production writes, sibling checkout
edits, host installation, live credentials, Docker socket, workspace commit
or push was used. Disposable fixture repositories create the required commits.

## Inputs and fixture

Observed versions: `git version 2.56.0` and
`git-lfs/3.8.1 (GitHub; linux amd64; go 1.27.3; git a662a6db)`.
Both direct invocation and `git lfs version` in the stripped environment passed.

`python3 -B scripts/prepare-git-runtime.py packaging/native-runtime/pins.json /tmp/aq-git-public-inputs`
exited 0, downloading and verifying both public inputs:

| Input | SHA-256 |
| --- | --- |
| Git 2.56.0 source | `26c56c296b38c0695b26fa95f475f1d01704d2d38e73465ca30b0b2f5dc789d3` |
| Official Git LFS 3.8.1 Linux amd64 archive | `e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75` |

A private prefix `/tmp/aq-lfs-runtime/bin` contains a regular-file copy of the
sandbox's pinned Git and the executable from the verified official LFS archive.
Metadata is in `/tmp/aq-lfs-metadata` (pins.json copied from native-runtime).

Commands:

```sh
python3 -B packaging/native-runtime/smoke.py --git-runtime /tmp/aq-lfs-runtime --metadata /tmp/aq-lfs-metadata --record-git-runtime
python3 -B packaging/native-runtime/smoke.py --git-runtime /tmp/aq-lfs-runtime --metadata /tmp/aq-lfs-metadata --check-git-lfs
```

Both exited 0. The latter checked two ELF files, rejected both tampered binary
copies before execution, ignored checkout shadow executables, installed no LFS
hooks, and suppressed an executable pre-commit hook. Two simultaneous linked
worktrees staged verified pointers, checkout left pointer bytes without fetching,
and a code-only commit retained the exact original pointer. Three asset-history
commits cover initial content, appended revision 2 and revert. The Git blob
pointers were compared byte for byte against these independent Python hashes:

| Payload | Bytes | SHA-256 |
| --- | ---: | --- |
| `bytes(range(256)) * 4096` | 1048576 | `fbbab289f7f94b25736c58be46a994c441fd02552cc6022352e3d86d2fab7c83` |
| Original plus `b'revision 2'` | 1048586 | `1b9c85b5c8df1a268097a1025205d65da5b1c0511bb8d8a5c0d4df0a0405c926` |

## Focused checks

Rust commands used this private target and cache, with incremental compilation:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo CARGO_INCREMENTAL=1
AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime cargo test -p aq-node-git --locked --lib
AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime cargo test -p aq-node-git --locked --lib lfs::tests -- --nocapture
cargo clippy -p aq-node-git --all-targets --all-features --locked -- -D warnings
cargo fmt --all -- --check
```

Results: 46 library tests passed; the final focused rerun passed all 3 LFS tests;
clippy and formatting exited 0. An initial focused run had 2 passes and one
incorrect environment-count assertion (14 versus 13); that assertion was fixed
and rerun successfully. The actual LFS fixture was enabled, not skipped.

```sh
PYTHONPATH=/tmp/aq-python-tools PATH=/tmp/aq-python-tools/bin:$PATH python3 -B -m pytest -o cache_dir=/tmp/aq-pytest-cache tools/packaging/tests/test_native_runtime.py packaging/service/tests/test_install.py -q -k 'lfs or git_runtime or image_tamper or stripped_env or probe_rejects or pinned_download or installs_binaries_and_calls_enroll'
bash -n packaging/service/aq-install.sh
/tmp/aq-python-tools/bin/shellcheck packaging/service/aq-install.sh
python3 -B scripts/build-budget.py --base-dir /aq/main
```

Results: 17 pytest tests passed, 238 deselected; shell syntax and ShellCheck
exited 0. Build budget exited 0: full comparison with checkout `/aq/main`,
105 integration test binaries, limit 105, ceiling 105. Runner-supplied baseline:
`30c39ab3677526b886c4da9e204e5d65ce41f76d`.
Python is 3.11.2; pytest 9.2.0 and ShellCheck 0.12.0 were installed under `/tmp`.

## Other observed results and pending checks

The full existing Python suites were also tried:

```sh
PYTHONPATH=/tmp/aq-python-tools PATH=/tmp/aq-python-tools/bin:$PATH python3 -B -m pytest -o cache_dir=/tmp/aq-pytest-cache tools/packaging/tests/test_native_runtime.py -q
PYTHONPATH=/tmp/aq-python-tools PATH=/tmp/aq-python-tools/bin:$PATH python3 -B -m pytest -o cache_dir=/tmp/aq-pytest-cache packaging/service/tests/test_install.py -q
```

The native suite had 24 passes and 3 failures: two existing context fixtures omit
`packaging/sandbox/catalog_pins.py`, and one expects inline Codex version fields
now supplied by the catalog. The installer suite had 215 passes and 7 failures,
all at `tar.extractall(..., filter='data')`, unavailable on this Python 3.11.2.
These runs preceded the final added tests. The unrelated failures were left
unchanged; CI includes the focused new LFS driver tests in its packaging job.

Full image execution was not run locally: no Docker CLI/socket was used or
required. `.github/workflows/check.yml` now builds the worker's `git-lfs-check`
stage and runs the installed driver with `--network none`, no capabilities,
no new privileges and UID/GID 10001. That external run, including the full Git
helper dependency closure, is pending, not a claimed pass. The complete native
runtime image build is also unverified here. No full LFS routing, hydration,
remote transfer or publication support is advertised by this change.
