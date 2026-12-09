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

For a native service node, add `executor.settings.opencode` to the
`claude-2.1.318-docker-local-result-local-v1` executor in `native.json`.

| Key | Installer value |
| --- | --- |
| `adapter` | `ArtifactRef` with ID `aq.opencode-result-local-adapter`, the catalog revision, and the SHA-256 of the canonical adapter Definition bytes. |
| `environment` | Exact `ArtifactRef` shared by the Definition, the installed result client, and the offer's `harness.environment`. |
| `composite_definition` | Absolute canonical path to the owner-owned 0600 file containing the adapter Definition. |
| `executable` | `/opt/aq/bin/opencode` in the pinned template image. |

The adapter Definition uses schema version 1 and profile
`opencode-1.18.35-docker-local-result-local-v1`. Its `runtime` must equal
`native.json`'s `runtime.runtime`. It carries `environment`, the
`client_manifest` ref (ID `aq.agent-result-client-installation`), the
`client_executable` ref, a `permission_digest`, and `reserved_client_bytes`
of 67108864. Use the `contract` and `opencode_recipe` from
`aq-worker ms1-definitions`. The recipe has ID
`aq.opencode-docker-local-result-local-recipe`, version `1`, and digest
`e6f3c5a36377a0402d2ef48b8a535c298b06911953ef4741bc281e0fc8cb1a93`.
The recipe body and the composite Definition are separate artifacts. Serialize
the composite as compact JSON with recursively sorted keys and no trailing
newline. Omit `additional_permission_digests` when empty. Retain the composite
under the matching adapter ref with artifact kind `Definition`.

The production executor requires a headless container offer with provider
`openai` and one ChatGPT subscription login of kind `opencode_chatgpt_auth`.
Use the existing `MaterialDelivery` envelope with a schema-1 `MaterialLease`.
Return the raw OpenCode `auth.json` as `application/octet-stream` with
`aq-material-delivery` and the stored login version as a decimal integer in
`aq-material-version`. The body is capped at 64 KiB and has one top-level
`openai` object with `type` set to `oauth`. It carries `access`, `refresh`,
and `accountId` as nonempty ASCII graphic strings of at most 16 KiB each.
`expires` is a positive integer timestamp in epoch milliseconds.
`enterpriseUrl` may be absent or null. Other fields and providers are refused.

The node installs the login in the sandbox private home. After stop, it sends
refreshed bytes for the same `accountId` and a strictly later `expires` to
`POST /v1/worker/profiled/material/refresh`. The base64url (unpadded)
`aq-material-refresh` header carries schema version 1, `operation_id`,
`identity`, `binding`, `lease_id`, `base_version`, and `content_digest`.
The server stores the next version if the leased base is current.

Server main `262be12e` has the adapter in its harness catalog. It still needs
the docker-local result startup row and versioned OpenCode subscription
issuance and write-back in aq-server task
`5d1e2f30-8a4b-4c6d-9e01-20261208a287`.

For a node using controller configuration, the `template_allowlist` block
controls template advertisement. Set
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
