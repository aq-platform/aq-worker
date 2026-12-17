# Main Git LFS image build repair

Baseline supplied by the runner: `1e7ae0ec3cc4ede6f6d72a04e4bee7fc333045f2`.
GitHub's public Actions API confirms these are main push runs for that SHA:

```sh
curl -fsS 'https://api.github.com/repos/aq-platform/aq-worker/actions/runs?head_sha=1e7ae0ec3cc4ede6f6d72a04e4bee7fc333045f2&per_page=20' -o /tmp/aq-ci-evidence/runs.json
curl -fsS https://api.github.com/repos/aq-platform/aq-worker/actions/runs/50139729865/jobs -o /tmp/aq-ci-evidence/50139729865-jobs.json
curl -fsS https://api.github.com/repos/aq-platform/aq-worker/actions/runs/50139729591/jobs -o /tmp/aq-ci-evidence/50139729591-jobs.json
```

All three requests exited 0.

| Workflow | Run / job | Outcome |
| --- | --- | --- |
| check | [50139729865 / 154608667441](https://github.com/aq-platform/aq-worker/actions/runs/50139729865/job/154608667441) | offline Git LFS image failed in “Build pinned trusted Git and LFS; run offline image scenarios” |
| worker-image | [50139729591 / 154608889569](https://github.com/aq-platform/aq-worker/actions/runs/50139729591/job/154608889569) | build and publish failed in “Build the default-feature worker image”; publishing was skipped |

The publishing job's check annotation identifies the failing `git-tools` RUN:
`make ... all && make ... install && install ... git-lfs`, exit 2. Both image
targets consume that stage. Git 2.56.0's Makefile enables Rust unless `NO_RUST`
is set (see its optional Rust support documentation and `$(RUST_LIB)` rule).
The Debian stage installs the C toolchain but no Cargo. This matches the
earlier PR #303 failure cited in the assignment; that older run is not the
main-run evidence above. Main job log downloads both returned HTTP 403,
“Must have admin rights to Repository”, so the offline job's internal error
cannot be independently quoted from its logs here.

The repair sets `NO_RUST=YesPlease` for both build and install in
`packaging/worker/Dockerfile`, using Git's supported C implementation. Git and
LFS versions, archive checksums, helper installation, integrity checks,
offline build smoke, unprivileged network-disabled CI fixture, and protected
publishing workflow remain in place.

## Focused local checks

`python3 -B scripts/prepare-git-runtime.py packaging/native-runtime/pins.json /tmp/aq-git-inputs`
exited 0 and verified the unchanged Git 2.56.0 and official Git LFS 3.8.1
archive checksums. Sources were extracted into `/tmp/aq-git-source`; the LFS
archive was extracted into `/tmp/aq-lfs-extract`.

In `/tmp/aq-git-source`, with `CARGO_TARGET_DIR=/tmp/aq-target` exported:

```sh
PATH=/usr/bin:/bin make prefix=/tmp/aq-git-runtime RUNTIME_PREFIX=YesPlease NO_TCLTK=YesPlease NO_GETTEXT=YesPlease target/release/libgitcore.a
```

The unmodified build failed as expected (exit 2), after building `libgit.a`:
`CARGO target/release/libgitcore.a`, `/bin/sh: 1: cargo: not found`,
`make: *** [Makefile:3042: target/release/libgitcore.a] Error 127`.
This reproduces the shared stage's missing-tool cause with Cargo excluded
from PATH, independently of access to main's detailed job logs.

The repaired build/install then exited 0, still without Cargo on PATH:

```sh
PATH=/usr/bin:/bin make -j2 prefix=/tmp/aq-git-runtime RUNTIME_PREFIX=YesPlease NO_RUST=YesPlease NO_TCLTK=YesPlease NO_GETTEXT=YesPlease all
PATH=/usr/bin:/bin make prefix=/tmp/aq-git-runtime RUNTIME_PREFIX=YesPlease NO_RUST=YesPlease NO_TCLTK=YesPlease NO_GETTEXT=YesPlease install
install -m 0755 /tmp/aq-lfs-extract/git-lfs /tmp/aq-git-runtime/bin/git-lfs
```

The only build-command difference from the Dockerfile is the private `/tmp`
installation prefix. Build and install logs contained no Cargo invocation.
With pins copied to `/tmp/aq-git-metadata/pins.json`, both commands exited 0:

```sh
python3 -B packaging/native-runtime/smoke.py --git-runtime /tmp/aq-git-runtime --metadata /tmp/aq-git-metadata --record-git-runtime
python3 -B packaging/native-runtime/smoke.py --git-runtime /tmp/aq-git-runtime --metadata /tmp/aq-git-metadata --check-git-lfs
```

The fixture reported Git 2.56.0 and LFS 3.8.1 (direct and via Git), 165 ELF
dependency checks, two simultaneous linked worktrees, three asset-history
commits, exact original/revised pointer hashes, and two tampered binaries
rejected. Its assertions also verify skipped hydration, unchanged pointers
for code-only edits, checkout shadow rejection, and suppressed hooks. This
was run as the sandbox user, not the image's UID 10001 or a network namespace.

`PYTHONDONTWRITEBYTECODE=1 /tmp/aq-python-tools/bin/python -B -m pytest -o cache_dir=/tmp/aq-pytest-cache tools/packaging/tests/test_native_runtime.py -q -k 'git_runtime or image_tamper or stripped_env or probe_rejects or pinned_download'`
exited 0: 13 passed, 17 deselected.

`python3 -B scripts/build-budget.py --base-dir /aq/main` exited 0:
full comparison against `/aq/main` at the supplied baseline SHA above,
105 integration test binaries (limit 105, ceiling 105).

## Verification limits

There is no Docker executable or daemon socket in this sandbox. User and
network namespace creation also fail with “Operation not permitted”. Neither
the offline image build nor its container execution has been verified here.
Direct source build and host fixture results are distinct from image results.

`docker build --target git-lfs-check -f packaging/worker/Dockerfile -t aq-git-lfs:check .`
exited 127: `docker: command not found`.

No commit, push, workflow dispatch, image publication, deployment, or shared
host change was performed. The runner creates the delivered revision after
this session. Protected CI on that exact revision, its commit SHA, run URLs,
and publishing outcome are therefore unavailable here; the main run URLs
above document the failing baseline, not a successful repair qualification.
