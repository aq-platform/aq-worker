# Enabling OpenCode on a docker-local node

For the separately tagged, opt-in slim runtime, see [staged slim validation](slim-sandbox.md). The default and its legacy compatibility path remain unchanged.

OpenCode 1.19.6 (`aq_worker::native::adapter::opencode::OPENCODE_CLI_VERSION`)
is pinned and installed in the docker-local runtime bundle like Codex and Claude
Code. A node advertises it to the server only when the node's configuration
opts in, so the server never offers an OpenCode attempt to a node that has not
been set up for it.

## What the template contains

- Pin: `crates/aq-harness-catalog/harness-catalog.json` supplies
  `packaging/sandbox/pins.json` `inputs.opencode` through catalog materialization:
  the npm tarball
  `opencode-linux-x64-1.19.6.tgz` (`archive_sha256`) and its member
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
lists `"opencode": "1.19.6"` in its allowlist entry's `harness_versions`,
beside `codex` and `claude`.

## Turning it on for a node

For a native service node, add `executor.settings.opencode` to the
`claude-docker-local-result-local-v1` executor in `native.json`.

| Key | Installer value |
| --- | --- |
| `adapter` | `ArtifactRef` with ID `aq.opencode-result-local-adapter`, the catalog revision, and the SHA-256 of the canonical adapter Definition bytes. |
| `environment` | Exact `ArtifactRef` shared by the Definition, the installed result client, and the offer's `harness.environment`. |
| `composite_definition` | Absolute canonical path to the owner-owned 0600 file containing the adapter Definition. |
| `executable` | `/opt/aq/bin/opencode` in the pinned template image. |

The adapter Definition uses schema version 1 and profile
`opencode-docker-local-result-local-v1`. Its `runtime` must equal
`native.json`'s `runtime.runtime`. It carries `environment`, the
`client_manifest` ref (ID `aq.agent-result-client-installation`), the
`client_executable` ref, a `permission_digest`, and `reserved_client_bytes`
of 67108864. Use the `contract` and `opencode_recipe` from
`aq-worker ms1-definitions`. The recipe has ID
`aq.opencode-docker-local-result-local-recipe`, version `1`, and digest
`dc9fb49a0915b5b85593bdd2fc5924e5306edd0cfccdcbd0456bbd6b9a6a39d0`.
The recipe body and the composite Definition are separate artifacts. Serialize
the composite as compact JSON with recursively sorted keys and no trailing
newline. Omit `additional_permission_digests` when empty. Retain the composite
under the matching adapter ref with artifact kind `Definition`.

`executor.settings.opencode` also chooses the model routes. Each is off unless
set. Enable at least one of `ollama` and `subscription` for preflight.

| Key | Route |
| --- | --- |
| `ollama` | Provider `ollama`: the node's Ollama endpoint, `"<ipv4>:<port>"`. See [Enabling the Ollama route](#enabling-the-ollama-route-on-one-node). |
| `magnitude` | Optional loopback endpoint for Magnitude models alongside Ollama. See [Adding Magnitude](#adding-magnitude-to-a-local-opencode-worker). |
| `subscription` | `true`: provider `openai` with a leased ChatGPT subscription login (below). Absent or `false`: an `openai` offer is refused before a sandbox exists. |

On the subscription route the production executor requires a headless container
offer with provider `openai` and one ChatGPT subscription login of kind
`opencode_chatgpt_auth`.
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
  exactly `1.19.6`; any other version refuses the configuration, so the node
  never offers a version the I3 recipe does not admit.

## Enabling the Ollama route on one node

OpenCode can run against a local Ollama server with no credential at all. The
owner enabled it on the desktop node only (2026-12-11); every other node leaves
`ollama` unset and so never advertises or runs it.

1. Ollama listens where the node's driver process can reach it, on loopback or
   link-local only. The default `127.0.0.1:11434` is enough: the node relays to
   it, so Ollama needs no other listener and no host port is opened for the
   sandbox. Pull a tool-capable model, for example `qwen3.5:9b`.
2. In `native.json`, add the endpoint to the OpenCode settings and leave
   `subscription` out:

   ```json
   "opencode": {
     "adapter": {"id": "aq.opencode-result-local-adapter", "version": "…", "digest": "…"},
     "environment": {"id": "…", "version": "…", "digest": "…"},
     "composite_definition": "/etc/aq/opencode-adapter.json",
     "executable": "/opt/aq/bin/opencode",
     "ollama": "127.0.0.1:11434"
   }
   ```

   A name (`localhost`), a routable address, or port 0 is refused at load.
3. Use the matching installation path.

   - For provider records, register a machine-local Ollama endpoint with
     credential kind `none`. Use the generated OpenCode adapter Definition
     for the node's exact runtime and environment. Add its harness
     qualification to `harness_qualifications`. The node installs the pinned
     OpenCode bundle and launches `/opt/aq/harnesses/opencode/opencode`.
   - For a pinned template, enable `template_allowlist.opencode`. Put the
     OpenCode qualification under `template_harness_qualifications.opencode`
     and the following transport reference under
     `template_harness_qualifications.opencode-ollama`.

     ```json
     {"id":"opencode-ollama","version":"1","digest":"9f02f0a084d0156dd3b8d112152a38be3ec75c9d9bf0d7962c8dbb15726f0f1c"}
     ```

4. Run `aq-worker check-native` with the service's worker and native
   configurations. Drain the machine, wait for idle slots, restart and check
   fresh node inventory before restoring admission. Confirm that
   `qualifications` contains the OpenCode CLI qualification and the separate
   `template_harness_qualifications` map contains the Ollama reference.
   `ollama_models` contains local names with completion and tool support
   from `/api/tags` and `/api/show`. Empty results block Ollama placement.
   A configured local route keeps the OpenAI route disabled when Ollama
   goes offline.

Each local attempt uses the following setup.

- The preparation lease binds the local endpoint record and the digest of
  the public empty JSON store. It has purpose `local-endpoint` and carries
  only the two bytes `{}`.
- The offer names provider `ollama` and no credential requirement; an `ollama`
  offer that asks for a credential is refused. No login is leased and none is
  written back. The runner's private material is the empty credential store
  `{}`, so OpenCode's `auth.json` holds no login.
- `opencode.json` enables only the `ollama` provider at
  `http://127.0.0.1:11434/v1`, the sandbox's own loopback.
- Before the fixed runner, the sandbox command starts a bridge (the template's
  `/opt/aq/node/bin/node`) listening on the sandbox's `127.0.0.1:11434`. It
  relays each connection to `ollama.sock` in the attempt's transcript mount
  (`/aq/home/opencode/events`). If the socket is missing or the bridge does not
  listen, the runner exits 94 before OpenCode starts.
- The node driver owns `ollama.sock` (0600, in the owner-only transcript
  directory) and connects each stream only to the configured endpoint. The
  relay ends with the driver.

The recipe Definition (`opencode_recipe` digest above) is unchanged. Its
`login_delivery` still names the ChatGPT login of the subscription route.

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
# prints 1.19.6
```

## Adding Magnitude to a local OpenCode worker

Upgrade the server to a version that understands the `opencode-magnitude`
qualification before enabling this option. Keep the existing OpenCode
provider record, installed bundle and Ollama setting. Add a separate IPv4
loopback address for Magnitude in `executor.settings.opencode`.

```json
{
  "ollama": "127.0.0.1:11434",
  "magnitude": "127.0.0.1:10100"
}
```

Provider-record nodes advertise both transport qualifications automatically.
On pinned templates, keep the Ollama reference and add this value under
`template_harness_qualifications.opencode-magnitude`.

```json
{"id":"opencode-magnitude","version":"1","digest":"d87784a375bcfa1b250dd508ef2ea994e7c0d5330e684de8ebeee75693cabc48"}
```

Check that `GET /inference/v1/models` on the configured address returns the
installed model with `owned_by` equal to `magnitude` and both `tools` and
`tool_choice` in `supported_parameters`. The worker probes this independently
of Ollama. It advertises eligible model IDs with a `magnitude/` prefix in the
existing authenticated `ollama_models` list. For example, select
`magnitude/hf:magnitudedev/Qwen4-35B-A3B-GGUF/NVFP4/Qwen4-35B-A3B-NVFP4-00001-of-00002.gguf`.
Existing Ollama selections keep their bare model name in the inventory.

Run the same preflight, drain and inventory checks described above. Verify
both qualifications and the full model ID on the fresh registration. Removing
the optional setting and its pinned template qualification disables the route.
A failed discovery suppresses models on that endpoint. A Magnitude selection
can never switch to Ollama or a subscription if the model becomes unavailable.

The AQ offer uses the same credential-free local OpenCode transport. For a
Magnitude selection the sandbox enables only the private `magnitude` provider
at `http://127.0.0.1:11434/inference/v1`. The node forwards only chat
completions for the exact selected model and strips sandbox request headers.
OpenCode waits up to 30 minutes for response headers or the next stream chunk
during local model preparation. AQ's task deadline still applies.
