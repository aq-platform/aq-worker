# Recover acknowledged worker receipts

For supervisor dispatch through an enrolled installation, see
[the receiver protocol](install-service.md#dispatch-receipt-recovery).

`aq-worker service recover-receipts` recovers missing server receipts for an
attempt whose sealed worker history acknowledges Started, Stopped and a result.
It uses the service's saved enrollment.

```sh
aq-worker service recover-receipts --profile desktop --node 1 \
  --machine-key desktop --node-id <enrolled-node-uuid> \
  --boot-id <original-worker-boot-uuid> --slot 3 \
  --generation 2 --attempt-id <held-attempt-uuid>
```

The profile and node number locate the enrollment. The machine key and node UUID
must match it. The original boot, generation and attempt must match the sealed
history for the slot. The command searches the exact terminal custody directory
and up to 256 archive entries. It locks the selected historical root and checks
its sealed journal digest throughout recovery. The slot's current occupant and
hold are left alone, including when a different attempt now owns `current`.

Unreadable archive journals (including older formats) are skipped and logged
with their path and the fixed reason `history_unreadable`. The local JSON audit
includes each in `skipped_archives`, including when recovery subsequently fails.
Only a fully validated target journal can supply receipts. An unreadable exact
terminal custody directory refuses recovery; if no readable target is found
and archives were skipped, recovery also refuses with `history_unreadable`.
Archive names do not identify attempts, so this refusal cannot identify which
skipped archive held the target. Selected history and receipts still undergo
all seal, binding, lineage and acknowledgment checks.

## Enrolled server contract

The worker first sends the enrolled `POST /v1/worker/probe` request. The reply
must echo its nonce and advertise `receipt_inventory_v2` in `capabilities`. The
worker then reads inventory at `POST /v1/worker/profiled-v2/receipt-inventory`
with `contract: "receipt-inventory-v2"`. The server contract permits up to 32
items. The CLI offers one archived attempt per invocation.

- The request names the enrolled machine key as `machine_id`, the `node_id`
  and the original `boot_id`. The item carries `attempt_id`, `generation`,
  `slot`, `stopped_digest` and `result` with `report_id`, `body_digest`,
  `pushed_ref` and `pushed_head`. The two push fields are null if absent from
  the original request.
- The `outbox` entries carry `local_seq`, `kind` and `digest`. The worker sends
  its archived Started, Stopped and result entries. Each digest is bare lowercase
  hex SHA-256 of the typed JSON encoding used for the original HTTP body. The
  server reconstructs that encoding from retained documents, matches attempt,
  generation, kind and digest, then echoes the worker's sequence numbers for
  missing records.
- The response echoes `contract`, `attempt_id` and `generation`. `status` is
  `complete`, `missing` or `refused`. For a usable item, `missing.stopped` and
  `missing.result` must agree with `missing.outbox_local_seqs`. The `started`
  evidence has `request_digest`, `ack_digest` and `ack_body_b64` (standard
  base64). All three must match the archived Started request and acknowledgment.
  Null acknowledgment fields yield `started_lineage_unverified`. Started is used
  only for verification.
- `release` has `state` (`held`, `released`, `none`) and `at_ms`. `handoff` has
  `state` (`pending`, `delivered`, `none`) and `report_id`. Success requires
  matching terminal inventory, `released` compute and a `delivered` handoff for
  the original result's report ID.

The worker rechecks inventory before publishing each missing receipt and after
each publication. It sends the original bodies to
`POST /v1/worker/profiled-v2/stopped` and `POST /v1/worker/profiled/results` with
the saved `AQ-Pushed-Ref` and `AQ-Pushed-Head` headers on the result. An exact retry
is a server no-op. Stopped must be present before the result can be published.
The worker validates the replay response against the archived acknowledgment and
reads inventory again to verify final state. A retry after a lost response uses
the same command and original binding.

## Recovery outcomes

The command writes JSON to stdout and to `receipt-recovery-<attempt-id>.json`
beside the slot's archives. The audit records the binding, sealed journal digest
when available, verified facts, confirmed replays and a fixed reason code.

| Reason | Meaning |
| --- | --- |
| `verified` | Started and terminal receipts match, compute is released, and delivery was handed off for the original report. |
| `receipt_inventory_unsupported` | The probe lacks the capability, the endpoint returns 404, or the returned contract differs. |
| `receipt_inventory_invalid_request`, `receipt_inventory_auth`, `receipt_inventory_backoff` | The server returned 400, 401/403, or 503. Back off before retrying a 503. |
| `receipt_inventory_transport`, `receipt_inventory_invalid_response`, `recovery_transport_unknown` | Inventory could not be read, its response was invalid, or a replay's disposition could not be verified. |
| `server_evidence_missing`, `server_evidence_ambiguous` | The server has no matching attempt or reports an ambiguous match. |
| `server_identity_conflict`, `server_slot_reassigned` | The server rejected the original binding or fenced the slot. |
| `server_receipt_conflict`, `server_outbox_entry_unknown` | The server reported a digest conflict or could not identify a submitted outbox entry. A delivered handoff for another result is a digest conflict. |
| `started_lineage_unverified`, `started_lineage_mismatch` | The server lacks exact Started evidence or its Started request/acknowledgment differs from the archive. |
| `archived_attempt_missing`, `ambiguous_attempt_history`, `history_changed` | The worker lacks a unique archive or the locked journal failed its seal recheck. |
| `central_terminal_lineage_conflict`, `central_stopped_receipt_missing_before_result` | Server inventory has a result without its Stopped predecessor, or Stopped disappeared before result replay. |
| `replayed_receipt_conflict`, `central_receipt_missing_after_replay` | The replay acknowledgment differs from the archive or final inventory still lacks a receipt. |
| `compute_release_held`, `compute_release_unverified` | Receipts match and compute release is held or unverified. |
| `handoff_pending`, `delivery_handoff_unverified`, `handoff_report_conflict` | Delivery is pending, missing, or bound to a different report. |

Recovery publishes acknowledged terminal receipts and preserves owner settlement
gates. Inspect conflicts and holds with the owner before retrying.

Deploy the aq-server companion for `receipt-inventory-v2` before enabling this
workflow on enrolled machines. Server implementation and deployment are tracked
in aq-server task `feed834b-3690-4322-99d4-c976e5cc4ec5`. The worker checks exercise
the enrolled adapter against an isolated loopback peer with synthetic history.

## Receiver deployment follow-up (2026-12-13)

The current enrolled hosted and local receivers advertise `receipt_recovery_v1`
only after the pinned installed worker answers `service receipt-recovery-contract`
with `receipt-inventory-v2`. Both dispatch recovery and persist acknowledgments
for redelivery; the service installer tests cover these paths. The server-facing
projection excludes local archive paths; the full skipped archive audit remains
in the CLI output and the slot's receipt-recovery JSON file.

The reported desktop request `0e536d7b-cdc1-4be7-9cd6-b1dbf6dc6b5e`
returned `receiver_unsupported`. Follow-up for the deployment owner: check the
installed desktop receiver revision, pinned worker contract, and the server's
per-receiver feature filtering, update the receiver/worker if stale, then verify
an enrolled receipt-recovery dispatch. This sandbox cannot inspect or update
that live installation; local receiver coverage does not establish its deployed
capabilities.

### Bounded investigation of a9e0fb14 (2026-12-13)

Qualification remains **pending**. No installed-path defect or external version
mismatch has been established for the reported operations. The checks below
are isolated fixtures, not a reproduction on desktop or laptop. No worker or
receiver implementation was changed, and there is no fail-before/pass-after
worker-fix claim.

The runner supplied source revision
`d59ace49dacd217db107d91b90449a3fed873ad5`. Worker recovery and receiver source
are unchanged from that revision. The receiver helper SHA-256 is
`b40c3e2fff7ab010593c82f7989d752fcd4299984325e9cfc4262dd8d7165ea9`.
The wire receiver version is `2`; this is not a deployment revision.
Deployed desktop/laptop worker revisions, receiver script hashes, server
revision, and per-receiver feature observations were not supplied. They must
be recorded before selecting a repair or calling the deployed path qualified.

| Reported operation | Evidence supplied in task | First failing boundary |
| --- | --- | --- |
| `e5108e03-2e9f-40c5-a714-7cc21457f711` | Desktop boot `bd3356af-3a87-463e-84c7-1243ff7a05a9`, slot 8, stopped generation 3 attempt `a571be06-5dd6-566f-949e-5de512449acb`; readback unavailable / receiver_unsupported | Unknown: no poll/claim/ack evidence |
| `f4126e06-7dc5-457c-ada2-62b4e8185425` | Laptop boot `6ca7fb23-e366-4853-a330-249f841d7149`, slot 5; inventory unavailable | Unknown: selection inventory and post-dispatch inventory must be distinguished |
| `0e536d7b-cdc1-4be7-9cd6-b1dbf6dc6b5e` | Historical receiver_unsupported | Unknown |

The authorized read-only checks `aq comment list --json --limit 20` and
`aq message inbox --json --limit 20` returned empty lists. Both
`aq operation show e5108e03-2e9f-40c5-a714-7cc21457f711 --json` and
`aq operation show f4126e06-7dc5-457c-ada2-62b4e8185425 --json` returned
`not_found` / HTTP 404 (exit 2). These API results do not establish anything
about worker inventory. No live installation was inspected or modified.

The installed-path source trace is:

1. `prepare-worker-install.py` stages `worker-install-config.py` into the
   hosted installer. `install_sync` saves it as `login-sync.py`; its systemd
   oneshot runs `sync`, which reaches `sync_diagnostics_slot`.
2. `install-hold-receiver` saves that same helper as `hold-diagnostic.py` for
   service-managed local profiles. Its separate oneshot runs
   `sync-hold-receiver`. Hosted profiles are refused by this local installer.
   The older container unit `packaging/worker/aq-worker@.service` is not the
   service-managed `aq-node@PROFILE.service` receiver path.
3. Both paths resolve `aq-node@PROFILE.service` MainPID, require its command
   line to identify the enrolled service configuration, and open the running
   `/proc/PID/exe`. An on-disk replacement does not change this pin.
   `aq-node-service/src/os_service.rs::render_unit` supplies the expected
   `run --service-config` command line.
4. Only a successful pinned `service receipt-recovery-contract` returning
   exactly `receipt-inventory-v2` enables recovery features in that receiver's
   diagnostics poll. The server must select by `(node_id, receiver_id)`;
   features from a coexisting diagnosis receiver must not be merged.
5. After claim, the receiver invokes the pinned worker with the full original
   binding. The enrolled worker probes for `receipt_inventory_v2` and checks
   the inventory contract and Started lineage before replay. Lack of server
   inventory capability is a post-dispatch `unsupported` report, distinct
   from an ineligible receiver. Transport/invalid inventory and explicit
   boot/node/generation refusals have separate outcomes.

Executable fixtures in `packaging/service/tests/test_install.py` exercise
both installed helper copies, real process executable pinning, service-profile
selection, feature-filtered claims, exact command arguments, durable operation
redelivery, scope changes, and preservation of current slot/hold/enrollment
bytes. Added inventory-failure cases prove a capable receiver has claimed and
invoked the worker before returning unsupported/transport/identity outcomes.
The coexistence fixture proves one receiver's recovery features do not appear
in another receiver's advertisement. The fake server models the required
filter; it does not verify the deployed server implementation.
The receiver fixture uses a synthetic worker command behind the pinned
executable; it is not a combined installed Rust worker/server qualification.

Run the focused receiver fixtures with dependencies installed under `/tmp`:

```sh
PYTHONPATH=/tmp/aq-python-deps PYTHONDONTWRITEBYTECODE=1 python3 -m pytest -p no:cacheprovider packaging/service/tests/test_install.py -q -k 'receipt_recovery or receiver_capabilities_are_distinct or recovery_capability_is_not_merged'
```

Result: 36 passed, 180 deselected. The initial system-Python invocation could
not start (`No module named pytest`); pytest was then installed under `/tmp`.
`python3 scripts/build-budget.py --base-dir /aq/main` passed the full comparison
against the runner revision above: 105 test binaries and 65,300 worker library
lines, both unchanged.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
cargo test -p aq-worker --locked --all-features --bin aq-worker service::recover_receipts -- --nocapture
```

Result: 18 passed, 0 failed, 92 filtered out. These existing Rust checks cover
the enrolled nonce/capability probe, exact inventory bodies and original receipt
acknowledgments, missing-only replay, lost-response retry, explicit identity
refusals, Started lineage, sealed archive checks, and a locked reused current
slot whose occupant and hold remain unchanged. They use isolated histories and
loopback peers. They do not establish the reported production binding or pins.
Full-suite, deployed server and real systemd qualification were not run.

The global supervisor should obtain the following bounded read-only check from
the deployment owner, as the enrolled service user. For each affected profile,
record the service MainPID and command line, executable hash and revision,
installed helper hash, and the exact contract output of that pinned executable.
Keep enrollment files, environment values, credentials, journals and source
bodies out of the evidence. Collect one fresh diagnostics observation for each
receiver identity, including timestamp, version and features, plus server
revision and the existing operation's selection/claim/ack stage. Do not poll
the work queue manually: a poll can claim work. Do not dispatch recovery,
restart services, or touch the affected slots during this check.

The smallest repair depends on that evidence. The deployment owner owns a
stale helper or running executable pin; use the matching hosted bundle or local
receiver installer only in a separately authorized maintenance window. The
aq-server owner owns missing per-receiver filtering or the enrolled
`receipt_inventory_v2` probe/endpoint; repair the evidenced boundary against
the recorded server revision. An actual identity refusal requires reconciling
the original binding, never bypassing a guard. Exact deployed pins and repair
selection are still pending; these conditional repairs are not findings.

For a separately authorized end-to-end qualification, the operator should use
an isolated enrolled node and a synthetic, stopped, sealed attempt with known
Started/Stopped/result acknowledgments. Record machine/node/original boot/
slot/attempt/generation and all three deployed revisions. Establish a missing
terminal receipt only in that disposable server fixture. Dispatch one exact
binding through the eligible installed receiver; retain its feature observation,
operation ID, verified recovery, released compute and matching delivered report.
Redeliver the same operation and confirm its cached acknowledgment, then use a
new operation for the same binding and confirm already_complete. Verify current
occupant and hold bytes are unchanged, including with a different isolated
occupant, and verify boot/generation/node/slot reassignment refusals. Keep legacy
and diagnosis-only receivers ineligible. This plan is pending operator evidence
and does not authorize any production dispatch or deployment.
