# Cancelled Codex workspace quarantine: bounded investigation

Task: `38058164-1c56-4c12-92f7-92f6066f3db2`, revision 2.
Investigation date: 2026-12-14. Source baseline supplied by the runner:
`58b9e1b052d7630c189331082dee2166faa37de2` (`/aq/main`).

## Incident correlation (metadata supplied by AQ)

| Field | Redacted disposition metadata |
| --- | --- |
| Attempt | `abbf3584-89ed-52b5-9eb1-b1b2cf7e6745`, generation 1 |
| Task | `89044351` (identifier as supplied) |
| Node | `54cc300b-63b0-41a1-a76f-88007c5e0f1c` |
| Boot | `ae2a91be-79ea-4deb-b95e-2f5a1ea2e4ad` |
| Slot | 6 |
| Installed candidate | `a14e5b3621cdf32fc1826c8708f7169ea8ef7e5f` |
| Native stop | 1797236918831 ms |
| Capacity hold | 1797236920147 ms, `credential_in_workspace` |
| Elapsed after stop | 1316 ms |
| Publication observations | Result feed, Results list, task PR/ref reads empty, per assignment |
| Matching entry / producer | Unknown; no credential bytes inspected |

These observations correlate one cancellation and subsequent hold. They do
not identify a matching path, establish that a real credential leaked, or prove
a detector false positive. The installed candidate is not the supplied source
baseline; the following trace describes this workspace, not an independently
verified trace of that installed binary.

## Source boundary

`native/runner/codex/running.rs` observes cancellation, stops the sandbox via
the pre-stop callback and then the session host, closes result intake, persists
stop evidence and reports stopped. Result retention follows confirmed stop.
This ordering permits a native stop to precede a later copy-back refusal.

`native/runner/recovery.rs::salvage_interrupted` reads the stopped primary
workspace and writable sibling trees. `projects::refuse_credentials` checks
both before `salvage_tree`, sibling application or primary synchronization.
`salvage_claim` also checks primary entries before writing. The typed
`CredentialRefused` maps through `workspace::salvage_hold` to
`credential_in_workspace`, with no matching path or content in the hold.
The refusal returns before `finish_stopped` and its source/result publication.
Recovery leaves the stopped sandbox in custody. Replaying unchanged entries
cannot clear a deterministic shape hold.

`aq-sandbox-archive/src/workspace.rs::credential_shaped` scans entry names,
file contents and symlink targets, including directory names. It recognizes
AQ agent credential and Claude subscription token shapes using
`aq-agent-channel`; it neither validates credentials nor infers their producer.
This native recovery guard is distinct from the Python OCI/template scanner
and the normal driver's known-secret/base-tree leak comparison. Neither a
filename nor a harness origin alone establishes that content is safe.

The fresh sandbox runner's `completion.rs` calls `finish_login` after stopping
the harness, before recording preservation or retaining results.
`subscription_login.rs` writes back and wipes the installed Codex home.
The focused cancellation test exercises that lifecycle with offline auth
placeholders. It does not establish which lifecycle the installed incident
used, or exclude a harness copying material into an output tree.

## Synthetic recovery evidence

`owner_cancel_quarantine_preserves_both_trees_and_pending_result` uses the
existing stopped FakeBackend and pinned outbox fixture, with owner-stop reason.
It assembles harmless shape strings at runtime only in temporary fixture
state. For both recognized families, it tests file contents, file names and
symlink targets in primary and sibling trees, replaying each refusal twice.
Assertions cover unchanged user checkouts, byte-identical pending submission,
no acknowledgment, no claim/report, and the same stopped sandbox identity.
After removing only the synthetic shaped entry from the fixture, recovery
copies both clean trees and returns the exact original pending submission.
This reproduces the protective refusal, not a proven incident-specific defect.

`cancel_writes_back_refreshed_login_and_wipes_before_preserve` additionally
checks that cancellation retains an existing user edit and makes no source
retention or finished-publication calls. It already checks refreshed login
write-back precedes stopped/preserved records and that the login home is gone.

## Disposition and handoff

No production detector or lifecycle change is justified by the available
metadata. Protection and held-slot custody remain unchanged. No held-slot
access, deletion, release, credential inspection or publication was attempted.
No real or unclassified credential material was used in fixtures or this note.

The scoped diagnosis `b824628b-b203-4188-996f-96b2618684a8` remains the missing
incident boundary. Both `aq task show <id> --json` and
`aq knowledge show <id> --json` returned API `not_found` (HTTP 404) in this
scope. The assigned task read succeeded and its comment list was empty.
There is no basis here to classify the producer as worker provisioning,
harness, legitimate credential quarantine or detector defect.

Handoff to that diagnosis: correlate the exact attempt, generation, node,
boot, slot and installed pin above; return only sanitized tree designation,
entry kind, detector family and a path classification that cannot contain a
credential. Production bytes, snippets and raw matching paths are unnecessary.
If worker-owned residue is established, reproduce its creation/teardown in
temporary state before fixing it. If a harness or legitimate credential is
established, retain this guard and route remediation to the responsible owner.
Any held-slot recovery remains outside this engineering assignment. No actual
incident recovery or slot release has been verified.

## Checks run in this sandbox

Rust commands used `export CARGO_TARGET_DIR=/tmp/aq-target`. No live provider,
held-slot access or production credentials were needed.

| Command | Observed outcome |
| --- | --- |
| `cargo test -p aq-worker --locked --all-features --lib salvage_refuses_workspace` | Exit 0; 2 passed |
| `cargo test -p aq-worker --locked --all-features --lib native::runner::recovery::test_archive` | Exit 0; 5 passed, including the new 12-case quarantine/recovery matrix |
| `cargo test -p aq-worker --locked --all-features --test sandbox_runner cancel_writes_back_refreshed_login_and_wipes_before_preserve` | Exit 0; 1 passed |
| `cargo clippy -p aq-worker --locked --all-features --lib --test sandbox_runner -- -D warnings` | Exit 0 |
| `cargo fmt --all -- --check` | Initially exit 1 on new fixture formatting; after `cargo fmt --all`, exit 0 |
| `python3 -B scripts/build-budget.py --base-dir /aq/main` | Exit 0; full comparison against supplied revision above, 105 integration binaries, 65271 worker library lines, unchanged |

A `python3 -B` inline check loaded the existing template scanner and scanned
only added lines in all three changed files: no matching credential shapes,
exit 0. This supplements runtime-only shape construction; it does not classify
the incident. Source diffs were reviewed against `/aq/main`. The full workspace
suite and live cancellation/slot recovery were not run.
