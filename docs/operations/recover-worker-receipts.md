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
history for the slot. The command searches the exact terminal custody directory,
up to 256 archive entries, and the slot's `current` directory when it holds the
requested attempt (for example when a stopped attempt is held in `current`
awaiting source retention or detachment). It locks the selected root and checks
its sealed journal digest throughout recovery. An unrelated live occupant or hold
in `current` is left alone; if `current` holds the requested attempt under an
active lock, recovery reports `recovery_in_progress` instead of
`stale_attempt`.

Previously, `recover-receipts` skipped `current` altogether, so a stopped
attempt held in `current` (such as one blocked by an `aq-git` source retention
fence with `source=pending` and no sealed result outbox yet) failed with
`archived_attempt_missing`, which the receiver projected as `stale_attempt` even
while the server still recorded that attempt as current. Now `current` is
inspected safely: if Started, Stopped, and Result are all acknowledged locally,
recovery reconciles the attempt; if Stopped is recorded locally but Result is
absent or unacknowledged (for example because source retention is fenced or
pending), recovery returns an actionable typed blocker instead of
`stale_attempt`.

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
- Newer servers also return `stopped` evidence with the same three fields
  when they retain a Stopped receipt. The worker decodes this receipt under
  the original terminal profile and validates it against the exact archived
  request. It checks the original acknowledgment against the result's archived
  Stopped reference. The central receipt may differ from the original only in
  its recording timestamp and authority revision at recording. Every later
  inventory read in the operation must retain that same central receipt.
- `release` has `state` (`held`, `released`, `none`) and `at_ms`. `handoff` has
  `state` (`pending`, `delivered`, `none`) and `report_id`. Success requires
  matching terminal inventory, `released` compute and a `delivered` handoff for
  the original result's report ID.

The worker rechecks inventory before publishing each missing receipt and after
each publication. It sends the original bodies to
`POST /v1/worker/profiled-v2/stopped` and `POST /v1/worker/profiled/results` with
the saved `AQ-Pushed-Ref` and `AQ-Pushed-Head` headers on the result. An exact retry
is a server no-op. Stopped must be present before the result can be published.
When the server records a missing Stopped request again, the returned receipt
must exactly match its inventory acknowledgment. The result acknowledgment
must match the archive except for a new recording timestamp and the exact
reference derived from that verified Stopped receipt. Neither request nor the
archived receipts change. Servers without Stopped evidence still require
byte-identical replay acknowledgments. The worker rechecks final inventory.
A retry after a lost response uses the same command and original binding.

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
| `archived_attempt_missing`, `ambiguous_attempt_history`, `history_changed` | The worker lacks a unique history entry across `current`, `terminal-*`, and `archive` (projected as `stale_attempt` only when absent everywhere), or the locked journal failed its seal recheck. |
| `recovery_in_progress` | The requested attempt is currently in `current` under an active worker or recovery lock. |
| `source_retention_fenced`, `source_retention_pending` | The stopped attempt is present locally without a result outbox because central source retention is fenced/refused (e.g. `retain_ref` `recovery_blocked`) or still pending. |
| `result_source_workspace_missing`, `result_source_workspace_changed`, `local_recovery_held` | The stopped attempt is held in local recovery on a missing/changed workspace, sandbox, or quarantine hold. |
| `physical_stop_missing`, `stopped_outbox_missing`, `stopped_ack_missing`, `result_evidence_missing`, `result_outbox_missing`, `result_ack_missing` | The attempt is present locally without the required acknowledged stop or result outbox/receipt needed for replay. |
| `central_terminal_lineage_conflict`, `central_stopped_receipt_missing_before_result` | Server inventory has a result without its Stopped predecessor, inconsistent Stopped evidence or a changed receipt. |
| `replayed_receipt_conflict`, `central_receipt_missing_after_replay` | The replay acknowledgment cannot be verified against the archive and inventory or a receipt is still missing. |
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
