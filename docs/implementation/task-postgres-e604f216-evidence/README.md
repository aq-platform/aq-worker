# PostgreSQL path evidence for e604f216

Procedure: [task-postgres.md](../../operations/task-postgres.md), for AQ Server
task `e2f7ae48-1829-546b-abfa-098512aa16b0`. Records below distinguish operator
observations from local checks; they are not live production readiness claims.

## Real non-root canary (operator evidence)

The installation operator recorded the following on AQ Worker task
`e604f216-44ee-5f4e-b8a8-9d6dca3c1761` on 2026-12-06:

- The operator pulled the canary by its immutable manifest digest,
  `sha256:c98986ae16192f8e74589c8e65b45542dc99c028cb5c0d346ab83377ac1d6629`.
- Unchanged setup and corrected gate from worker revision `df0d7ccc`, tested
  in an isolated Docker container with no external network, all capabilities
  dropped, no-new-privileges and a private tmpfs.
- Setup as real agent UID 10002 returned status 0; the gate launched real
  runner UID 10001. PostgreSQL 17.12 created a table, inserted 42, and read
  `42|postgres|127.0.0.1`. The cluster directory belonged to UID 10002.
- Container and tmpfs removal were confirmed. No shared production database
  was used. Both protected CI runs on integrated PR #155 head
  `721896a77e5e803e1c403d07c9261c4f16b5ad6b` passed, according to the owner.

This is actual separate-UID SQL evidence, not a replay in the current sandbox.
It verifies these image bytes and scripts; it does not establish that a current
allowed node holds the admitted `postgres17-canary@2` digest. The local registry
address is operator-local, not a registry endpoint available to every worker.
Match the server's current admitted definition and fresh ready report before
using any image. The production enrollment, eligibility and promotion steps
remain with the host operator.

## Ordinary slot remains usable

On 2026-12-06 the worker running this documentation task recorded its
attempt, node and boot identities in AQ. Its ordinary sandbox reported UID 0
and a single-entry UID map (`0 1000 1`). Thus the ordinary node accepted
and ran work unrelated to the waiting AQ Server verification despite lacking
the separate UID mapping for native PostgreSQL. This does not prove a promoted
multi-UID node's ordinary work; the procedure requires that check after promotion.

The existing `aq-environment-builder` test
`node::tests::an_offer_selects_the_boot_template_or_a_held_environment_and_nothing_else`
also checks that the boot template remains selectable while an admitted
environment is held. Its poll tests cover digest readiness and template removal.

## Earlier reproduction and remaining access limits

`probe.log` and `postgres-packages.txt` are retained historical evidence from
the earlier attempt. `probe.sh` substitutes a UID-map file and a child user
namespace on a single-UID sandbox: its SQL result alone is not proof of real
agent/runner separation or the admitted template identity. Use the unchanged
scripts in the procedure's disposable container for that proof.

The documentation attempt had no Docker/Podman CLI and could not rerun the operator's
two-UID canary. `aq task workspace targets` was refused with `scope_denied`;
`aq task show e2f7ae48-1829-546b-abfa-098512aa16b0` returned HTTP 404. No scope
expansion, enrollment, pin change or production promotion was attempted.
The procedure links the AQ Server task by full ID within this repository;
posting a cross-project comment was not possible through this task's scope.

Owner fallback evidence: comments `34842606-755d-56ba-995a-a4f10ba039ec` and
`bf9b5e5d-d052-52b8-8589-671173ce40bf` explain why AQ Server PR #431's green
pull-request run `47586952728` is insufficient: full PostgreSQL nextest can be
skipped there. The procedure requires actual merge-group shard execution or
isolated equivalent evidence for the exact tree. Executing the AQ Server tests
is work for `e2f7ae48`, not this worker task.

## Focused checks on the supplied tree (2026-12-06)

No Rust or production script was changed in this attempt; the source changes
are this evidence record and the operator procedure. The retained setup/gate
hashes still match `probe.log`:

```text
00bb16b15c7cd1a9bdc6028545cb564a58026e1fa44a524d0416f6d49119b7bf  task-postgres.sh
f84a7628482336ef7cca49747e946809f6c9130965303653198b11720abe4fb2  task-postgres-gate.sh
```

Commands and observed outcomes:

- `export CARGO_TARGET_DIR=/tmp/aq-target` preceded both Cargo checks.
- `cargo test -p aq-sandbox-archive --locked --lib task_postgres`: exit 0,
  1 passed; missing database account refuses before the harness runs.
- `cargo test -p aq-environment-builder --locked --features project_environments --lib node::tests`:
  exit 0, 7 passed, covering boot-template selection alongside held environments,
  pulled-digest readiness, retirement, leases and reply limits. The initial
  command without `--features project_environments` exited 0 but ran zero tests;
  it is not counted as verification.
- `python3 scripts/build-budget.py --base-dir /aq/main`: exit 0,
  full comparison against the runner-supplied main revision
  `661f58e750e6ea4a6b2f1479581409d4eae722b7`. Printed baseline `/aq/main`,
  105 integration binaries (limit 105), aq-worker library 67,938 lines
  (limit 67,938), `OK (full comparison; checkout /aq/main)`.
- `bash -n /tmp/aq-task-postgres-preflight.sh` and
  `bash -n /tmp/aq-postgres-harness.sh`: exit 0 after extracting the documented
  Bash block and expanding its harness assignment. These check shell syntax,
  not a container/SQL execution.
- `bash -n crates/aq-sandbox-archive/src/task-postgres.sh crates/aq-sandbox-archive/src/task-postgres-gate.sh`:
  exit 0. Relative Markdown links in both changed documents resolved in a
  Python path check. Both document diffs were reviewed against `/aq/main`
  (the new record against `/dev/null`); this sandbox has no `.git` directory.

The documented real-container preflight and AQ Server DB tests were not run in
this sandbox. The operator's cited two-UID canary is the real SQL evidence.
