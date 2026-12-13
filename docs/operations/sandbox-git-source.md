# Opt-in offline Git source with task PostgreSQL

A docker-local attempt can request Git history with `"read_only_git": true`
in its frozen supplemental workspace plan. The offer must set
`workspace_required` when the plan includes Git, even if no other resources
are requested. The native launcher records the decision in the launch intent
and passes it to the per-attempt `sandbox-harness` driver JSON. The flag defaults
to false in all three places. The server must supply the opt-in for a hosted
attempt. There is no change to node settings or the offer manifest.

For Git with a separately admitted PostgreSQL service, the plan is

```json
{
  "workspaces": [],
  "read_only_git": true,
  "services": [{"service": "postgres"}]
}
```

## Source and limits

The driver requires a node Git worktree for Home and a worker-to-daemon
`workspace_bind_paths` mapping. It validates the worktree record, attempt,
grant and full commit IDs. A fresh bare repository contains only
`refs/heads/head` (attempt start), `refs/heads/base` (frozen grant base) and
their reachable objects. The driver checks connectivity against the new pack.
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

## Deferred operator checks after merge

Decision 1120 defers **both live multi-UID PostgreSQL 17 provisioning and
the exact aq-server #732 verifier**. Neither worker advertised the required
template and this project allowed only `aq-ms1-docker-local-claude`. This
sandbox maps only UID 0 (`0 1000 1`) and has no Podman, pg_config or psql.

1. Follow [task-postgres.md](task-postgres.md) on a multi-UID rootless
   docker-local Podman node. Verify the currently admitted OCI digest of
   `postgres17-canary@2` against the same node and boot's ready set and image.
   The historical canary digest was
   `sha256:c98986ae16192f8e74589c8e65b45542dc99c028cb5c0d346ab83377ac1d6629`.
   Current admission and presence need independent evidence. The Git opt-in
   leaves the PostgreSQL service request, gate and image selection unchanged.
2. Use an aq-server attempt with the exact #732 Home pins below. The approved
   read-only sibling revision `ea769dcd64f9fe1a7395e7eb31d5e97bb51a7914`
   contains the merge. A sibling snapshot supplies files only and cannot
   substitute for the verifier's two refs. The scoped request for that
   revision returned HTTP 422 (`invalid_request`, operation
   `24216efb-cc5a-4553-99cf-6969827e012b`). No sibling was mounted here.

Run the worker's verifier script inside that attempt, passing the approved
verifier command and its arguments after `--`.

```sh
scripts/verify-sandbox-git-postgres.sh \
  dc34104406a3ac9bc1b17373e8293fa08766a412 \
  24b055a38d5facace7cfc6fcd49b22bf37cee030 -- VERIFIER [ARGS...]
```

The first ID is head and the second is base. The script checks both refs,
repository integrity, mount flags, ref write refusal, mapped UIDs, cluster
ownership, PostgreSQL 17 and `SELECT 1`. It clones into a temporary checkout,
checks push refusal, runs the verifier at the detached head and returns its
exit status. Retain the digest, UID mapping, script output, verifier command,
test names and status together.

## Local evidence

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
