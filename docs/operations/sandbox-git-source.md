# Read-only Git history and PostgreSQL 17 for hosted tasks

## Hosted declaration

1. Before admission, declare an effective PostgreSQL task need. The explicit
   task API is `task.needs.set` with `needs: [{"service":"postgres"}]`.
   A project default must supply the same effective need before admission so
   placement can select a node with the required environment.
2. For read-only Git, the hosted server must set `read_only_git: true` in
   the frozen supplemental workspace plan and `workspace_required: true` on
   the offer. Git alone also requires `workspace_required: true`. The worker
   derives the launch intent and per-attempt `sandbox-harness` config from
   that plan. An omitted `read_only_git` defaults to `false`.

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
hold. A live attempt also requires the server revision with those defaults.

## Source and limits

`/aq/work` contains the Home files. Read-only Git history is a separate bare
repository at `/aq/git-source`. The driver requires a native node Git worktree
for Home and a worker-to-daemon `workspace_bind_paths` mapping. It validates
the worktree record, attempt, grant and full commit IDs. A fresh bare repository
contains only `refs/heads/head` (attempt start), `refs/heads/base` (frozen grant
base) and their reachable objects. The driver checks connectivity against the
new pack.
It copies no node configuration, hooks, alternates, remotes or credentials.

The driver stages the source in its private directory and binds only the
snapshot at `/aq/git-source` with `ReadOnly: true`. The generated repository
also hides all refs from receive-pack. Git has no authority to push to the
node or central repository. The snapshot stays outside the work volume and
copy-back. The launch owner removes it with the driver directory.

The pack reader stops at the remaining byte budget plus one byte, killing
and reaping an oversized producer. The snapshot's metadata, pack and index
share `max_workspace_bytes` with approved project snapshots, Home and
writable siblings. Missing history or an oversized required source refuses
launch. Home still excludes `.git`. The optional `/aq/main` view uses only
the bytes left over, with or without Git enabled.

Inside the sandbox, compare the pinned revisions with

```sh
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source diff base head
```

## Verify one AQ Server attempt

1. Before starting the attempt, record the deployed server and worker revisions
   and the eligible node and boot. Follow [task-postgres.md](task-postgres.md)
   to confirm a multi-UID rootless DockerLocal/Podman node, a worker built with
   `project_environments`, and the current admitted `postgres17-canary@2`
   definition and OCI digest. Confirm that exact digest is ready on the same
   node and boot and present in its image store. Also confirm native Git Home
   and `workspace_bind_paths` for the offered profile.
2. Use a worker revision that logs `read_only_git` and capture the
   `workspace service provisioning` journal line for the same `attempt_id`.
   Expect `workspace_required=true`, `read_only_git=true`,
   `services=[{"service":"postgres"}]`, `backend="docker_local"`,
   `postgres_gate=true` and `postgres="pending_gate"`. This line records the
   frozen request and launch decision. Capture the runner's
   `task PostgreSQL ready` output and verify SQL inside that attempt.
3. Take the full expected head and base from the attempt's frozen Home grant
   and start record. Inside the sandbox, run the worker script matching the
   deployed worker revision with those IDs and the approved verifier command.
   Keep the command, exit status and output with the journal line.

```sh
scripts/verify-sandbox-git-postgres.sh "$EXPECTED_HEAD" "$EXPECTED_BASE" -- VERIFIER [ARGS...]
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
