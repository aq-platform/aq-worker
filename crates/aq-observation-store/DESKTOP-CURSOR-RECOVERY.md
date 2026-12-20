# Desktop observation transport incident 45814e55

## Follow-up for another restart during the gap

If the service restarts again before cursor recovery, the committed boot
can differ from the current registration. For an owner exactly one revision
ahead, the worker now also accepts the matching receipt for its pending
`AdvanceBoot` as evidence to **report** the gap. It verifies the server's
current owner, the current registration and the untouched spool endpoint.
Missing receipts or a status response alone leave this case blocked.

The companion server must verify the immutable receipt and receive this
worker's report on its current registration before an owner can recover the
cursor. Neither a report nor a restart skips any sequence. The marker,
pending operation and sealed outbox remain unchanged until authorized
recovery. The new test
`gap_survives_another_restart_after_the_previous_boot_committed` exercises
this sequence with a format-5 store from the preceding worker release.

## Original incident evidence

Task: ae5a6c8d-cf7b-4d9e-9c1a-5b6f7e8a9ca5.

## Duplicate evidence and dependency

The operator's comment f3a0bc12-1b4c-4d6e-8f70-8b9c0d1e2f30 reports a
local `claude_docker` source registration at 22:28:02Z, followed by no server
source row because node transport activation failed. Worker a90cc889 and server
8572af5f had server cursor 76733, worker ACK 76834 and retained 76835..77094.
The 101 acknowledged records 76734..76834 are no longer retained locally.
This is transport recovery, not a missing launch registration.

`aq task show 1391a2aa-7a7a-4353-9f3f-effd2ea4c6fe --json` returns a completed,
unverified recovery task naming these exact cursors and refusal messages.
That task's worker implementation is already in the supplied tree. The owner
identifies worker PR #265 (5950f8b0) and companion server PR #768. The companion
server task is cad935ac-29ed-4a71-8e10-0c905a55b8f9; reading it from this
sandbox returned `not_found`, so its implementation/deployment is unverified.

Recovery task 1391a2aa and the companion server baseline are dependencies of
this incident's resolution. This file records the relationship for handoff;
it does not create a graph dependency or close the incident. The owner's
comment 0aef3009 requires verification on the deployed pair before duplicate
closure. No deployment, live attempt, graph mutation or task closure was done.

## Existing worker behavior and added regression

`LocalIntent::cursor_gap` samples authenticated status and reports server
cursor below local ACK, preserving owner/boot/marker checks. `Service::activate`
reports the gap after boot recovery fails, then retries the same durable boot
request. `recover_boot` only installs the boot once the server's current cursor
is at least local ACK and below the retained next sequence. A subsequent resume
activates transport and sends the original sealed packet. These checks must
stay in place: a local cursor reset cannot reconstruct lost acknowledged facts.

The new existing-binary regression
`node::recovery::server_behind_ack_by_101_blocks_fresh_attempt_until_authorized_recovery`
uses a receipt-backed ACK of 102 and server cursor 1, translating the incident
by 76732. It retains 32 records (the raw fixture has a 256-record quota), rather
than the incident's 260. It registers a fresh attempt while transport is held,
checks the exact gap/owner evidence and absence of premature uploads, then
models the server-authorized baseline. It checks unchanged sealed-packet replay,
contiguous retained/fresh sequences, fresh text/tool events and recovery logging.
The server baseline is explicitly simulated; this is not live verification or
proof of server ledger behavior. Existing recovery tests cover unchanged
cursors, conflict retry and idempotent restart after authorized recovery.

## Technical handoff to server/operator

Confirm the companion server implementation is deployed with a worker containing
1391a2aa. The authenticated cursor-gap report endpoint returns 204 for an
accepted report; that response alone must not be treated as baseline authority.
The server must authorize and durably record the lost range 76734..76834 for
the exact node/store/owner, and publish accepted-through 76834 through current
transport status and boot-operation replay. Validate against fresh owner revision
and boot evidence, rather than applying these historical numbers blindly.
The worker can then retry its immutable boot request and drain 76835..77094.
No worker production-code change is justified by the supplied incident evidence:
the existing recovery implementation already supports this direction of skew.

For live verification, record the exact deployed worker/server revisions, node,
boot and owner; preserve the gap report and authorized server loss disposition.
Observe transport activation and retained receipt progress, then use an
already-authorized desktop attempt to correlate its local source registration,
server observation source row and increasing text/tool observation sequences.
Only that evidence can establish acceptance criterion 3 and support duplicate
closure. The scoped sandbox has no live desktop/deployment interface.
