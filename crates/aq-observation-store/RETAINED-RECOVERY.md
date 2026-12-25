# Retained native-key delivery recovery

This change addresses retained format-5 outboxes at worker revision
`661f58e750e6ea4a6b2f1479581409d4eae722b7`. A synthetic redb regression
reconstructs the old native-key output together with its registration and a
later canonical source. No production database is needed or modified.

A generation-1 registration keeps two distinct identities: the harness's native
session key and the owner's `aq.attempt/<attempt>/1` provenance key.
`Source::provenance_session_key()` now emits the latter, but old retained facts
can carry the former. Only that same registration's native key is a legacy
candidate, only at generation 1 with that canonical registration, and only when
the binding, source generation and parser history also match. Fresh ingress
continues to require the current provenance key. IDs, sequences, digests,
normalized accounting, dedupe state and sealed packets are never migrated.
Other provenance remains a recovery hold: the startup diagnostic identifies the
sequence, source, event and digest and which of the four checks failed. There
is no local skip, deletion, cursor reset or identity substitution. Preserve the
store and escalate that bounded diagnostic; arbitrary corruption has no
supported automatic repair.

Format 5's catalog fingerprint includes implementation source bytes, so even
this audit correction changes it. The opener explicitly accepts the exact
pre-change catalog fingerprint as well as the current one, before opening
redb. The marker and database metadata must agree. Unknown catalogs and older
formats remain refused. Neither old marker nor metadata is rewritten.

The worker's supported transport is `HttpOwnerPeer::batch` on
`POST /v1/worker/observations/batch`, using the unchanged CON03 packet and
`aq-observation-admission` BatchReply. The shared server `refusal` reducer
requires the exact enrolled key: native enrollment can accept legacy facts;
canonical enrollment returns `Provenance`. `UnknownSource` separately means
server enrollment is missing. A refusal covers every record of that
source/generation in the batch, including otherwise valid records. The server
records the refusal and acknowledges the whole sequence range. This is an
explicit incomplete-accounting disposition, not evidence that every fact was
accounted. The worker logs the source, generation, reason, packet identity,
digest and sequence range before applying the receipt, even for orphan sources.
The server's receipt/refusal records are the durable reconciliation evidence;
local logs must be retained by the supervisor. A lost reply replays the same
sealed packet and server disposition before local acknowledgement can advance.

## Operator verification required at rollout

Use the ordinary authorized service deployment and attempt workflow; do not
edit the retained store or launch another attempt from this development sandbox.
For desktop node `863c386e-d38b-49a7-88c1-42bee4d9e4dc`:

1. Preserve service startup/delivery diagnostics and the server's authenticated
   transport status. Record worker revision, node boot, transport owner and
   accepted-through (previously 72255). A repeated recovery hold is an explicit
   refusal, not a hung attempt. Keep the original store intact.
2. Reconcile sequences 72256 through 72520 (265 outstanding records) against
   server batch receipts, source/generation refusals and admitted observations.
   Record exact packet IDs/digests/ranges and distinguish recorded accounting
   from acknowledged refusals. The task's snapshot has nine legacy mismatches
   and 256 other records; source-wide refusal may affect more than nine records.
   Require each sequence to have a receipt-backed disposition; verify local ACK
   follows the server, including a retry after a lost acknowledgement. Never
   equate an advanced transport cursor with complete accounting.
3. Observe a fresh, already-authorized local attempt after deployment. Record
   its attempt ID/generation, durable started receipt, delivered catalog module,
   derived generation-1 source ID/key, server enrollment row and actual progress
   observations (assistant text/tool start/tool result). Confirm the same binding
   and increasing node sequence. A started receipt alone is insufficient.
4. If the fresh attempt has no source enrollment, record that separately as
   **server enrollment failure** with the attempt/catalog/source evidence and
   any `UnknownSource` disposition. Do not attribute it to local store opening.
   If enrollment exists but progress does not, retain the local collection and
   batch-refusal reason separately. Compare the hosted path only as evidence;
   it does not verify the desktop path.

The sandbox runs synthetic store, ordinary node-service and loopback HTTP
checks. It cannot deploy to the desktop, verify a subsequent real attempt or
read production enrollment/receipt rows. These rollout checks remain unverified;
this document is a handoff, not rollout evidence.

## Compatible format-5 releases

The store verifies the marker against the exact control catalog in database
metadata. Both must identify the current catalog or the same compatible
release in [retained_catalogs.json](src/retained_catalogs.json). A different
known marker still fails. Leave both files untouched during upgrades.

| Worker revision | Retained control catalog prefix |
| --- | --- |
| `661f58e7` | `bcb7569a` |
| `a90cc889` | `d04d2f59` |
| `18e5ac20`, `83fe9287`, `71fc9a76` | `51ca720f` |
| `0d08e774`, `61d4371b` | `1b89982d` |
| `16ac98e9` | `f98cfac5` |
| `c124a2c0`, `ec7e8e42` | `a1c031f3` |

For each release, reproduce the full digest with its seven source inputs in
`budget::catalog_digest` order. Review changes to codecs and control parsers
before retaining a release. These revisions share the same codecs and control
parsers. The changes after `a90cc889` to the hashed inputs concern transport
recovery, diagnostics, exports and catalog checks. Observation engine parser
authorization remains separate.

The [Codex large-record reader](../../docs/implementation/codex-large-records.md)
changes the source digests of two control parsers. Queued file-change and
spool-loss records from the retained releases keep their original accounting
and urgency when audited or acknowledged. New records use the new digests.
The same parser history and admission limits still apply.

The data file is outside the seven policy inputs so adding a compatible
release leaves the identity of newly created stores unchanged. The validation
code remains part of the policy hash. Verify a new entry by replaying its
retained packet across a boot, checking the marker bytes and reopening the
store. Use synthetic history only.

Any edit to a hashed input, even one that leaves the disk format alone, changes
the current catalog. `backend::tests::current_catalog_is_recorded` then fails
until the previous digest is retained here and the new one is recorded.

## Sandbox evidence

Runner-supplied baseline: `/aq/main`, revision
`661f58e750e6ea4a6b2f1479581409d4eae722b7`. Its seven catalog inputs (in
`budget::catalog_digest` order, with length-prefixed bytes and the existing
hash domain) reproduce the pinned catalog
`bcb7569a445f458e500301921ac2925008e9ba8a1722d0ce64dc2d3c9c4ae92c`.
The synthetic fixture stamps that fingerprint and exercises a nonzero
receipt-backed prefix, a retained native source and a later canonical source.

Checks use `CARGO_TARGET_DIR=/tmp/aq-target`, `CARGO_HOME=/tmp/aq-cargo` and
`CARGO_INCREMENTAL=1` (the first invocation inherited the sandbox's incremental
setting). No build outputs are retained in the worktree.

- `cargo test -p aq-observation-store --locked --test local_intent retained_native_registration -- --nocapture`:
  pre-fix regression failed with `fact source scope` (exit 101, one failed).
  The first invocation had a fixture module-path compilation error; it was
  corrected before observing the regression failure.
- `cargo test -p aq-observation-store --locked --test local_intent`:
  passed, 31 tests including seven recovery tests, exit 0.
- `cargo test -p aq-observation-store --locked --test store --test diagnostics --test boots --test readers`:
  passed, 18 tests, exit 0.
- `cargo test -p aq-observation-store --locked --test local_intent node::recovery -- --nocapture`:
  final-source recovery tests passed, seven tests, exit 0.
- `cargo clippy -p aq-observation-store --locked --all-targets -- -D warnings`:
  passed, exit 0.
- `cargo fmt --package aq-observation-store --check`: passed, exit 0.
- `python3 scripts/build-budget.py --base-dir /aq/main`: passed, exit 0;
  full comparison with `/aq/main`, 105 integration test binaries (limit 105),
  aq-worker library 67938 lines (limit 67938).

An existing related path remains visible during reconciliation: `reader.rs`
source-change and generation controls construct native-key provenance even
when the registration also has a canonical key. A canonical enrollment may
refuse those controls under the same supported disposition. This change keeps
the control parser identities and historical accounting/quota interpretation
intact; it does not change that producer path or server enrollment.
