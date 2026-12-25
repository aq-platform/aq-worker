# Standalone native interactive runtime

This is the supported packaging entrypoint for the current worker's native
interactive runner. It builds worker, session host and the result-capable agent
client from one committed aq-worker tree and the locked Cargo dependency closure.
It installs aq-git 0.2.0 at `1b13a48c` (see below), Git 2.56.0, Git LFS 3.8.1, the actual Codex 0.177.3 musl
ELF and its tool-execution companions, tmux 3.4 with the pinned VS16 padding patch, Git HTTPS helpers, CA certificates, ncurses terminfo, bash,
bubblewrap, curl for agent-channel access, Python, procps, ripgrep and tini. Only `linux/amd64` is supported.

The exact public input hashes and base image digests are in [pins.json](pins.json).
These reuse the independently observed I0 component pins; I0's image and evidence
remain separate. No aq-server candidate or source pin is modified here.

## Build from public inputs

Use Python 3.12+ and Git to create the context, and Docker with BuildKit to build.
Prepare a directory containing **only public artifacts** (the packager reads only
the names pinned in `pins.json`, including the nested Codex paths):

- `aq-git-source.tar.gz`: `git archive --format=tar.gz 1b13a48ca41847a02314bad6d500d61cda753e0d`
  from <https://github.com/aq-platform/aq-git> (made with Git 2.56.0; SHA256
  `13ea6cd9707e80462bf831211da9fb2eb3ec4de94ed263905996fe70c5122857`). This is
  aq-git main at its pull request 59: stale ref locks are cleared, stuck ref writers are
  stopped, observation refs are pruned, and admission limits come from the caller
  (`service.limits`) instead of `git_limits.json`. aq-git main CI run `51736795282`
  passed. It retains both workspace source capabilities.
  The packager refuses an archive whose hash differs or whose embedded
  `git archive` commit comment is not the pinned `source_revision`.
- `git-2.56.0.tar.xz`, `git-lfs-linux-amd64-v3.8.1.tar.gz`, and `tmux-3.4.tar.gz`:
  upstream source/binary releases; URLs and SHA256 hashes are in pins.json.

tmux is built with one committed source patch,
[`packaging/tmux/tmux-3.4-vs16-padding.patch`](../tmux/tmux-3.4-vs16-padding.patch)
(the one-line `screen_write_combine` fix of tmux 3.5a). Its path and SHA256 are under
`patches` in pins.json. The packager reads it from the selected revision, not from the
inputs directory, and refuses a different digest. `tmux -V` still reports `tmux 3.4`,
which the session host requires. The reason is the VS16 width model in
[docs/operations/terminal-stream.md](../../docs/operations/terminal-stream.md#emoji-with-vs16-ufe0f).
- `codex`: the extracted x86_64 Linux musl executable from Codex 0.177.3, not an
  npm wrapper or a system shim. Its ELF hash and size must match pins.json.
- `codex-code-mode-host`, `codex-path/rg`, and `codex-resources/bwrap`: from the
  **same** Codex 0.177.3 package. All three have exact size and SHA256 pins.

The npm platform alias `@openai/codex-linux-x64` resolves to
`@openai/codex@0.177.3-linux-x64`. That package contains
`vendor/x86_64-unknown-linux-musl/` with `codex-package.json` layoutVersion 1.
Copy `bin/codex` and `bin/codex-code-mode-host` to the input directory's top level,
and retain the relative paths of `codex-path/rg` and `codex-resources/bwrap`.
The image uses Codex's supported companion layout, with the host next to the main
executable and bubblewrap in its adjacent `codex-resources` directory. Its PATH
selects the pinned `codex-path/rg`. Voice resources are outside this execution closure.
The packager checks each extracted file; it does not trust a reported version alone.
Changing a component requires an explicit reviewed pins.json change and fresh
qualifications for the resulting installation.

From a **committed** aq-worker checkout containing this packaging, use the
pinned Git 2.56.0 to download and verify the public inputs into a fresh
directory. The preparer fetches the exact aq-git commit into a disposable bare
repository and checks the byte digest and embedded archive commit before use.

```sh
python3 scripts/prepare-native-runtime-inputs.py --git /path/to/git-2.56.0 /path/to/public-inputs
python3 scripts/package-native-runtime.py --revision HEAD \
  --inputs /path/to/public-inputs --output /path/to/new-context
docker build --platform linux/amd64 --progress=plain \
  -t aq-worker-native:local /path/to/new-context
docker run --rm --network none --cap-drop ALL --security-opt no-new-privileges \
  --entrypoint python3 aq-worker-native:local /usr/local/lib/aq-native-runtime-smoke.py
```

The context is generated in a new directory using `git archive` of Cargo files,
crates, vendor sources, the required `protocol/aq-admission` workspace crate,
the two embedded sandbox template tools, and native packaging at the selected
revision. It never traverses
the working tree, `.aq`, `.git`, user homes, arbitrary input-directory files or
runtime configuration. Dirty and untracked changes are excluded. No credentials,
private config, SSH agent, login home or build secret are required. The Dockerfile
uses explicit COPY paths. Do not build with the repository root as context.

Source inputs, the Rust builder and the Debian base are pinned. Debian packages
are installed from the configured Bookworm repositories; their observed versions
are retained in `/usr/share/agent-q/debian-packages.txt`. This is **not a
bit-for-bit image reproducibility claim**. Record the resulting immutable image
ID/digest alongside any installation qualification.

## Installed contract and smoke

All six program files are separate, executable, single-link files under
`/opt/aq-runtime`: `aq-worker`, `aq-session-host`, `aq-agent`, `aq-git`, `codex`,
`tmux`. Convenience symlinks are in `/usr/local/bin`; the full Git and Git LFS
installation is under `/opt/aq-git-runtime`, `/usr/bin/git` selects its pinned
Git, `/usr/bin/git-lfs` selects its pinned Git LFS, and `smoke.py --record`
records `/usr/share/agent-q/git-runtime.json`. `smoke.py --check-git-lfs` probes
both executables in the stripped `aq-node-git` environment and runs the offline
LFS clean-filter checks.
The three Codex companions retain the paths above under `/opt/aq-runtime`.
They are checked against `pins.json` separately, preserving the six-program
`images.json` contract used by the interactive launcher.

`/usr/share/agent-q/images.json` uses the existing interactive launcher's
`schema_version: 1` program list (name, absolute path, SHA256, bytes).
`build.json` records the worker commit, source-archive hash and crate versions;
`pins.json` identifies external inputs. These are installation observations,
not admission manifests. Native configuration still needs qualified definitions,
artifact references, model/provider context and trusted runtime evidence.

The final image build runs the offline smoke as UID/GID 10001. It checks all six
ELF architectures, file integrity and permissions, dynamic dependencies (including
Git helpers), exact versions, native worker CLI subcommands and result submit/status
surfaces. The session host has no version CLI: its version comes from its committed
Cargo manifest, while the smoke checks its actual loader/entrypoint refusal. A
fresh credential-free Codex home is used. The smoke also starts and stops a private
tmux server, catching the missing `libevent_core-2.1.so.7` regression, and requires
the patched VS16 width: `⚠️X` (U+26A0 U+FE0F X) leaves the cursor in column 3 and
`capture-pane` shows no blank between `⚠️` and `X`.
Before recording or accepting an installation, it refuses any missing, modified,
non-executable or wrong-architecture Codex companion and checks their loader and
CLI entrypoints. `codex --version` and `--help` alone cannot detect a missing
code-mode host.

After building, run the targeted tool-execution probe from the checkout:

```sh
docker run --rm -i --network none --cap-drop ALL --security-opt no-new-privileges \
  --entrypoint python3 aq-worker-native:local - < tools/packaging/probe_codex_tools.py
```

It starts Codex with an empty home and a local scripted Responses endpoint,
requests a code-mode shell tool call, and requires both the written proof file
and its returned tool output. The old image fails despite Codex exiting zero.
This verifies the installed tool path without credentials or a real model; it
does not qualify provider behavior or Codex sandbox isolation.

## Running the worker

The image uses tini to reap children, runs as 10001:10001, and defaults to worker
help. Supply private configuration at runtime, with state writable by that UID:

```sh
docker run --name aq-native-worker --read-only --cap-drop ALL \
  --security-opt no-new-privileges --tmpfs /tmp:mode=1777 \
  --mount type=bind,src=/path/to/private-config,dst=/config,readonly \
  --mount type=bind,src=/path/to/worker-state,dst=/state \
  aq-worker-native:local --config /config/worker.toml \
  check-native --native-config /config/native.json
```

For execution select `run-native` with the same paths after successful native
preflight. The separately configured aq-git service is available in the image;
the worker does not start it automatically. Preserve the container and state for
recovery; use a fresh boot/journal only through the ordinary ownership procedure.
The existing `scripts/interactive-worker-bootstrap.py` remains available as the
separate local-node orchestration example and is not injected into production
worker behavior by this image.

Physical read-only filesystem, namespace, ptrace, seccomp and sandbox requirements
still belong to the selected runtime profile. I0 found the default Docker seccomp
profile insufficient for its Codex sandbox probe. This packaging smoke neither
relaxes seccomp nor certifies sandbox execution, provider/model behavior, terminal
ownership, authenticated real runs or end-to-end server settlement. Run those
qualifications separately against the final image digest. Never substitute the
installation manifest for qualification evidence.

## Offline LFS node checks

The worker image also installs this pinned Git/LFS closure. CI builds its
`git-lfs-check` stage and runs `smoke.py --check-git-lfs` with networking disabled
as an unprivileged user. The executable driver checks versions, Git's LFS lookup,
checkout shadow binaries, tamper rejection, hooks, simultaneous linked-worktree
clean filters, unchanged pointers for code edits, and append/commit/revert history.
Its JSON output records payload lengths and independently computed SHA-256 values.
Local driver tests run with:

```sh
python3 -B -m pytest tools/packaging/tests/test_native_runtime.py -q \
  -k 'git_runtime or image_tamper or stripped_env or probe_rejects or pinned_download or aq_git'
AQ_TEST_GIT_RUNTIME=/path/to/trusted-git-prefix cargo test -p aq-node-git --locked --lib
```

For a native service bundle, `prepare-worker-install.py --git-runtime PREFIX`
takes this installation and its `git-runtime.json` integrity record. Copy that
record from `/usr/share/agent-q/git-runtime.json` into the prefix when exporting
it from an image. The builder verifies the record and exact pinned versions
before copying the installation. It also discovers `/opt/aq-git-runtime` next to
`--runtime /opt/aq-runtime` in the packaged image. The installer selects the
bundled absolute Git path; hosted updates retain enrollment and switch the
node Git template and aq-git executable path together. Older bundles without
this closure keep ordinary Git available.

`NodeGit::offline_lfs_version()` is the local client probe used by
`aq_node_git::features` (below). Shared repository setup installs LFS once under the existing repository lock,
without hooks or smudging, and preserves unrelated configuration. Missing LFS
has a feature-specific remedy when probed or needed for staging.
The sandbox continues to receive ordinary files, without Git metadata or node
credentials. This change does not enable agent Git hooks or repository filters.

## Workspace source capabilities (`lfs_v1`, `submodule_v1`)

The image pins aq-git `1b13a48c`, version 0.2.0. aq-git v0.2.0 (tag, November
2026) reports the same version string but lacks the workspace source contract,
so a version match is never accepted alone. `smoke.py` runs the installed
`aq-git --state-dir <new dir> --json capabilities` offline and refuses
qualification unless it reports the pinned version, protocol and artifact
format 1, the source operations (`workspace.snapshot`, `submodules`,
`lfs.inventory`, `lfs.read`, `repo.retain_commit` and the workspace set),
`feature_profiles` with `lfs_v1`, `lfs.read=verified_raw_v1`,
`lfs.source_exchange=verified_range_v1`, no smudging,
`direct_submodules=committed_declarations_v1`,
`gitlink_protection=authorized_pin_update_v1` and
`historical_child_retention=authorized_commit_v1`.

`smoke.py --record` writes `/usr/share/agent-q/git-capabilities.json`: the
verified aq-git source commit and archive SHA256, the installed aq-git binary
SHA256 and size, the observed contract, and the Git and Git LFS runtime probes.
`build.json` names the same aq-git commit, archive digest and version. The final
unprivileged smoke recomputes this evidence and refuses any difference.

The image does not advertise anything by itself. Each worker registration
(`run-native` and the node service) reprobes the installed runtime through
`aq_node_git::features` and registers each feature independently, at version 1,
only when proven:

- `lfs_v1`: node Git is configured, `git --version` runs, Git selects a
  `git-lfs` from the trusted path, and that client writes the exact pointer for
  known bytes (compared with an independent SHA-256). A missing or broken client
  removes only `lfs_v1`.
- `submodule_v1`: node Git is configured and the docker-local executor has a
  worker-to-daemon path mapping covering the slot's Git root, so read-only child
  snapshots can be bound. An unsupported mapping removes only `submodule_v1`.

A configured `lfs_v1`/`submodule_v1` in `native.json` is always replaced by the
probe result, so no capability survives a changed runtime. Each report carries
the SHA-256 of every probed executable and a runtime fingerprint. Inspect it
without registering:

```sh
aq-worker git-features --native-config /config/native.json
```

The legacy required-capability allowlist is unchanged. As in aq-server's
registration, the worker validates these two records separately and keeps them
out of offer documents. A worker without them still registers for ordinary work.

### Rollback

For a rollback, select the previous worker image by its recorded immutable
identity, including its matching executables and pins. Preserve the state
volume, Git caches, candidate worktrees and journals. Stop admission, stop the
current worker and reconcile any retained attempt with its original identity.
Replace the image while the volume is unmounted from the stopped worker. Start
the previous image with the same state volume and config. Before offering fresh
work, check the previous boot's registration and reconcile pending attempts.
When rolling forward, restart with the saved candidate image and record its
new registration and `git-capabilities.json`.

### CI qualification

The **packaged native Git workspaces** check builds this Dockerfile with the
`ci-image` profile, then runs the unprivileged installation smoke without
networking. The `native-workspaces-<commit>` artifact carries the Docker image
archive, its checksum and image ID, the build and runtime manifests, and the
fixture logs. The release-profile build uses the same Dockerfile and must have
its own evidence for the release image ID.

- The packaged worker runs `run-native` against a disposable authenticated
  admission peer and registers both features using the installed Git runtime.
  The peer offers no live work.
- The native source fixture exercises real aq-git import and retention over
  the authenticated source channel. The combined fixture fetches an LFS
  manifest and raw object from its child grant using the packaged Git and Git
  LFS. Two slots at different child revisions share the verified object while
  holding separate hydrated checkouts. A third revision tests disk-budget
  refusal and retry. Each run records allocated disk, process peak RSS,
  transfer counts and restore time.
- The Docker fixture runs a deterministic parent build in the qualified image
  with a hydrated read-only child and an ordinary sibling. It measures the
  sandbox cgroup peak and archive bytes, then exercises live checkpoint and
  stopped copy-back and restores both retained parents under fresh grants.
- The rollback drill reopens the same pending native journal with the
  baseline worker, packaged candidate and baseline worker again. The LFS
  restart tests separately exercise an interrupted upload, retained object
  bytes and replay of the existing operation.

Verify the archive checksum before loading the CI image and compare the loaded
image ID with `image.id`. The artifact covers the disposable fixtures. A
server-backed `run-native` execution with task delivery still requires the
product qualification.
