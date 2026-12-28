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
    {"requirement": "toolchain", "path": "/opt/aq-rust/public-crates.tar"}
  ]
}
```

- `toolchain`: the path must exist in the attempt's view of the template image (a
  directory or file), as the probe sees it (see [What the worker does](#what-the-worker-does)).
- `container_runtime`: the path must be an executable file in that view. It must be
  an executable **inside the image (or a mount) that real attempts use**. The host's
  `podman_executable` (`/usr/bin/podman` in the node service config and its tests) is
  the worker's own runtime on the host. It is not evidence that the image contains
  podman. Today no attempt sandbox has a container runtime (see below), so
  `aq-ms1-docker-local-claude` declares none.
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
toolchain `/opt/aq-rust` and toolchain `/opt/aq-rust/public-crates.tar`. The schema has
no separate cargo cache kind. The offline crate registry is
`/opt/aq-rust/public-crates.tar`; the sandbox's `cargo` wrapper unpacks it into
`CARGO_HOME` on first use. `toolchain` covers it ("a toolchain or cache").

How attempts get these paths today (2026-12-28):

- **`/opt/aq-rust` comes from the sandbox daemon, not from the worker.** In a working
  docker-local attempt, `/opt/aq-rust/sdk` and `/opt/aq-rust/public-crates.tar` are
  read-only binds of host directories. So are `/opt/rust/bin/{cargo,rustc,…}` and
  `/usr/local/bin/{cc,ld,…}`. They are not in the image. None of them is in the
  worker's create body (`policy::create_body`). That body mounts only the work volume,
  the selected mount aliases, the channel, the checkpoint worker (`/opt/aq/bin/aq-worker`),
  the harness bundle (`/opt/aq/harnesses/<name>`), the transcript directory, the
  read-only sources and the build cache. So the daemon adds them itself (for example,
  the `volumes` of its `containers.conf`). `scripts/sandbox-daemon/aq-sandbox-podman.sh`
  writes no volumes, so a node whose daemon was set up only by that script has no
  `/opt/aq-rust`. The probe is created through the same daemon socket with the same
  API call. A daemon that adds the binds to every container adds them to the probe too.
  Step 1 checks that on the node.
- **Mount aliases do not supply them.** No attempt selects a mount alias. Both
  production create paths build their request with `CreateRequest::new`: the docker-local
  attempt path `sandbox_driver::DriverConfig::create_request` (it uses
  `policy::attempt_mount_aliases()`, which is empty) and `controller::reservation`.
  An alias target must also be under `/aq/` (`DockerLocalConfig::validate`).
- **No container runtime.** An attempt sandbox gets no runtime executable and no
  daemon socket. The create body has `"Env": []`, mounts no runtime, and the
  configuration refuses an alias that exposes a daemon socket
  (`exposes_daemon_socket`). A working Rust attempt has no `podman`, `docker`, `runc`
  or `crun` and no `DOCKER_HOST` or socket. A `container_runtime` declaration would
  therefore drain every node. Declare one only after a template image ships a runtime
  that attempts can use.

1. **Check the declaration on a node that builds, with the probe's own request.**
   Choose a node whose `aq-ms1-docker-local-claude` attempts build Rust today. As
   its service user, send the sandbox daemon the create request the worker's probe
   sends. Use the same image, the same mounts (none: attempts select no mount alias),
   no network and a read-only root. Then compare the mounts the daemon gave it with
   a real attempt's. Take `SOCKET` and `IMAGE` from
   `.executor.settings.host.docker_local.socket` and `.templates[0].image` of the
   profile's `native.json`:
   ```sh
   api() { curl -sS --unix-socket "$SOCKET" -H 'Content-Type: application/json' "$@"; }
   d=http://d/v1.44/containers
   api -X POST "$d/create?name=aq-requirements-check" -d "$(jq -n --arg image "$IMAGE" '{
     Image: $image, Entrypoint: ["/bin/sh", "-c"], Env: [], Labels: {},
     Cmd: ["test -e /opt/aq-rust && test -e /opt/aq-rust/public-crates.tar"],
     HostConfig: {Mounts: [], ReadonlyRootfs: true, NetworkMode: "none",
       CapDrop: ["ALL"], SecurityOpt: ["no-new-privileges"], Memory: 67108864, PidsLimit: 16}}')"
   api -X POST "$d/aq-requirements-check/start"
   api -X POST "$d/aq-requirements-check/wait?condition=not-running"   # {"StatusCode":0}
   api "$d/aq-requirements-check/json" | jq '[.Mounts[] | select(.Destination | startswith("/opt/aq-rust"))]'
   api -X DELETE "$d/aq-requirements-check?force=true&v=true"
   ```
   The `wait` reply must be `"StatusCode":0`. The `/opt/aq-rust` mounts it lists must
   match those of a running attempt on the same node: run the same `jq` on
   `api "$d/<attempt container>/json"`, where the attempt container is named
   `aq-<node>-<attempt>`. **If step 1 fails on a node whose Rust attempts succeed
   today, the declaration is wrong (or the probe does not see what attempts see): do
   not roll out.** A wrong path drains every node that has the declaration.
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
no network, a read-only root and no environment variables. Its only mounts are
the launch mounts that could supply a declared path to a real attempt: the mount
aliases an attempt selects (`policy::requirement_probe_mounts`, with the same
`policy::attempt_mount_aliases()` the attempt path uses), all read-only. Attempts
select none today, so the probe sends no mounts. Mounts the daemon adds to every
container reach it as they reach an attempt. The probe never adds the per-attempt
mounts (work volume, channel, transcript, read-only sources, build cache) or AQ's
own binaries (`/opt/aq/bin/aq-worker`, `/opt/aq/harnesses/<name>`). Do not declare
a path under those. The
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
  `environment_toolchain_missing_opt_aq_rust_public_crates_tar`. The code is at most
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
  `environment_toolchain_missing_opt_aq_rust_public_crates_tar`,
  `environment_requirements_template_missing` or `environment_requirements_unverified`.
- A node still on an older bundle has no declaration and is not checked. Its
  `worker_revision` (or bundle) differs from the published `install-manifest.json`.
  Update it before you count it as eligible.
- On a node in doubt, run `aq-worker service status` and the `jq` check above.
  The `jq` check must print the declaration.
