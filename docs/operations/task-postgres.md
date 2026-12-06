# Task PostgreSQL: eligible nodes, operator procedure and fallback

This procedure restores a verified execution path for tasks that request the
native PostgreSQL workspace service. It was written for AQ Server verification
task `e2f7ae48-1829-546b-abfa-098512aa16b0`. That task's approved `postgres`
service stops before admission with `no_node_has_environment
postgres17-canary@2` (aq-worker task `e604f216`). Evidence is in
[`../implementation/task-postgres-e604f216-evidence/`](../implementation/task-postgres-e604f216-evidence/).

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
3. The server places the task on a node that holds that digest. The worker
   creates the sandbox with a private tmpfs at `/run/aq-postgres`. It runs the
   fixed setup (`crates/aq-sandbox-archive/src/task-postgres.sh`) as the
   template's unprivileged `agent` account, and the runner gate waits for its
   `SELECT 1` before the harness starts with `DATABASE_URL`.
4. The cluster lives only in that sandbox's tmpfs and loopback. It is removed
   with the sandbox, including on handoff. No shared or production data is
   involved.

**Single-UID nodes are not eligible.** With `AQ_SANDBOX_SINGLE_UID=1` (no
`uidmap`, see [C2.md](../implementation/C2.md#limitation-single-uid-mapping-pending-owner-action)),
the sandbox user namespace maps only root (`uid_map` = `0 1000 1`). The
`agent` UID (10002) cannot be entered, so the setup can never start, and
PostgreSQL refuses to run as root. The current operator-managed node is in this
mode (probe section A/B). The runner gate now checks this before it waits.
If no UID mapping exists for the database account, it exits 95
(`postgres_capability_missing`, "Required PostgreSQL tools or the unprivileged
database account are unavailable") within milliseconds. Before this change it
waited 60 s and reported a generic startup failure (96).

## Operator steps (production; the host operator owns each one)

Run these on the chosen host as the worker's Linux user. The steps change no
project or node fence, no file permission and no template pin.

1. **Multi-UID daemon.** Install `uidmap` (`sudo apt install uidmap`) and make
   sure `/etc/subuid` and `/etc/subgid` list a range for the user. The hosted
   installer installs `uidmap` when it is missing and refuses to continue
   without the ranges. Remove the single-UID override
   if one exists (`~/.config/systemd/user/aq-sandbox-podman.service.d/single-uid.conf`,
   or `Environment=AQ_SANDBOX_SINGLE_UID=1` in the unit), then run
   `systemctl --user daemon-reload && systemctl --user restart aq-sandbox-podman.service`.
   Check it: `aq-sandbox-podman.sh podman unshare cat /proc/self/uid_map`
   must print a second line whose range covers 10001 and 10002, for example
   `1 100000 65536`.
2. **Environment-capable build.** `aq-worker --help` must list
   `run-environments`; that subcommand exists only in a `project_environments`
   build. Otherwise publish a bundle built with that feature
   (`.github/workflows/worker-image.yml` sets it for the image).
3. **Fresh credentials.** The earlier multi-UID canary's node identity is
   retired, so do not reuse it. Enroll the node with a new single-use code from
   **Add or update machine**, through `aq-install.sh`, or through
   `aq-worker service enroll` with `--reconfigure`. Allowing the node for the
   project is the server's existing node/project fence. Change it only through
   the server's own setting.
4. **Fresh inventory evidence.** After one presence interval, record:
   - the server's ready set for the new node, which must contain the digest of
     `postgres17-canary@2` (the node's last `POST /v1/worker/environments/ready`);
   - `aq-sandbox-podman.sh podman image inspect --format '{{.Digest}}' <repository>@sha256:<digest>`,
     which must show the same digest;
   - the service journal, which must have no `admitted template not pulled` line
     for that digest.
5. **Preflight on the node, before promotion.** Use the pinned image reference,
   and take `task-postgres.sh` from the worker's source revision:

   ```sh
   P="aq-sandbox-podman.sh podman"; IMG=<repository>@sha256:<digest>
   C=$($P run -d --cap-drop ALL --security-opt no-new-privileges --network bridge \
         --tmpfs /run/aq-postgres:rw,nosuid,nodev,noexec,mode=1777,size=256m \
         --entrypoint sleep "$IMG" 600)
   $P exec "$C" cat /proc/self/uid_map                      # two lines, 10002 covered
   $P exec --user agent "$C" /bin/bash -c "$(cat crates/aq-sandbox-archive/src/task-postgres.sh)"
   $P exec "$C" cat /run/aq-postgres/status                 # 0
   $P exec --user runner -e DATABASE_URL=postgres://postgres:test@127.0.0.1:5432/postgres "$C" \
     sh -c 'id -u; psql "$DATABASE_URL" -XAt -c "CREATE TABLE p(n int)" -c "INSERT INTO p VALUES (1)" -c "SELECT n, current_user FROM p"'
   $P rm -f "$C"; $P ps -a --filter "id=$C" --format '{{.ID}}'   # prints nothing
   ```

   Keep the output: image digest, `uid_map`, status `0`, the non-root `id -u`
   (10001), the SQL row, and the empty listing after removal.
6. **Promotion and retry.** The operator promotes the node. The owner then
   retries `e2f7ae48` normally. The task's own sandbox prints
   `aq-runner: task PostgreSQL ready on a private Unix socket`, and the agent
   runs its database checks against `DATABASE_URL`.
7. **Ordinary work continues.** Held environments are added to the node's boot
   template, never swapped for it. `Held::select` runs offers that name the
   boot template as before. After promotion, confirm that one unrelated task on
   the ordinary environment completes on the same node. Until a multi-UID node
   exists, the single-UID node keeps accepting ordinary work: the attempt that
   produced this procedure ran there (node `863c386e`, 2026-12-06).

## Fallback when no eligible node exists

- **Database-backed CI verification.** AQ Server's protected merge queue runs
  its database tests with PostgreSQL 17. A pull-request check can pass while
  skipping the `cargo nextest run` step. For `e2f7ae48`, include the new
  real-Git recovery cases in the submitted test suite. Record the merge-group
  commit SHA, the included PR head, the run URL, and the executed test names
  and counts from the shard log. Verify the PostgreSQL service started and
  each required test actually ran. An isolated verifier can provide the same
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
