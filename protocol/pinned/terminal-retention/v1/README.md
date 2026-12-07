# Terminal retention confirmation v1

Operation `attempt.terminal_retention.confirm`. Server task
`a55be1ae-31da-5b59-a66a-6d063db13a35`, for worker implementation
`45b196e7-bc64-5d96-b0c2-9e6943199b61` (handoff
`45f871c5-b997-435d-b098-455b809416e3`).

A worker node still keeps an attempt locally (its original checkout, a
quarantined sandbox, a slot hold) after the attempt stopped and its
publication grant expired, so publishing a result returns 403. This operation
lets the node confirm, under its node credential, that the server holds:

- the exact attempt, owned by this node, with its original launch binding,
  owner (`reservation_id`, `guardian_id`, `launch_id`) and `grant_id`;
- its recorded guardian stop (`profiled_stopped_receipts`, the
  `stopped_receipt` of reconcile `CurrentPhase::Stopped`);
- its existing retention identity: the verified input source export (the
  admitted head) or a retained receipt the server recorded.

It **grants nothing**. It does not renew execution or publication authority,
create a result, publish or accept quarantined material, release retained
source or artifacts, release the task claim, settle effects or complete a
task. A confirmation is recorded once per attempt
(`profiled_terminal_retention_confirmations`, migration 0231) and is
immutable. The worker may use the receipt as server evidence for a local
terminal detachment; what the worker then keeps or frees locally is the
worker's decision. Settling the task stays with the owner and the existing
disposition, retry and settlement paths.

Types: `crates/aq-profiled-state/src/terminal_retention.rs`. Server:
`crates/aq-server/src/profiled_execution/terminal_retention.rs`. Examples:
`fixtures.json` (checked by `cargo test -p aq-profiled-state terminal_retention`;
the confirmed receipt's `request_digest` is the digest of `request`).

## Route and authentication

`POST /v1/worker/profiled/terminal-retention`, `Content-Type:
application/json`, `Authorization: Bearer <node credential>`, body at most
8192 bytes. A delegated attempt permit is refused (403): it is execution
authority, not custody. The node's current boot does not matter: the binding
is the original one, including its old `boot_id`.

| Status | Meaning |
| --- | --- |
| 200 `{"outcome":"confirmed","receipt":…}` | Recorded, or the recorded one replayed. |
| 200 `{"outcome":"refused","refusal":…}` | A disposition: nothing was written. |
| 400 | Malformed request (schema version, nil identity, bad checkpoint, unknown field). |
| 401 / 403 | Credential missing, revoked, or delegated. |
| 503 `Busy` | Lock contention; retry the same bytes. |

## Request

```json
{
  "schema_version": 1,
  "operation_id": "<uuid, node-scoped idempotency key>",
  "binding": { "...": "original LaunchBinding from the attempt journal" },
  "owner": {"reservation_id": "…", "guardian_id": "…", "launch_id": "…"},
  "grant_id": "<CurrentPhase::Stopped.grant_id>",
  "stopped_receipt": {"id": "aq.native-stopped/<attempt>", "version": "1", "digest": "<hex>"},
  "retention": {"kind": "source_export", "artifact_id": "…", "manifest_digest": "<hex>", "checkpoint": "<40 or 64 hex>"}
}
```

`retention` is one of:

| kind | Fields | Confirmed when |
| --- | --- | --- |
| `source_export` | `artifact_id`, `manifest_digest`, `checkpoint` from the attempt's input `TransferManifest` (`checkpoint.hex` is the admitted head) | the attempt's linked, verified export has exactly these values |
| `retained` | `receipt` (`ArtifactRef`) | the attempt's hot state records `retention: retained` with exactly this receipt |
| `quarantined_sandbox` | `checkpoint` | never: always `retention_quarantined` |

## Receipt

`schema_version`, `operation_id`, `request_digest` (SHA-256 of the request's
sorted-key compact JSON), `node_id`, `attempt_id`, `task_id`, `disposition`
(`terminal_retention_confirmed`), `owner`, `grant_id`, `stopped_receipt`,
`retention_identity` (the request's), `retention` (the server's reference:
`aq.source-export/<artifact_id>`, the same reference a lost-attempt release
records, or the retained receipt) and `recorded_at_ms`.

## Refusals

`refusal` is `{schema_version, operation_id, attempt_id, code, action}`. The
action is fixed per code. Every refusal leaves the server unchanged and the
worker keeps its checkout, sandbox and hold. Checks run in this order, so an
identical retry gets the same answer while the record is unchanged:

| Code | When | Action |
| --- | --- | --- |
| `unknown_attempt` | no profiled attempt with this id on this node (another node's is indistinguishable) | keep the hold; escalate to the owner |
| `operation_conflict` | the attempt is already confirmed by another request, or this operation id was used for another request | retry with the original request bytes |
| `binding_mismatch` | binding differs from the recorded launch binding | send the journal's original binding |
| `owner_mismatch` | owner or grant differs | send owner and grant from `CurrentPhase::Stopped` |
| `retention_quarantined` | `retention.kind` is `quarantined_sandbox` | keep the quarantined material; name the admitted export or a retained receipt |
| `stop_not_recorded` | no finished guardian stop with its receipt bytes (still running, unknown, not started, or a lost-attempt release) | report the stop or reconcile, then retry |
| `stopped_receipt_mismatch` | `stopped_receipt` differs from the recorded one | send `stopped_receipt` from `CurrentPhase::Stopped` |
| `retention_unknown` | the server has no such retention for the attempt (no linked export; hot retention not `retained`) | keep the hold; escalate to the owner |
| `retention_identity_mismatch` | the named retention differs from the server's | keep the hold; escalate to the owner |

`operation_conflict` is evaluated right after ownership: a recorded
confirmation replays for exactly the same request (same digest) and
otherwise refuses, before the record is examined again.

## Live case (not observed by this server change)

Attempt `fe520f9f-c3c4-5329-9c9e-72e35c528e02`, admitted head
`5c36db931c8739f129ec7adccf91f558a68cd22d`: the worker sends
`source_export` with its input manifest and that checkpoint, keeps the
credential-quarantined sandbox, and never names it as retention.
