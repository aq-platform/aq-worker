# Environment requirements of a node's copy

Two nodes can advertise the same environment on the same worker build and still
hold different copies of it. On 2026-12-28 desktop `863c386e` ran attempts of
`aq-ms1-docker-local-claude` in a sandbox without `/opt/aq-rust` and without a
container runtime, so every Rust attempt placed there was wasted. A worker now
checks its own copy before it takes work of an environment.

## Declaring requirements

The docker-local executor settings of the native template (`native.json`,
`executor.settings.host.docker_local`) list what each environment id needs:

```json
"environment_requirements": {
  "aq-ms1-docker-local-claude": [
    {"requirement": "toolchain", "path": "/opt/aq-rust"},
    {"requirement": "container_runtime", "path": "/usr/bin/podman"}
  ]
}
```

- `toolchain`: the path must exist in the template image (a directory or file).
- `container_runtime`: the path must be an executable file in the template image.
- A node declares at most 16 environments with 1 to 16 requirements each. Paths
  are plain absolute paths of at most 255 bytes. The worker refuses a template
  that breaks these rules when it loads it.

The worker checks the requirements of every environment id its executor serves
(`settings.environment` and the Codex, OpenCode and Antigravity environments).
An environment without an entry is not probed, so templates that declare
nothing behave as before.

## Rolling out a declaration to the fleet

Nodes get their `native.json` from the install bundle. A full build of the bundle
copies the host `native_template` (the file the service TOML names). A restage with
`--base-bundle` keeps the base bundle's `native.json` byte for byte. A declaration
reaches the fleet only after it is in the host template or in a restaged bundle.
The declaration for `aq-ms1-docker-local-claude` is in
[`packaging/service/environment-requirements.json`](../../packaging/service/environment-requirements.json):
toolchain `/opt/aq-rust` and container runtime `/usr/bin/podman`. The schema has no
separate cargo cache kind. The offline crate registry lives under `/opt/aq-rust`.

1. **Check the declaration on a node that builds.** Choose a node whose
   `aq-ms1-docker-local-claude` attempts build Rust. As its service user, run the
   template image the bundle names through the profile's sandbox socket, as the
   worker's probe does:
   `podman --remote --url unix://SOCKET run --rm --network none --read-only
   --entrypoint /bin/sh IMAGE -c 'test -e /opt/aq-rust && test -x /usr/bin/podman'`.
   Take `SOCKET` and `IMAGE` from `.executor.settings.host.docker_local.socket` and
   `.templates[0].image` of the profile's `native.json`. If the command fails on
   a node that builds, the declared path is wrong. Fix the file before rollout,
   because a wrong path drains every node.
2. **Add the declaration to the host `native_template`.** On the server host, edit
   the file that the active service TOML's `native_template` names. Merge the
   file's object into `.executor.settings.host.docker_local.environment_requirements`,
   keeping any other environments already there:
   ```sh
   jq --slurpfile declared packaging/service/environment-requirements.json \
     '.executor.settings.host.docker_local.environment_requirements += $declared[0]' \
     NATIVE_TEMPLATE > NATIVE_TEMPLATE.next && mv NATIVE_TEMPLATE.next NATIVE_TEMPLATE
   ```
   Every later full build (`--runtime --service --podman`) carries it. Equivalently,
   pass `--environment-requirements packaging/service/environment-requirements.json`
   to that build.
3. **Publish a bundle that carries it now.** Restage the bundle that is being served
   with `--base-bundle "$GATEWAY/install/$BASE_BUNDLE_SHA256.tar.gz"
   --environment-requirements packaging/service/environment-requirements.json`.
   The other restage options are unchanged. Like `--max-workspace-bytes` and
   `--session-host`, this option is an exception to the byte-for-byte rule. The
   restaged `native.json` gets the declared environments' entries. The base's other
   environments keep theirs, and nothing else in the template changes.
   Without the option a restage keeps `native.json` byte for byte. Later
   worker-only restages of this bundle carry the declaration forward. The builder
   refuses, and publishes nothing, a declaration that the worker would refuse
   (unknown `requirement`, a path that is not plain absolute, more than 16
   environments or requirements).
4. **Update the nodes.** Roll the new bundle out as usual
   ([install-service.md](install-service.md)). Each node's receiver writes the
   bundle's `native.json`, including `environment_requirements`, to its profiles.
5. **Confirm eligibility** as described under
   [Confirming eligibility on the live fleet](#confirming-eligibility-on-the-live-fleet), then undrain machines
   that were held back (desktop) once they report no `environment_` deferral.

## What the worker does

The check starts one throwaway container of the launch template image. It has
no network, no mounts, a read-only root and no environment variables. The
container tests each path in order. The paths are passed as arguments, never as
shell text. If the image is absent, the worker pulls it once and probes again.

- **At worker start**, each slot probes when it begins admission.
- **On capability refresh**, the result stands for half the inventory TTL, and
  at least one idle poll. That is the interval at which the node renews the
  capabilities it reports. The next admission check after that probes again.
  When the host is fixed, the node becomes eligible at that check without a
  restart. A probe that could not run (a daemon error) is not recorded, so the
  next check tries again.
- **On `worker.capabilities.refresh`**, the node does not wait for that
  interval. The server sends the node's receiver a `capabilities_refresh_v1`
  job, which this receiver lists in `X-AQ-Receiver-Features`. The receiver
  leaves the operation id in each polling slot's `current/capabilities-refresh`.
  That slot's next idle poll reprobes the requirements, sends a fresh inventory
  and writes `current/capabilities-refreshed` (`<operation id>` and the
  deferral code, empty when the node admits). The receiver reports that code as
  `details.admission_deferral`. A requirement that is still missing keeps its
  typed code. A fixed host admits at once.
- **A missing requirement** defers sandbox admission. The slot does not poll for
  offers and reserves nothing. The deferral code names the requirement and its
  path, for example `environment_toolchain_missing_opt_aq_rust` or
  `environment_container_runtime_missing_usr_bin_podman`. The code is at most
  64 characters of `[a-z0-9_]`, as worker-machine/v1 requires. The worker log
  line has the exact path and environment id. The other codes are
  `environment_requirements_template_missing` (the image could not be pulled)
  and `environment_requirements_unverified` (the probe could not run).

The deferral uses the existing `sandbox_admission` path, so no server field is
added. Like any admission deferral it applies to the whole machine.

## Confirming eligibility on the live fleet

For `aq-ms1-docker-local-claude`:

1. Swarm or node view (capacity read): a node whose copy is incomplete shows
   `sandbox_admission_deferred` with no idle slots. Its machine report's
   `sandbox_admission.code` is `environment_<requirement>_missing_<path>`.
   An eligible node has no `sandbox_admission`, or a code that does not
   start with `environment_`.
2. On the node, as the service user, run `aq-worker service status`. Each
   deferred slot prints `waiting for sandbox readiness (automatic retry):
   environment_toolchain_missing_opt_aq_rust`. The service log has the matching
   line `environment aq-ms1-docker-local-claude: toolchain /opt/aq-rust is
   missing from this node's copy`.
3. After you fix the host, run `worker.capabilities.refresh`. Within half the
   inventory TTL, the slot line returns to `not held`, and the next machine
   report (every 15 s) no longer carries the deferral.

This applies only to a node whose installed `native.json` declares the
requirements. Check that with
`jq '.executor.settings.host.docker_local.environment_requirements' native.json`
in the profile's configuration directory.

After a rollout, a supervisor finds the eligible nodes for
`aq-ms1-docker-local-claude` like this:

- In the swarm or node view (capacity read), each node that advertises the
  environment and runs the new bundle's worker revision is in one of two groups.
  **Eligible**: no `sandbox_admission`, or a code that does not start with
  `environment_`, and idle slots counted. **Not eligible**: `sandbox_admission_deferred`
  with `sandbox_admission.code` `environment_toolchain_missing_opt_aq_rust`,
  `environment_container_runtime_missing_usr_bin_podman`,
  `environment_requirements_template_missing` or `environment_requirements_unverified`.
- A node still on an older bundle has no declaration and is not checked. Its
  `worker_revision` (or bundle) differs from the published `install-manifest.json`.
  Update it before you count it as eligible.
- On a node in doubt, run `aq-worker service status` and the `jq` check above.
  The `jq` check must print the declaration.
