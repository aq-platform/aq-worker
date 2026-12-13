# Opt-in offline Git source with task PostgreSQL

The per-attempt `sandbox-harness` driver JSON accepts `"read_only_git": true`.
It defaults to false, including for old JSON and the native launch owner's
current driver construction. An owner of the per-attempt launch configuration
can opt in before starting the driver. This field does not change the frozen
wire manifest or enable a node-wide flag.

The worker reads its own retained `Worktree` record and checks the attempt ID,
workspace path, grant and full commit IDs. It constructs a new bare repository
from the exact attempt `start` and frozen grant `base`, with only
`refs/heads/head` and `refs/heads/base` and all their reachable history. It
exports no other node refs, unreachable objects, configuration, hooks,
alternates, remotes or credentials. This is an offline source, distinct from
the draft online remote design in spec 0005.

The source is staged beneath the driver's private directory and mapped through
`workspace_bind_paths`, just like approved read-only project snapshots. The
Docker create request binds it at `/aq/git-source` with `ReadOnly: true`.
The sandbox never mounts the node's shared repository. The launch owner removes
the staging directory with its driver directory. Source files also lose write
bits, but the daemon's read-only bind is the write/push boundary.

Pack output is read with the remaining copy-byte limit plus one byte; an
oversized producer is killed and reaped. Generated repository metadata, pack
and index all count against `max_workspace_bytes`, alongside approved read-only
projects and uploaded Home/writable trees. An opt-in source that cannot fit
refuses launch. The optional `/aq/main` snapshot still uses whatever remains.
With the flag absent there is no Git source, Home still has no `.git`, and
`/aq/main` keeps its existing optional behavior. The Git source is outside the
work volume and never becomes a copy-back or publication input.

PostgreSQL uses the existing independent frozen service request and admitted
environment digest. The Git flag neither requests a database nor changes its
pin. Follow [task-postgres.md](task-postgres.md) for the multi-UID rootless
Podman prerequisite and admitted `postgres17-canary@2` inventory verification.
The historical operator canary pin was
`sha256:c98986ae16192f8e74589c8e65b45542dc99c028cb5c0d346ab83377ac1d6629`;
a historical record does not prove current admission. No template allowlist,
host service, node eligibility or operator handoff is changed here.

## Exact-revision verifier

On a task admitted with the exact source revisions and PostgreSQL service,
run `scripts/verify-sandbox-git-postgres.sh HEAD BASE -- VERIFIER [ARGS...]`.
The script checks the two exact refs and repository integrity, requires a
read-only mount and failed source ref write, checks distinct mapped database
and runner UIDs and private cluster ownership, proves PostgreSQL 17 answers
`SELECT 1`, makes an
isolated checkout under `/tmp`, requires a refused push, then runs the supplied
verifier at the exact head. It prints the head, base and server version before
the verifier; its exit status is the verifier's status. Build caches stay in
`/tmp`, and the checkout is removed on exit. Run the verifier command appropriate
to the approved source; this worker checkout does not contain aq-server tests.

The #732 assignment records revisions
`dc34104406a3ac9bc1b17373e8293fa08766a412` and
`24b055a38d5facace7cfc6fcd49b22bf37cee030`. Require those exact IDs in the
approved source pin; a current branch name or unrelated fixture does not prove
that verifier. Retain the admitted image digest, multi-UID mapping, script
output, verifier command, executed test names and final exit status together.

## Evidence and limits of this sandbox

The runner supplied main revision
`29494c4eb6969e30492ef619fde52e1d7134caac` as the read-only `/aq/main` tree;
there is no local Git history in `/aq/work`. The focused Rust tests use real
local Git repositories for ref/object isolation and bounds, a Docker API double
for the combined read-only Git mount and PostgreSQL launch policy, and shell
subprocesses for the pre-harness PostgreSQL gate outcomes. A double does not
prove an actual Podman mount or a live SQL server.

This execution sandbox reports UID mapping `0 1000 1`. It has no `podman`,
`docker` or `pg_config` executable. `unshare --user --map-root-user --mount true`
failed with `Operation not permitted`. It cannot demonstrate a multi-UID
rootless daemon, admitted PG17 image, live PostgreSQL or actual read-only mount
write refusal. No host operation or substitute image was attempted.

`aq run task.workspace.targets` returned the aq-server project as requestable
with read access. `task.workspace.request` calls for that project returned
HTTP 422 (`invalid_request`); the installed CLI has no built-in parameter
schema for this command. No sibling source pin was supplied, and neither
recorded #732 revision was available for a real verifier run. The live verifier
script is syntax checked here; its live result remains unavailable.

The full budget command `python3 scripts/build-budget.py --base-dir /aq/main`
failed: aq-worker has 65,322 library lines versus 65,292 on the supplied main
checkout (30 added); integration test binaries remain 105/105. The budget file
was not edited, and unrelated code was not removed or moved to offset the
feature. This check remains failing.

Focused checks run with `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo`:

- `cargo test -p aq-sandbox-archive --locked --lib`: 72 passed, 0 failed,
  1 ignored (unrelated live build-cache qualification). Includes all three
  real-Git source tests, PostgreSQL gate success/refusal/exit attribution, and
  existing copy-back exclusion tests.
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend opt_in_git_source`:
  1 passed. The Docker double verifies the read-only source mount and PostgreSQL
  gate/tmpfs in the same sandbox, the note and exclusion of node `.git`.
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend the_main_view_is_uploaded_read_only_at_aq_main_within_the_copy_bound`:
  1 passed. Covers old JSON defaulting the Git flag to false, absent Git note,
  source-only `/aq/main`, and omission when it exceeds remaining bytes.
- `cargo fmt -- --check`: passed.
- `bash -n scripts/verify-sandbox-git-postgres.sh`: passed. Invoking the script
  without arguments also returned its expected usage refusal (exit 2).
- `cargo test -p aq-worker --locked --all-features --test docker_local_backend frozen_postgres_plan_controls_docker_gate_tmpfs_and_database_url`:
  1 passed. Required PostgreSQL controls the gate, tmpfs and database URL; the
  default plan leaves them absent (Docker double, not live SQL).
- `cargo clippy -p aq-sandbox-archive -p aq-worker --locked --all-features --lib -- -D warnings`:
  passed with no warnings.
