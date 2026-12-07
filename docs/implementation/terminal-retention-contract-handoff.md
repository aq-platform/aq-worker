# Terminal retention contract compatibility handoff

Handoff task: `45f871c5-b997-435d-b098-455b809416e3`.
Worker implementation: `45b196e7-bc64-5d96-b0c2-9e6943199b61`.
Server implementation: `a55be1ae-31da-5b59-a66a-6d063db13a35`.

Reviewed published server candidate
[`83dea05e5bc1c0174b4b01214b7cd457bec0d1b1`](https://github.com/aq-platform/aq-server/pull/465)
on 2026-12-07 against runner-supplied worker main
`eedbadc848c9e18d38fa6e5f753730be0b839249`. The owner reports the three
PostgreSQL route tests passed and rollout is pending (handoff comment
`b5bd1d32-e79a-55f7-8490-97016d4e45b1`). That is attributed server evidence,
not a database run in this worker sandbox.

## Consumable pin

The exact upstream README and eleven fixture documents are copied under
[`protocol/pinned/terminal-retention`](../../protocol/pinned/terminal-retention/source.json),
with SHA-256 hashes and the candidate revision. The pin also records hashes of
the reviewed upstream type definitions, route, migration, tests and package
manifest. The candidate publishes no JSON schema in this directory.

The worker uses `aq-admission =0.1.13` from
`vendor/aq-admission-0.1.13`, including `LaunchBinding`, `ArtifactRef`, `Digest`
and `control::LaunchOwner`. The candidate's `crates/aq-admission/src/control.rs`
is byte-identical to the worker's vendored file. Both endpoints use
`aq-session-protocol =0.1.0`; the worker's local session crate has been
refactored, so its whole source is not byte-identical to the server's vendor
copy. The fixture tests exercise the worker's actual resolved shared types.
The sandbox contract `aq-admission =0.3.2` is a separate dependency.

New wire types live in server-only `aq-profiled-state =0.1.0` (`publish=false`),
module `terminal_retention`: `Request`, `Owner`, `RetentionIdentity`,
`Receipt`, `Disposition`, `RefusalCode`, `Refusal`, `Reply`. These types are
not supplied by worker dependency `aq-admission =0.1.13`. The parent can
implement the separately pinned v1 wire contract without changing that
dependency. It must not expect `ControlReply` or `TransportDocument` to gain
variants from this server candidate. The compatibility test confirms that
the current control decoder rejects the new reply.

## Request and response correlation

Operation `attempt.terminal_retention.confirm` uses
`POST /v1/worker/profiled/terminal-retention`, node authentication, JSON and
an 8192-byte request bound. A delegated attempt permit is refused. Send the
original journal binding (including its original boot), the exact
`CurrentPhase::Stopped` owner, grant and stopped receipt, and an existing
retention identity. A 403 from publication proves none of these facts.

The source identity maps directly from the input `TransferManifest`:
`artifact_id`, `manifest_digest`, `checkpoint.hex`. Only the admitted input
export or an exact server-recorded retained `ArtifactRef` can confirm.
`quarantined_sandbox` always refuses. A different sandbox HEAD never replaces
the admitted checkpoint. Keep both original checkout and quarantined sandbox.

`Reply` is tagged by `outcome`: `confirmed { receipt }` or
`refused { refusal }`, both HTTP 200. Unlike `ControlReply`, it has no
`kind/body` envelope or delivery nonce. The receipt contains schema version,
operation id, request digest, node/attempt/task ids, disposition, owner,
grant id, stopped receipt, retention identity, server retention reference and
recorded time. The disposition is `terminal_retention_confirmed`.

The digest is SHA-256 over compact JSON with recursively sorted object keys.
The fixture's digest is
`eb5b677d31c8e6c7d348892b4ae58c406be53d45837312cacdb02c27fbf3c751`;
the worker's resolved types and digest implementation reproduce it. Correlate
the entire receipt with the durable request and known node/task/attempt before
using it as evidence. The source reference is `aq.source-export/<artifact_id>`
version 1; its digest is a server reference digest, not the manifest digest.

Migration 0231 stores one immutable receipt per attempt and one operation id
per node. The route checks ownership, then replays an existing matching
request digest before examining current state. A changed request or a new
operation for an already confirmed attempt gets `operation_conflict`.
Persist the original operation and request bytes before sending. Retry those
bytes after uncertain delivery or HTTP 503 Busy. HTTP 400 is a malformed
request; 401/403 are credential failures. None authorizes local detachment.

## Refusal and next action

Every refusal preserves the local hold and artifacts. The published README
contains the exact action strings and precedence; the actionable mapping is:

| Code | Required next step |
| --- | --- |
| `unknown_attempt` | Keep hold; escalate ownership to owner. |
| `operation_conflict` | Recover and resend original recorded request bytes. |
| `binding_mismatch` | Use original journal binding. |
| `owner_mismatch` | Use owner/grant from stopped reconciliation. |
| `retention_quarantined` | Keep quarantine; identify admitted export or retained receipt. |
| `stop_not_recorded` | Report guardian stop or reconcile before retry. |
| `stopped_receipt_mismatch` | Use stopped reconciliation receipt. |
| `retention_unknown` | Keep hold; escalate missing server retention. |
| `retention_identity_mismatch` | Keep hold; escalate differing retention identity. |

The six published refusal fixtures cover unknown, unrecorded stop, unknown
retention, retention mismatch, quarantine and operation conflict. Binding,
owner and stopped-receipt mismatches are also present in the reviewed server
route test source. Worker fixture checks verify correlation and actionable
responses; they do not execute the server's refusal decisions.

## Evidence and integration boundary

The added module in the existing `native_control` test binary verifies all
four request fixtures against resolved worker identity types, both published
file hashes, the receipt's request digest and identity correlations, retention
reference, and all six refusal fixtures. It also checks that a changed
checkpoint changes the digest and that confirmation cannot decode as a control
grant.

The reviewed server route tests are:

- `a_stopped_attempts_retention_is_confirmed_once_and_replayed_exactly`:
  initial confirmation plus two identical retries, one record, unchanged
  authority/results/claim snapshot; this test uses a retained receipt.
- `unknown_mismatched_and_quarantined_identities_keep_custody`.
- `an_unknown_attempt_and_a_running_one_are_refused_without_a_record`.

The pure server decision tests additionally cover admitted source export
confirmation and retention identity matching. The route's only write is the
confirmation insert; it does not change hot authority, results, source
retention or task claims. A finished physical attempt is required; this
receipt does not establish task completion or release its claim.

This review establishes compatibility for parent implementation against
the exact candidate. Deployment availability must be verified before production
use. The parent still owns the durable worker request/receipt path, safe local
slot detachment, usable-capacity advertising, quarantine/mismatch preservation
and live slot validation. No service was restarted, no hold was removed, no
production endpoint was exercised, and no parent task was completed here.
The reported nine advertised idle slots and six holds are historical input;
this sandbox has no observed before/after slot count or independent assignment.

Evidence was recorded on this handoff in comment
`73bc92cc-290b-4236-8298-d99d831a099e`. Direct delivery to the parent with
`aq message send --to task:45b196e7-bc64-5d96-b0c2-9e6943199b61 -`
was refused (exit 14, `scope_denied`): the installed grant permits only this
task's subtree, excluding its parent. Owner relay/release was requested through
`aq question ask`, decision `02b769c6-3a39-423f-bf1b-b269fb8a90c5` (pending).
Direct parent delivery and release of its dependency remain unconfirmed;
the handoff acceptance criterion is therefore only partially satisfied.

## Checks

Run from the worker root with build output under `/tmp`:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
cargo test -p aq-worker --locked --all-features --test native_control terminal_retention -- --nocapture
cargo clippy -p aq-worker --locked --all-features --test native_control -- -D warnings
cargo fmt -- --check
python3 scripts/build-budget.py --base-dir /aq/main
```

The targeted test command passed all three tests (13 unrelated tests filtered
out). Initial iterations failed to compile because a validation trait was not
imported and the `LaunchOwner` validator is private; those checks now use the public
trait and nonnil owner ids. A subsequent assertion exposed the distinct
operation ids of the refusal requests; each refusal now correlates with its
matching request fixture. The final focused test run passed.

The budget command passed against `/aq/main`: 105 integration binaries and
67,668 worker library lines, both unchanged. The main baseline is the
runner-supplied revision named above. The final formatting check passed (exit
0); the focused Clippy command passed with warnings denied (exit 0).
