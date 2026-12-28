# Task PostgreSQL: eligible nodes, operator procedure and fallback

This procedure restores a verified execution path for tasks that request the
native PostgreSQL workspace service. It was written for AQ Server verification
task `e2f7ae48-1829-546b-abfa-098512aa16b0`. That task's approved `postgres`
service stops before admission with `no_node_has_environment
postgres17-canary@2` (aq-worker task `e604f216`). Evidence is in
[`../implementation/task-postgres-e604f216-evidence/`](../implementation/task-postgres-e604f216-evidence/).
The [evidence record](../implementation/task-postgres-e604f216-evidence/README.md)
includes the owner's real two-UID canary verification and distinguishes it from
the earlier single-UID reproduction. Neither record promotes a live node.

## Which lifecycle can supply it

Only the **spec 0007 service worker with the docker-local backend on a
multi-UID rootless Podman daemon** can supply it. That is the hosted
**Add or update machine** install ([install-service.md](install-service.md)),
built with the `project_environments` feature. The lifecycle:

1. The server admits the environment. Its recipe declares `postgres` in
   `provides`, and the builder's PostgreSQL check passed
   ([templates.md](../../packaging/sandbox/templates.md#postgresql-for-task-workspaces)).
2. Each node polls `GET /v1/worker/environments`. It pulls each admitted image
   **by digest**, proves that the image is present, and only then reports that
   digest in `POST /v1/worker/environments/ready`
   (`crates/aq-environment-builder/src/node.rs`). A node never advertises an
   environment by name. Do not add `postgres17-canary@2` to `node.json`
   `templates` or `template_allowlist` to make it appear.
3. When the project sets `project.<id>.node_check`, the server places
   its tasks only on a node that passed those commands in the attempt's
   sandbox setup. A new boot or worker build runs them again while the
   earlier pass stands. The node lists its open jobs at
   `GET /v1/worker/environments/qualify`, runs them in a sandbox set up as
   the attempt's (same template, resources, network mode, PostgreSQL and
   build cache; `crates/aq-worker/src/sandbox_driver/qualify.rs`) and posts
   pass or fail with the last 4 KiB of output to
   `POST /v1/worker/environments/qualify/complete`. A job it cannot run, or
   one still running after the job's `limit_secs`
   (`project.<id>.node_check_limit_secs`), is posted as a failure with the
   reason. No operator list of node boots is kept.
4. The server places the task on a node that holds that digest. The worker
   creates the sandbox with a private tmpfs at `/run/aq-postgres`. Its 2 GiB
   limit accommodates concurrent test database clones and write-ahead logs.
   Pages consume sandbox memory as written. The worker runs the
   fixed setup (`crates/aq-sandbox-archive/src/task-postgres.sh`) as the
   template's unprivileged `agent` account, and the runner gate waits for its
   `SELECT 1` before the harness starts with `DATABASE_URL`.
5. The cluster lives only in that sandbox's tmpfs and loopback. It is removed
   with the sandbox, including on handoff. No shared or production data is
   involved.

**Single-UID nodes are not eligible.** With `AQ_SANDBOX_SINGLE_UID=1` (no
`uidmap`, see [C2.md](../implementation/C2.md#limitation-single-uid-mapping-pending-owner-action)),
the sandbox user namespace maps only root (`uid_map` = `0 1000 1`). The
`agent` UID (10002) cannot be entered, so the setup can never start, and
PostgreSQL refuses to run as root. The ordinary node in the original probe used this
mode (sections A/B). The runner gate now checks this before it waits.
If no UID mapping exists for the database account, it exits 95
(`postgres_capability_missing`, "Required PostgreSQL tools or the unprivileged
database account are unavailable") within milliseconds. Before this change it
waited 60 s and reported a generic startup failure (96).

Each inventory report carries `aq-task-postgres: 1` only when the worker has
measured that the node can run task PostgreSQL. That requires a
`project_environments` build and a daemon whose Podman user namespace maps both
accounts. A single-UID node reports `0` even when it holds a PostgreSQL
environment image. Older workers also report `aq-sandbox-copy-bound`; streaming
workers report the representable maximum in that compatibility field. PostgreSQL capability remains an
independent placement requirement. See
[install-service.md](install-service.md) for the header details.

## Operator steps (production; the host operator owns each one)

For the AQ Server project default that requests both PostgreSQL and Git
history, also qualify the same node and boot for
[native Git Home and the DockerLocal bind mapping](sandbox-git-source.md#qualify-the-worker-profile).

Run these on the chosen host as the worker's Linux user. The steps change no
project or node fence, no file permission and no template pin.

1. **Multi-UID daemon.** Prefer a fresh worker Linux account and its own AQ
   daemon/storage, leaving the ordinary worker running. Install `uidmap`
   (`sudo apt install uidmap`) and make
   sure `/etc/subuid` and `/etc/subgid` list a range for the user. The hosted
   installer installs `uidmap` when it is missing and refuses to continue
   without the ranges. The new daemon must have no single-UID override
   (`~/.config/systemd/user/aq-sandbox-podman.service.d/single-uid.conf`,
   or `Environment=AQ_SANDBOX_SINGLE_UID=1` in the unit).
   Converting an existing single-UID installation requires an operator-owned
   drain and maintenance window: restarting a daemon alone does not prove that
   its existing user namespace or image ownership has been repaired. Requalify
   it with the preflight below before allowing native PostgreSQL work. Do not
   change image ownership or relax permissions to make a probe pass.
   Check it: `aq-sandbox-podman.sh podman unshare cat /proc/self/uid_map`
   must print a second line whose range covers 10001 and 10002, for example
   `1 100000 65536`.
2. **Environment-capable build.** `aq-worker --help` must list
   `run-environments`; that subcommand exists only in a `project_environments`
   build. Otherwise publish a bundle built with that feature
   (`.github/workflows/worker-image.yml` sets it for the image).
3. **Fresh credentials.** The earlier multi-UID canary's node identity is
   retired, so do not reuse it. For a new node, enroll with a single-use code
   from **Add or update machine**, through `aq-install.sh`, or through
   `aq-worker service enroll` with `--reconfigure`. For the already enrolled
   desktop, qualify its existing node identity and registered boot. Allowing
   the node for the project is the server's existing node/project fence.
   Change it only through the server's own setting. Keep the worker drained
   through the server's existing control until preflight succeeds; enrollment
   can make a machine eligible automatically on projects with
   `allow_enrolled_nodes = true`.
4. **Fresh inventory evidence.** After one presence interval, record:
   - UTC observation time, registered node ID, boot ID, worker source revision and
     the node/project eligibility decision (record identities, never credentials);
   - the server's current admitted definition for `postgres17-canary@2`, its
     definition artifact digest, and its OCI repository/digest;
   - the server's ready set for that same registered node and boot. It must
     contain that OCI digest (the last `POST /v1/worker/environments/ready`);
   - `aq-sandbox-podman.sh podman image inspect --format '{{json .RepoDigests}}' "$IMG"`,
     which must include that repository/digest;
   - the service journal, which must have no `admitted template not pulled` line
     for that digest.

   A historical canary digest or a name-only template listing is insufficient.
   Inspect the ready set with the host operator's existing server access; task
   credentials do not grant node inventory administration. Preserve the existing
   approved workspace service request for `e2f7ae48`; do not replace its pin or
   create a different environment to bypass admission.
5. **Preflight on the node, before promotion.** Run the following Bash block
   from the worker's source checkout. Set `IMG` to the repository/digest from
   step 4 first. Both scripts must match the deployed worker revision. It uses
   no host mounts, published ports or external container network:

   ```bash
   set -euo pipefail
   : "${IMG:?set IMG to the admitted repository@sha256:digest}"
   [[ "$IMG" =~ @sha256:[0-9a-f]{64}$ ]]
   P=(aq-sandbox-podman.sh podman)
   src=crates/aq-sandbox-archive/src
   sha256sum "$src/task-postgres.sh" "$src/task-postgres-gate.sh"
   "${P[@]}" image inspect --format '{{.Id}} {{json .RepoDigests}}' "$IMG"
   C=
   cleanup() { if [ -n "$C" ]; then "${P[@]}" rm -f "$C"; fi; }
   trap cleanup EXIT
   trap 'exit 130' INT
   trap 'exit 143' TERM
   C=$("${P[@]}" run -d --cap-drop ALL --security-opt no-new-privileges --network none \
         --tmpfs /run/aq-postgres:rw,nosuid,nodev,noexec,mode=1777,size=2g \
         --entrypoint sleep "$IMG" infinity)
   "${P[@]}" inspect --format '{{.Image}} {{json .Mounts}}' "$C"
   "${P[@]}" exec "$C" cat /proc/self/uid_map              # 10001 and 10002 covered
   "${P[@]}" exec --user agent "$C" /bin/bash -c "$(cat "$src/task-postgres.sh")"
   "${P[@]}" exec "$C" cat /run/aq-postgres/status          # 0
   "${P[@]}" exec "$C" stat -c '%u %a' /run/aq-postgres/data # 10002 700
   harness='set -e; test "$(id -u)" = 10001; id; "$(pg_config --bindir)/postgres" --version;
     psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -XAt \
       -c "SELECT count(*) FROM pg_database WHERE datname NOT IN ('\''postgres'\'', '\''template0'\'', '\''template1'\'')" \
       -c "CREATE TABLE probe(n int)" -c "INSERT INTO probe VALUES (42)" \
       -c "SELECT n, current_user, inet_server_addr() FROM probe"'
   "${P[@]}" exec --user runner \
     -e DATABASE_URL=postgres://postgres:test@127.0.0.1:5432/postgres "$C" \
     /bin/bash -c "$(cat "$src/task-postgres-gate.sh")" aq-task-postgres "$harness"
   cleanup
   remaining=$("${P[@]}" ps -a --filter "id=$C" --format '{{.ID}}')
   test -z "$remaining"
   C=                            # removed container also discards its private tmpfs
   trap - EXIT INT TERM
   ```

   Keep the output and exit status: repository digest (manifest identity), the
   container's image ID (match `image inspect --format '{{.Id}}' "$IMG"`), tmpfs,
   `uid_map`, status `0`, data owner/mode `10002 700`, runner UID 10001, zero
   extra databases before the write, SQL row `42|postgres|127.0.0.1`, and the
   successful empty listing check after removal. Any failure disqualifies the
   node; an unmapped account must not be replaced with root or a stand-in UID.
6. **Promotion and retry.** The operator promotes the node. The owner then
   retries `e2f7ae48` normally. The task's own sandbox prints
   `aq-runner: task PostgreSQL ready on a private Unix socket`, and the agent
   runs its database checks against `DATABASE_URL`.
7. **Ordinary work continues.** Held environments are added to the node's boot
   template, never swapped for it. `Held::select` runs offers that name the
   boot template as before. After promotion, confirm that one unrelated task on
   the ordinary environment completes on the same node. Until a multi-UID node
   exists, the single-UID node keeps accepting ordinary work: the attempt that
   produced this procedure ran there on 2026-12-06.

## Fallback when no eligible node exists

- **Database-backed CI verification.** AQ Server's protected merge queue runs
  its database tests with PostgreSQL 17. A pull-request check can pass while
  skipping the `cargo nextest run` step. For `e2f7ae48`, include the new
  real-Git recovery cases in the submitted test suite. Record the merge-group
  commit SHA, the included PR head, the run URL, the actual CI event
  (`merge_group`), and the executed test names and counts from the shard log.
  Retain the named nextest step's non-skipped conclusion and verify the
  PostgreSQL service started and each required test actually ran. A green
  `pull_request` head check alone does not qualify this fallback (owner checked
  AQ Server PR #431, run `47586952728`). An isolated verifier can provide the same
  evidence on the exact tree when the queue is unavailable. A separate native
  task run demonstrates worker-side PostgreSQL provisioning.
- **Isolated reproduction of the fixed scripts.**
  [`probe.sh`](../implementation/task-postgres-e604f216-evidence/probe.sh)
  runs the real gate and the real setup in any sandbox. It uses signature-checked
  PGDG PostgreSQL 17.12 bytes
  ([postgres-packages.txt](../implementation/task-postgres-e604f216-evidence/postgres-packages.txt)),
  and covers the refusal, the never-as-root rule, a SQL round-trip through the
  gate and cleanup. On a single-UID sandbox it stands in for the `agent`
  account with an unprivileged child user namespace. That stand-in shares the
  sandbox's host UID, so it demonstrates the scripts, not account separation.

## Launch refusal and provisioning attribution

The worker reads the frozen workspace plan for every launch profile. A required
`postgres` service on native host, synthetic, or DockerLocal built without
`project_environments` refuses before harness execution with the typed
`required_service_unavailable` reason naming the service and backend. No host
PostgreSQL fallback is attempted. DockerLocal retains its unprivileged setup,
private tmpfs and runner gate (capability failure 95, startup failure 96).

The node journal logs `workspace service provisioning` with `attempt_id`, the
sealed `workspace_required`, frozen `read_only_git` and `services`, selected
`backend`, `postgres_gate` flag, `postgres` outcome and `refusal` detail.
Backend names are `native_host`, `synthetic` and `docker_local`. The worker
retains the decision at `native_host.intent.provisioning` in its durable
attempt journal.
`not_required` means the plan named no service; `refused` includes the typed
reason; `pending_gate` means DockerLocal must still prove SQL readiness before
executing the harness. Host Started alone is not database readiness. The runner's
`task PostgreSQL ready` output establishes that the gate succeeded.

The frozen Started and launch-closure DTOs and their contract digests stay
unchanged. The coordinated server contract (aq-server `bd9a1c5e`) accepts
provisioning evidence alongside those DTOs, as described below. A local launch
refusal reaches the existing executor failure and granted-closure paths.

The retained local shape is `{workspace_required, services, backend,
read_only_git?, postgres_gate, postgres: {outcome, refusal?}}`.
An absent `read_only_git` means `false`. The `outcome` is `not_required`,
`pending_gate` or `refused`. A refusal is
`{reason: "required_service_unavailable", service: {service: "postgres"}, backend}`.
The additive wire entry `{service, status, reason?, detail?, version?}`
needs surrounding `workspace_required` and `backend` context to distinguish a
missing sealed requirement from an unsupported launch path. `pending_gate`
must not be translated to `provided` before runner readiness evidence exists.

### Server provisioning receipts (bd9a1c5e / fc84cd07)

The bd9a1c5e server change (PR #679, merge 05b0869d) is deployed in
ee480b65. Worker emission builds on fc84cd07's frozen-plan decision. The
contract pinned by supervisor comment 09669046 is
[worker-service-provisioning/v1](https://github.com/aq-platform/aq-server/blob/ee480b65b1221bd24c708286ee071a7c6782af4c/protocol/worker-service-provisioning/v1/README.md).
The test golden is its schema example, reproduced in that comment.

Started and granted launch-closure carry optional top-level
`service_provisioning` with `workspace_required`, `backend` and `services`.
For profiled-v2 it is a sibling of `original`. The deployed server removes
this member before frozen DTO decoding and digest verification, preserving
receipt and replay identity with the frozen protocol versions.
No service and `workspace_required=false` omits the member (absent means none).
A required workspace without services sends an empty services array.

A refused service reports `status=unavailable` and
`reason=required_service_unavailable`, including on the granted closure.
Docker driver Running alone does not establish service readiness. The fixed
pre-harness gate marks its successful observation; the driver retains that
result outside the sandbox in `postgres-gate.json`. Only this observation
reports `provided`, with the PostgreSQL version when available. Missing or
failed gate evidence reports unavailable. Recovery reads the same retained
result. Placement, offer sealing, database UID and single-UID refusal rules
are unchanged.
