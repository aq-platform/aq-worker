# Enabling OpenCode on a docker-local node

OpenCode 1.18.35 (`aq_worker::native::adapter::opencode::OPENCODE_CLI_VERSION`)
is pinned and installed in the docker-local runtime bundle like Codex and Claude
Code. A node advertises it to the server only when the node's configuration
opts in, so the server never offers an OpenCode attempt to a node that has not
been set up for it.

## What the template contains

- Pin: `packaging/sandbox/pins.json` `inputs.opencode`: the npm tarball
  `opencode-linux-x64-1.18.35.tgz` (`archive_sha256`) and its member
  `package/bin/opencode` (`sha256`). `scripts/package-sandbox.py` verifies the
  supplied executable and writes its digest into the build context's
  `SHA256SUMS`; the runtime build checks it again (`sha256sum --check`). The
  worker image installer verifies both the downloaded archive and its member.
- Install: `/opt/aq/harnesses/opencode/opencode` (mode 0755), selected by the
  fixed path `/opt/aq/bin/opencode`. The runtime build checks
  `opencode --version` against the pin and `manifest.json` lists it under
  `harnesses` with its installed SHA-256.
- Offline: the executable is a self-contained native binary that links only
  glibc (`libc`, `libpthread`, `libdl`, `libm`), supplied by the Debian base.
  It needs no Node or npm download to execute. The recipe sets
  `npm_config_offline`, so OpenCode's
  background plugin-SDK install fails locally instead of reaching the registry.

A template image built on this runtime bundle (see
[`packaging/sandbox/README.md`](../../packaging/sandbox/README.md)) therefore
lists `"opencode": "1.18.35"` in its allowlist entry's `harness_versions`,
beside `codex` and `claude`.

## Turning it on for a node

In the controller configuration's `template_allowlist` block set
`"opencode": true`:

```json
"template_allowlist": {
  "path": "templates/allowlist.json",
  "opencode": true,
  "advertise": [{"environment": "docker-local-tools@1",
                 "estimated_cold_start_ms": 1500,
                 "estimated_cold_start_cost": {"currency": "USD", "micros": 20}}]
}
```

- Absent or `false` (the default): an allowlisted `opencode` version is left
  out of every advertised template. Codex, Claude and every other harness are
  advertised exactly as the allowlist lists them. An advertised environment
  whose only harness is OpenCode is refused at load.
- `true`: the allowlist's `opencode` version is advertised, and it must be
  exactly `1.18.35`; any other version refuses the configuration, so the node
  never offers a version the I3 recipe does not admit.

Enable it only when the node can serve an OpenCode route (I3, 0005 §8.3): the
runner's loopback Responses proxy (API key route), a leased ChatGPT
subscription login (`opencode_chatgpt_auth`, C6b), or a local Ollama server on
a loopback or link-local address. OpenCode has no OS sandbox of its own, so
only `container` confinement is qualified; the docker-local backend provides it.

## Checking a built image

The worker image also installs the same digest-verified native executable at
`/opt/aq/bin/opencode`. The `worker-image` workflow's `build and publish` job
runs it with networking disabled, compares its version with `pins.json`, and
records the output in the job summary. Copy that image digest and version
output into the PR as build evidence.

```sh
docker run --rm --network none -e HOME=/tmp -e OPENCODE_DISABLE_AUTOUPDATE=1 \
  -e npm_config_offline=true \
  --entrypoint /opt/aq/bin/opencode <template-image> --version
# prints 1.18.35
```
