# Read-only Git history and PostgreSQL 17 for hosted tasks

## Home history on standard workers

Git-enabled DockerLocal workers with workspace bind paths send
`AQ-Git-History: 1` on the offer poll and Home grant request. AQ can supply
history on a standard worker without PostgreSQL. An existing task opt-out
remains effective. Explicit history requirements, named branch requests
and the hosted PostgreSQL default require a complete source. For automatic
history, if the pack is incomplete or leaves too little room for the task,
the worker logs the problem, tells the agent and launches with the files.
The worker never substitutes the shared cache.

A task label such as `git-branch:release/foo` requests a specific branch.
The repository binding must allow `refs/heads/release/foo`. A current server
pins its commit and retention handle for the attempt. Only the trusted node
can fetch it. Inspect `requested/release/foo` in the offline repository.
An unrequested branch stays private even if the node has fetched it for a
different task.

For a write-enabled Home checkout with the commit channel, first check
whether `main` is already an ancestor of `prepared` (or `head` when there
is no `prepared`). If integration is needed, prepare the merge in a
temporary clone before starting edits. Start at the same task revision,
merge the pinned target and resolve conflicts. Synchronize the complete
resolved tree into `/aq/work`, including deletions and excluding `.git`.
Record it before making unrelated changes.

```sh
curl --fail-with-body -sS --unix-socket /aq/channel/aq.sock \
  -H 'Content-Type: application/json' \
  -d '{"message":"Merge default branch","merge":"main"}' \
  http://aq/v1/agent/workspace/commits
```

Use the exact alias `requested/release/foo` for a requested branch.
The node needs Git with `merge-tree --write-tree` support. It verifies
clean paths against the merge, checks conflict markers and records both
parents. Repeat submissions of the same resolved tree are safe. The
offline repository remains a snapshot of launch time. Keep the temporary
clone in sync if you record more checkpoints. Run the affected tests after
integration and use normal result delivery.

## Hosted declaration

1. Before admission, declare an effective PostgreSQL task need. The explicit
   task API is `task.needs.set` with `needs: [{"service":"postgres"}]`.
   A project default must supply the same effective need before admission so
   placement can select a node with the required environment.
2. For read-only Git, the hosted server must use Git delivery for the task's
   Home so the worker receives the native Git grant and opens an attempt
   worktree. The server must set `read_only_git: true` in the frozen
   supplemental workspace plan and `workspace_required: true` on the offer.
   Git alone also requires `workspace_required: true`. The worker derives
   the launch intent and per-attempt `sandbox-harness` config from that plan.
   An omitted `read_only_git` defaults to `false`.

For both resources and no sibling workspace grants, the frozen supplemental
plan is

```json
{
  "workspaces": [],
  "read_only_git": true,
  "services": [{"service": "postgres"}]
}
```

AQ Server project defaults, offer sealing and the admission hold for missing
eligible capacity belong to AQ Server companion task
`bf6b7d9e-d08c-4eaf-8d2b-6c7a8f9b0db6` (handoff comment `150b0758`). The
companion handoff reports tests for the default, its override and the typed
hold. The server owns the `[projects.hosted_git_postgres_nodes]` node-to-boot
map. The operator must approve the AQ Server project binding and enter the
qualified desktop node and its registered boot in that server policy.

## Qualify the worker profile

1. Use the desktop's hosted spec 0007 DockerLocal worker with the
   `project_environments` build feature and a rootless Podman UID map
   covering both the runner (10001) and the PostgreSQL account (10002).
2. Install the enrolled native template with its top-level `node_git`
   configuration on the profile that will receive the offer. The hosted
   installer sets `node_git.repositories` to the profile's
   `state/node-git` directory. Verify the task's Git-delivery grant creates
   the attempt worktree in the slot before launch. The Git snapshot staging
   reads that worktree's record to find the pinned start and base commits.
3. Check `executor.settings.host.docker_local.workspace_bind_paths` in the
   installed profile's `native.json`. For the host service, the installer
   uses the same absolute path as both `worker_root` and `daemon_root`.
   It uses the private `state_root` from
   `service.toml`, or the profile's XDG state path by default. For a direct
   configuration, set the two absolute prefixes to the same private tree as
   seen by the worker and daemon. The driver's staging directory must be
   below the mapped worker root. For a container worker, see the
   [`/state` mapping setup](install-worker.md#related-project-workspaces).
4. Obtain operator approval for `postgres17-canary@2` on AQ Server and use the
   [PostgreSQL operator procedure](task-postgres.md#operator-steps-production-the-host-operator-owns-each-one).
   Record the current admitted definition and OCI digest, the ready inventory
   for that exact registered node and boot, and the image store digest.
   Confirm that the ready inventory and image store contain the admitted OCI
   digest and that the server policy names that node and boot. After a new
   boot, check ready inventory again and refresh the server entry for that boot.

## Source and limits

`/aq/work` contains the Home files. Read-only Git history is a separate bare
repository at `/aq/git-source`. The driver requires a native node Git worktree
for Home and a worker-to-daemon `workspace_bind_paths` mapping. It validates
the worktree record, attempt, grant and full commit IDs. A fresh bare repository
exposes `head` (the task commit before preparation) and `base` (the frozen grant
base). When available, `main` names the revision supplied at `/aq/main` and
`prepared` names the task commit after the worker updated it from main.
Use `git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared`
to check ancestry when both refs exist. A merge commit can still contain
conflict markers, so check the paths in the checkout note as well.
The driver packs only objects reachable from these pins and verifies connectivity.
It copies no node configuration, hooks, alternates, remotes or credentials.

The driver stages the source in its private directory and binds only the
snapshot at `/aq/git-source` with `ReadOnly: true`. The generated repository
also hides all refs from receive-pack. Git has no authority to push to the
node or central repository. The snapshot stays outside the work volume and
copy-back. The launch owner removes it with the driver directory.

The worker streams the pinned pack into private temporary storage and verifies
its exact refs and connectivity before exposing the snapshot. Workspace size
does not share a fixed `max_workspace_bytes` allowance with history. Missing
required history still refuses launch, and optional history may be omitted if
staging fails. Home still excludes `.git`; the optional `/aq/main` view is
streamed separately and stays input-only. See [workspace transfers](workspace-transfers.md).

Inside the sandbox, compare the pinned revisions with

```sh
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source diff base head
```

## Verify one AQ Server attempt

1. Before starting the attempt, qualify the profile as above and record the
   deployed server and worker revisions, eligible node and boot, and admitted
   and ready OCI digest.
2. Use a worker revision that logs `read_only_git` and capture the
   `workspace service provisioning` journal line for the same `attempt_id`.
   Expect `workspace_required=true`, `read_only_git=true`,
   `services=[{"service":"postgres"}]`, `backend="docker_local"`,
   `postgres_gate=true` and `postgres="pending_gate"`. This line records the
   frozen request and launch decision. Capture the runner's
   `task PostgreSQL ready` output and verify SQL inside that attempt.
3. Take the full expected head and base from the attempt's frozen Home grant
   and start record. Make `scripts/verify-sandbox-git-postgres.sh` from the
   deployed aq-worker revision available in the AQ Server sandbox through
   approved source delivery. Set `VERIFIER_SCRIPT` to that delivered file
   and run it with those IDs and the approved verifier command. Keep the
   script revision and SHA-256, command, exit status and output with the
   journal line and node/boot and digest evidence.

```sh
bash "$VERIFIER_SCRIPT" "$EXPECTED_HEAD" "$EXPECTED_BASE" -- VERIFIER [ARGS...]
```

The verifier checks the exact refs, repository integrity, read-only mount and
ref write refusal, mapped UIDs and cluster ownership. It queries PostgreSQL 17
with `SHOW server_version_num` and `SELECT 1`, clones into a temporary checkout,
checks push refusal and returns the verifier command's status at the detached
head. The provisioning line and verifier output together identify the request
and the observed sandbox resources.

## Historical AQ Server #732 verifier

Decision 1120 deferred the original live multi-UID PostgreSQL 17 run and the
exact AQ Server #732 verifier. The original sandbox mapped only UID 0 and its
eligible workers did not advertise the required template. The historical canary
digest was `sha256:c98986ae16192f8e74589c8e65b45542dc99c028cb5c0d346ab83377ac1d6629`.
The sibling snapshot request at `ea769dcd64f9fe1a7395e7eb31d5e97bb51a7914` returned HTTP 422
(`invalid_request`, operation `24216efb-cc5a-4553-99cf-6969827e012b`).
These pins apply to the #732 verifier only.

```sh
scripts/verify-sandbox-git-postgres.sh \
  dc34104406a3ac9bc1b17373e8293fa08766a412 \
  24b055a38d5facace7cfc6fcd49b22bf37cee030 -- VERIFIER [ARGS...]
```

## Checks from the original worker change

The archive tests use real local Git repositories for object isolation,
pinning, missing history, byte bounds, cloning and push refusal. Shell
fixtures exercise the PostgreSQL readiness gate. The Docker API double
checks the read-only bind and PostgreSQL gate in one create request, plus
the default launch and copy bounds. These checks leave actual mount write
refusal and live SQL to the operator run.

Against the runner's read-only `/aq/main` at
`554d4b92f9c4748c717248100d038cc75d995fe5`,
`python3 scripts/build-budget.py --base-dir /aq/main` exited 0 with
65,290 of 65,292 worker library lines and 105 of 105 integration binaries.

## Agent-channel access

Worker-injected guidance supports attempts without an installed aq CLI. The
agent channel is a Unix socket, with `AQ_CHANNEL` in `unix:/path/to/socket`
form. Discover the commands granted to this attempt without credentials:

```sh
curl --fail-with-body --silent --show-error \
  --unix-socket "${AQ_CHANNEL#unix:}" http://aq/api/v1/commands
```

Invoke a discovered command by POSTing its JSON parameters to
`http://aq/api/v1/commands/<command>` over the same socket, with
`Content-Type: application/json`. The channel supplies the attempt identity
and enforces its grants. If the aq CLI is installed, `aq commands` uses this
same channel.

The Docker runtime bundle installs the source-pinned aqv2 input as
`/opt/aq/bin/aq`; the standalone native runtime does not yet package it.
`packaging/sandbox/pins.json` records a static build from aq-server source,
not a published release asset. This change uses the task's instruction fallback
for native installations rather than asserting that a release is shipped.
Node rollout remains the owner's responsibility.

On 2026-12-25, the runner started attempt
`fe584616-a2e5-58d8-9b4c-b1c6496648e5` for the CLI packaging task with profile
`native/84f10cfe36573bc7a943d62192d705699bd0c0fecfe99eec735c66310efbe112`.
The following checks ran inside that sandbox:

- `/opt/aq/bin/aq whoami --json`: exit 0; reported the attempt and native profile above.
- `/opt/aq/bin/aq commands`: exit 0; reported `principal: agent` and the granted commands.
- The curl discovery command above: exit 0; returned JSON with `principal`,
  `commands` and `api_version`.
- POST `{}` to `/api/v1/commands/whoami` through the same socket: exit 0;
  returned that attempt's identity.

This is evidence for the current native attempt's CLI and channel access.
Building and qualifying a new native installation remains separate. No node
drain, restart or rollout was performed.
