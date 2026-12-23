# PR description: expose held-slot identity for diagnosis requests

Held-slot reports previously listed only a slot, hold code and onset time, so a
supervisor could not name the binding checked by the diagnosis receiver. Reports
now include a typed `identity` from the bounded, validated current journal,
including its originating boot when the hold survives a worker restart. Missing,
corrupt, busy or changing evidence produces an explicit unknown identity without
omitting the held slot. Slot release and source retention behavior are unchanged.

The enrolled receiver returns `assignment_mismatch` with a bounded
`details.expected_identity` so a supervisor can retry a known binding using a
new operation ID. Both installed receiver variants exercise matching requests,
identity mismatches, and unknown journal evidence.

The exact worker-machine and diagnosis contracts, field names, request mapping,
and required aq-server ingestion/supervisor projection are in
[the wire contract](../operations/held-slot-identity.md). In particular,
`slot_availability.unavailable[].identity` is tagged by `status`; known contains
`attempt_id`, `assignment_generation`, `boot_id`, and unknown contains
`missing_evidence`. The envelope boot remains the reporting boot. No aq-server
files are changed. Hosted CI and publication are left to AQ.

Validation used `CARGO_TARGET_DIR=/tmp/aq-target`, `CARGO_HOME=/tmp/aq-cargo`,
and `CARGO_INCREMENTAL=1`. Python used `PYTHONPATH=/tmp/aq-python` and
`PYTHONDONTWRITEBYTECODE=1`.

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-worker --locked --all-features --bin aq-worker service:: -- --test-threads=1` | 67 passed, 1 existing test ignored (requires real `AQ_GIT_TEST_BINARY`) |
| `cargo test -p aq-machine-load --locked --lib slot_availability::` | 2 passed |
| `cargo test -p aq-node-service --locked --all-features --lib supervisor::tests::recovery::` | 31 passed |
| `python3 -m pytest -p no:cacheprovider packaging/service/tests/test_install.py -k 'held_slot or available_slot or hold_diagnosis'` | 102 passed, 105 deselected |
| `cargo clippy -p aq-worker --locked --all-features --bin aq-worker -- -D warnings` | Passed |
| `cargo fmt -- --check` | Passed |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Passed full comparison; 105 test binaries, limit 105; supplied main `fc1845173c868f363b0760b0dfbf93a203048333` |

AQ's fetch returned main `fc1845173c868f363b0760b0dfbf93a203048333`, which is
already the checkout's head; no merge or conflict resolution was needed. The
local diff was reviewed. No commits or pushes were made from the sandbox.
CI for the published PR head remains pending; the full workspace suite and the
ignored real-aq-git retention test were not run.
