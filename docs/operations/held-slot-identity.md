# Held-slot identity wire contract

Worker-machine schema 1 reports retain `slot_availability.node_id`, `boot_id`,
`observed_at_ms` and `unavailable`. Every `unavailable[]` entry retains `slot`,
`code` (the allowlisted hold code) and `since_ms` (the supervisor's observed hold
onset), and adds a required emitted `identity` object:

```json
{"status":"known","attempt_id":"<UUID>","assignment_generation":1,"boot_id":"<UUID>"}
```

The UUIDs are non-nil and `assignment_generation` is a positive u64.
`identity.boot_id` is the sealed journal's originating worker session, including
holds surviving restart. It can differ from the report envelope's `boot_id`,
which is the reporting worker's current session. Never substitute the envelope
boot or infer identity from attempt activity or a historical slot occupant.

If the worker cannot validate the binding, it still lists the slot with:

```json
{"status":"unknown","missing_evidence":"journal_missing"}
```

Unknown has no empty or guessed identity fields. `missing_evidence` is a fixed,
nonempty code: `identity_not_observed` (unenriched/legacy local history),
`native_template_unavailable`, `slot_state_unavailable`, `hold_unreadable`,
`hold_absent`, `slot_state_changed`, `current_state_missing`,
`recovery_in_progress`, `current_state_unavailable`, `journal_attempt_missing`,
`journal_format`, `journal_checksum`, `journal_node_mismatch`,
`journal_inconsistent`, `journal_missing`, or `journal_unreadable`.
Observations use bounded reads under the slot recovery lock and never write the
journal, release a slot, or change retained source custody. While a recovery or
source-transfer pass owns the slot (for example a retrying
`result_source_retention_failed` hold), the worker does not wait for that pass:
it reads the last published journal snapshot without a lock. The writer only
publishes by atomically renaming a complete, sealed snapshot, and a binding never
changes once reserved, so the report stays known. The worker checks the seal and
node, rereads the snapshot, and requires the state root and hold marker to be
unchanged around the read. `recovery_in_progress` means a pass owns the slot
before any binding is durable (no journal, or no attempt in it). A changing slot
is listed as unknown; inspect a later report for its identity.

For a `held_slot_diagnosis_v1` request, copy `identity.attempt_id` to
`expected_attempt_id`, `identity.assignment_generation` to `expected_generation`,
and `identity.boot_id` to the job's `boot_id`; use the report's `node_id` and
entry's `slot`. A matching identity returns `details.status = "observed"` with
the existing diagnosis, which can still contain evidence gaps. A mismatched
held-slot binding returns `ok = false`, `phase = "held_slot_diagnosis"`,
`details.status = "assignment_mismatch"`, and `details.expected_identity` with
the same known identity shape. If only a conflicting hold marker is available,
the expected identity is typed unknown with its missing-evidence code. No raw
marker text, local paths, credentials, or private error strings are projected.
Retry a known expected identity with a new `operation_id`; the same operation
replays its saved report. Existing node-enrollment refusals and available-slot
stop-evidence behavior are unchanged.

## aq-server follow-up (outside this worker change)

Accept and persist `slot_availability.unavailable[].identity` in worker-machine
schema 1 ingestion, including both tagged variants. Project it together with
`node_id`, `slot`, `code`, `since_ms`, and the envelope reporting `boot_id` and
`observed_at_ms` in a supervisor-readable node/slot read. Preserve the nested
originating boot separately from the current reporting boot. Also accept and
project diagnosis `details.status = "assignment_mismatch"` and its
`details.expected_identity`. Existing servers with strict field/status schemas
need these additions before this worker contract can be consumed. This task
does not change aq-server or claim that its supervisor reads already expose the
fields. Missing identity on older worker reports must be treated as unknown,
never as an empty known identity or inferred from historical activity.
