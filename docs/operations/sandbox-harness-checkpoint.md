# Docker-local harness checkpoint release handoff

On main at `0e635c87c0cfabbef8e36aa5458042134ca18344`, sandbox image packaging
built `aq-worker` from the template builder's pinned source archive and
installed it at `/opt/aq/bin/aq-worker`. Neither native driver mounted a
replacement. The channel-enabled Claude runner prepended `/opt/aq/bin` in
its staged environment. The Codex recipe put the same directory first in its
shell tool environment. The shared runner note named the absolute path
`/opt/aq/bin/aq-worker`.

In the pinned task's sandbox, `command -v aq-worker` returned
`/opt/aq/bin/aq-worker`, `/opt/aq/bin/aq-worker --version` printed
`aq-worker 0.5.1`, and `/opt/aq/bin/aq-worker harness-checkpoint --help` exited
with an unrecognized-subcommand error. `/opt/aq/source.json` identified the
sandbox runner source as `c2b17674e7f463f5cde5bcf120a331859b65ef58`.
`sha256sum /opt/aq/bin/aq-worker` returned
`8eedf4798137454c0f19554fa39117e76431211ee45edcde084d1dd50e42220c`, matching
`/opt/aq/manifest.json`. The incident report gives the host revision on both
nodes as `0.5.1+63d07072`. The template evidence came from this task session.
The failing RM attempt's container and the nodes' installed binaries were
unavailable for direct inspection here.

The native worker now checks the offered template in a credential-free
container before reserving an attempt. It mounts the single installed worker
file read-only at `/opt/aq/bin/aq-worker` and verifies the resolved path, the
SHA-256 of the installed file and `harness-checkpoint --help`. The actual
Claude and Codex containers use the same bind and repeat the check before
launching the harness. A readiness failure logs the attempt ID and records a
slot readiness reason visible in `aq-worker service status`.

## Provider-records sandbox smoke, 2026-12-12

The `ci-image` build used `project_environments,provider_records`. The worker
SHA-256 was `e807888ec857da675a06c12e99fc373133403fc087ae9371f903aa6ad6d3ca6b`.
The Codex 0.177.3, Antigravity 1.5.25 and OpenCode 1.18.35 vendor archives and
extracted executables matched the catalog's SHA-256 pins. In the task's sandbox,
the checkpoint guard used a temporary executable path and passed the candidate's
digest and `harness-checkpoint --help` checks. The bundle guard passed for both
agent processes. Codex emitted `turn.started` and Antigravity emitted `init`
against an unused loopback endpoint.

This records process startup in the task sandbox with temporary paths. The
worker and bundle bind mounts and the full node launch remain unverified here
because the task sandbox has no dedicated daemon socket. Capture that output
using [the provider-records rollout smoke](install-service.md#deploy-the-provider-records-worker).

## Post-release check on both nodes

1. On desktop `863c386e` and laptop `54cc300b`, record the active worker's
   version and SHA-256 with the following commands, run as the service user.

   ```sh
   "$HOME/.local/share/agent-q/runtime/aq-worker" --version
   sha256sum "$HOME/.local/share/agent-q/runtime/aq-worker"
   ```

2. Schedule an RM-style checkpoint verification task on each node with the
   ordinary channel-enabled native launch. Include the desktop Codex path
   from RM attempt `799b8627` and exercise Claude on the laptop. Have the
   agent run these commands using its normal shell tool and retain the output
   with the node and attempt IDs. The expected path is
   `/opt/aq/bin/aq-worker`, both revision measurements match step 1, and
   help exits zero.

   ```sh
   command -v aq-worker
   aq-worker --version
   sha256sum /opt/aq/bin/aq-worker
   aq-worker harness-checkpoint --help
   ```

3. Have each agent register an owner question and keep that wait open. Set
   `wait_id` to the returned UUID. Run the following from the agent shell with
   the actual summary and any retained references or unresolved operation IDs.

   ```sh
   printf '%s\n' '{"text":"Verified the installed sandbox worker. Awaiting the owner answer to the registered qualification question.","context_references":[],"pending_operation_ids":[]}' |
     aq-worker harness-checkpoint --wait-id "$wait_id"
   ```

   Before a checkpoint request, confirm the command exits zero and prints
   `No checkpoint requested for this wait.`. When the worker requests a
   checkpoint for that same wait, repeat the command and confirm it prints
   `Checkpoint accepted by the worker. Waiting for suspension.`. Keep the
   accepted tool call open. The owner-driven end-to-end request and park
   verification also requires task `873b66e9`.
