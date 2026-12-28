# Available-slot diagnosis evidence

Worker contract for aq-server task `6d0bf7d0-4b12-434a-b284-9de3cb264841`.
This is an additive extension of `held_slot_diagnosis_v1`, diagnosis schema 1.
The server must dispatch the scoped diagnosis even when its fresh availability
inventory says the requested slot is available. Availability never proves stop.

The receiver passes the job's `boot_id` as `--expected-boot-id` along with
`--expected-attempt-id`, `--expected-generation`, `--node-id`, and `--slot`.
When the local hold marker is absent the diagnosis has `journal_attempt: null`
and an `available_slot` object. Other diagnosis fields retain their existing
meaning. Scope is the enclosing node, slot, expected attempt and generation;
`boot_id` inside the evidence is the observed journal boot, not an echoed request.

| Field | Type | Meaning |
| --- | --- | --- |
| state | stopped / running / unknown | Exact requested attempt's physical evidence |
| reason | fixed gap code or null | Unknown reason; equals enclosing missing_evidence |
| launched | boolean or null | Positive native launch/stop history or live observation gives true; null means unproven |
| boot_id | UUID or null | Observed requested attempt's journal boot |
| generation | u64 or null | Observed requested attempt's assignment generation |
| journal_revision | u64 or null | Validated sealed snapshot revision |
| stop_proof_digest | digest or null | Validated NativeStopped proof digest; only present for stopped |
| reused_by_attempt_id | UUID or null | Different attempt found in this slot's current journal; never stop proof for the requested attempt |
| inventory_stale | boolean or null | Available inventory disagrees with unresolved current journal custody or a live requested host; false means current journal records stop; null means undetermined |

`stopped` requires a validated journal `NativeStopped` entry for the exact
attempt/boot/generation. Existing journal validation checks stopped phase, kernel
ECHILD, guardian identity, launch scope, revision and proof digest. This digest
is local physical stop evidence, distinct from a server stopped receipt digest.
An old running entry, an empty slot, slot reuse, and a missing process are never
stop evidence. `running` requires a fresh `SessionHost::observe_existing` check
of the exact guardian, unexpired permit and live process identities. That API
neither renews the permit nor stops or resumes the host.

`unknown` includes missing/unreadable history, `expected_boot_mismatch`,
`expected_generation_mismatch`, `physical_stop_missing`, `slot_state_changed`,
`ambiguous_attempt_history`, or `history_scan_limit`. Missing expected boot or
generation also yields unknown. Observed mismatching boot/generation can be
reported for comparison but cannot authorize a stop. A receiver rejects any
non-unknown result without exact boot/generation, or stopped without its digest.

Only the requested slot is inspected: current, exact terminal custody, and at
most 256 archives. Published snapshots are read without the running owner's
recovery lock, validated twice, and directory identity/revision checked. The
selected snapshot is checked again after host observation. No journal repair,
pending-file replay, process control, or other slot access occurs. If history
was pruned, the old stop is unknown even if a new occupant is named. Multiple
histories naming the requested attempt are conservatively ambiguous.

This schema does not assert source retention or release a compute claim by
itself. The server must match its authoritative attempt scope and evaluate the
remaining replacement blockers separately. Existing held-slot responses retain
their original receipt/output evidence and wire shape.
