# Recover acknowledged worker receipts

`aq-worker service recover-receipts` is the worker-side recovery entry point for
an enrolled machine whose archived journal acknowledges Stopped and a result but
whose server inventory is missing one or both receipts. It uses the service's
saved enrollment; the caller supplies no credential, journal path or result file.

```sh
aq-worker service recover-receipts --profile desktop --node 1 \
  --machine-key desktop --node-id <enrolled-node-uuid> \
  --boot-id <original-worker-boot-uuid> --slot 3 \
  --generation 2 --attempt-id <held-attempt-uuid>
```

The command requires all six identity fields. The profile and node number locate
the enrollment; the machine key and node UUID must match it. The original boot,
generation and attempt must match the sealed history in that slot. `current` is
never inspected or locked: another attempt's live process, journal or hold does
not prevent archive lookup. At most 256 archive entries and the exact terminal
custody directory are searched. Missing, unreadable, changed or duplicate histories
refuse recovery. The selected root stays locked and its sealed snapshot is
revalidated before effects and after verification.

Before replay, the receipt client compares central identity and the complete
preceding Started request and acknowledgment, including operation, launch binding,
grant, guardian, reservation and phase lineage. Existing central terminal receipts
must match local sequences, request digests and acknowledgments. A result without
its Stopped predecessor is a contradiction. Only missing Stopped/result outboxes
are replayed, in that order. Frozen and registry-refresh profiles use the existing
typed enrolled worker client. Result serialization must equal the saved bytes;
the original pushed Git headers come from sealed source history. No new operation
or report ID is allocated. Each effect is followed by an inventory read, and a
retry checks inventory again rather than trusting local acknowledgments.

Success requires matching central terminal receipts, compute release and delivery
handoff for this binding. The action never changes owner settlement gates, deletes
history, clears a slot hold, destroys a sandbox or admits a new attempt. JSON
output and `receipt-recovery-<attempt-id>.json` beside the slot's archives record a
fixed reason code, the binding and verified facts. The audit contains no outbox
bytes or credentials. Unknown network outcomes require retrying the same command;
a central receipt mismatch requires owner investigation.

## Server integration still required

Per the supervisor brief, server calls are isolated behind `ReceiptClient` and
exercised with a fake. The production inventory adapter currently returns
`server_receipt_inventory_contract_pending` **without replaying anything**. The
CLI and recovery engine are implemented, but production recovery and machine
upgrade convergence cannot be qualified until this adapter is connected.

The server companion is aq-server task
`feed834b-3690-4322-99d4-c976e5cc4ec5`. The supervisor owns coordination with the
available-slot diagnosis task `6d0bf7d0-4b12-434a-b284-9de3cb264841` and slot identity
recording task `5d1e2f30`. This change does not change those commands or contracts.
No new HTTP method or path is assumed here. The pending wire contract must map:

- An inventory query scoped to machine, node, original boot, slot, generation and
  attempt. The worker retains the sealed journal digest, original Started
  sequence/request/acknowledgment, and terminal sequences/bytes/digests/headers.
- An inventory response that correlates that scope and Started lineage, identifies
  missing terminal sequences, and supplies existing terminal receipts with their
  sequence and request digest. It must also attest compute release and delivery
  handoff for this attempt, independently of another occupant of the slot.
- Typed refusals for missing, changed or ambiguous evidence; identity, Started
  lineage or receipt conflicts; seal mismatch; and an owner settlement gate.
  `ServerRefusal` maps these to distinct worker audit reasons. Unknown transport
  failures remain `recovery_transport_unknown`, never evidence of absence.

Replay already uses the existing normal Stopped and result POST implementations.
If the companion requires a recovery envelope for seal verification, its adapter
must carry the original sealed records and saved headers without replacing the
normal client's publication behavior. The exact method/path and wire DTOs remain
pending publication by the companion; the internal trait is not a wire schema.

Focused checks use the existing `aq-worker` binary test target. They cover missing
acknowledged terminal receipts, a partially recovered retry, independent archive
lookup with a locked reused slot, byte/header preservation through loopback native
HTTP, identity/receipt/sequence/lineage conflicts, unavailable evidence, settlement
verification, and repeat recovery as a new worker invocation. These are synthetic
histories and fake server responses, not live server or upgrade qualification.
