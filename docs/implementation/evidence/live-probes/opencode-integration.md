# OpenCode live integration evidence

Task: `87b7ecb6-e317-4913-979b-da2a4488a230`.
Evidence reviewed on 2026-12-21 UTC. This document consolidates retained
records; this consolidation attempt did not deploy a worker or run a live probe.

The current criteria require provider **ollama**. Supervisor comment
`84a0156f-0000-4000-8000-000000000149` (2026-12-21T00:46:37.731Z)
supersedes the earlier OpenAI qualification request, citing the owner's
2026-12-11 request / task `385a723e`. It identifies the existing Ollama probe
as criterion 1 evidence. An OpenAI login or new OpenAI run is not required by
the current assignment.

## Successful workspace edit and publication

| Record | Value |
| --- | --- |
| Probe task | `d26cbd97-07d1-47f7-8892-3f8cbc4213d1` |
| Attempt | `2cb3257a-c1dc-59ba-904b-6292ca8ee149` |
| Result/report | `355c3e09-baed-4b81-81d2-279abc87d1de` |
| Result revision | `e47f90658ed358b56343781af4c30ba839ba947228e4a255e174f9556ab69a1f` |
| Harness / model | `opencode` / `ollama/qwen3.8:27b-96k` |
| Probe report time | `2026-12-15T00:02:37Z` |
| Node / worker version | Desktop `863c386e`; `0.5.1+aa5f20fd`, per probe task and report |
| Source base | `f92754e245e3919d054eaaf4acbbfbb9fee12d4c` |
| Published source head | `e20ac30a51f607c2e75659b634c7c1cd83688f0b` |
| Recorded ref | `refs/heads/aq/d26cbd97-07d1-47f7-8892-3f8cbc4213d1` |
| Retained patch | 4,985 bytes; SHA-256 `8da6f8cf5ecbc1f2e46ba25a67f42cd8cd078e456686ddf2f25d71552183f1d4` |

`aq run result.review.show -p report_id=355c3e09-baed-4b81-81d2-279abc87d1de -p revision=e47f90658ed358b56343781af4c30ba839ba947228e4a255e174f9556ab69a1f --json`
returned `process_outcome=success`, `work.state=pushed_ref`, the source head
above, and an empty pending-effect list. The retained conclusion records
OpenCode exit 0 and copy-back of the probe report.

The same command with `result.review.patch` returned the complete base64
patch. Decoding it and checking its byte count and SHA-256 confirmed the
values above. It adds only
`docs/implementation/evidence/live-probes/opencode-probe-1.md`.
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor e20ac30a51f607c2e75659b634c7c1cd83688f0b main`
exited 0: the published edit is in supplied main
`4ac1f5f2586fb47b79a38f7d5bb575a906e352a5`.

The [probe report](opencode-probe-1.md) records its environment, workspace edit,
format check and credential scan. The worker version is a reported version,
**not a release artifact digest**. Deployment of the result-path fix described
in [the investigation](../opencode-result-path/investigation.md) is still
unverified. Source inclusion and a successful result do not establish which
worker artifact was deployed.

## Proven cancellation of a separate live attempt

The authoritative supplied record is supervisor comment
`84a0156f-0000-4000-8000-00000000014e`, created
`2026-12-21T00:48:41.526Z` on the integration task. `aq comment list --limit 20 --json`
returned this comment during consolidation.

| Record | Value |
| --- | --- |
| Cancel-probe task | `84a0156f-0000-4000-8000-000000000143` |
| Live attempt cancelled | `34bd7acb-f806-5a0d-9e65-981a3c26aabe` |
| Harness / provider / model | `opencode` / `ollama` / `Qwen4-35B` |
| Node / slot / session | Desktop `863c386e` / 2 / `e49ed4a2` (abbreviated as supplied) |
| Started | `1797814009259` ms (`2026-12-21T00:46:49.259Z`) |
| Cancel operation | `84a0156f-0000-4000-8000-00000000014d` |
| Cancel requested | `1797814029617` ms (`2026-12-21T00:47:09.617Z`) |
| Proven stopped | `1797814047132` ms (`2026-12-21T00:47:27.132Z`) |
| Stop receipt | `ce30b78f9ee899c2a76d145f1ec19894310e52179bf11d390a4431a4b278f389` |
| Recorded state | `status=finished`, `stop=stopped`, `holds_task=false` |

The supervisor observed a live peer with recent output before requesting
cancellation. The route required only `ollama`, with no OpenAI login lease.
This is evidence for criterion 3. Later results or the completed state of the
cancel-probe task must not be substituted for this exact attempt and receipt.
This sandbox has no scoped command to independently query the stop record.

## Credential and observation limits

The probe report describes a workspace credential scan and classifies its
matches as pre-existing test/scanner fixtures. The historical retained patch
itself quotes a credential-shaped baseline fixture; its contents are not
reproduced here. The present probe report redacts that example. Thus the
historical result must not be described as having zero credential-shaped
bytes, and a shape match alone does not establish that a live secret leaked.

The current workspace and this new document were scanned during consolidation
using Python byte regular expressions for common API-key, token, JWT and private
key shapes. Among 4,042 files, 13 matching files were byte-identical to the
supplied retained task head; no changed-file match was found. The scan printed
paths only, never matching bytes. These are heuristic results, not proof that
all possible secrets are absent. This local check cannot verify the historical
live node logs, session logs, private home or result archive. No blanket
credential-free claim is made for those unavailable artifacts.

The environment model name demonstrates the selected Ollama route. It does
not prove AQ's event/usage attribution or gap-free ingestion. The permitted
commands expose retained results and comments, but no observation-event,
usage or node-log query. Criteria 2 and 4 remain unverified; see the deferred gaps below.

## Global supervisor scan summary

Owner comment `975e0741-19ba-435f-a573-05e245137556` (2026-12-21T04:18:53Z),
posted by the global supervisor for follow-up
`84a0156f-0000-4000-8000-0000000001c1`, reports counts only; no raw values
are reproduced here:

- Retained result `355c3e09` patch (4,985 bytes, SHA-256 `8da6f8cf...`):
  1 API-key-shaped string in the added `opencode-probe-1.md`.
- Full source scan at `e20ac30a`: 38 credential-shaped matches across 17 files
  (AQ 5, API-key 21, JWT 8, private-key header 4), mostly fixtures, evidence
  and docs. Authenticity was not established and no clean-result claim is made.
- Worker log sets for attempts `2cb3257a` and `34bd7acb` are unavailable and
  **unscanned**.

## Unverified gaps deferred to follow-up

Neither this sandbox nor the global supervisor (2026-12-21) has host access to
the enrolled node. The following are listed as unverified and deferred to
follow-up task `84a0156f-0000-4000-8000-0000000001c1` (which tracks the
operator-only records in `84a0156f-0000-4000-8000-0000000001c9` and the
credential-match classification in `84a0156f-0000-4000-8000-0000000001d0`):

1. Criterion 2: AQ session/event and usage records for attempt `2cb3257a`
   attributing provider `ollama`, and an observation-gap assessment. No
   permitted command exposes observation events or usage.
2. Criterion 4: credential scans of the worker/session logs for attempts
   `2cb3257a` and `34bd7acb` (unscanned), and classification of the
   historical result's credential-shaped match. The new evidence document and
   this task's workspace changes contain no credential material (see above).
3. Criterion 5: the deployed worker release artifact digest and its ancestry
   with respect to the result-path leak fix. Only the reported version
   `0.5.1+aa5f20fd` is known.

The supervisor was earlier asked for these records in message
`00984348-fa87-4d7c-92aa-d84e938574e1`; no reply arrived before this update.

## Delivery

Attempt/result IDs, the stop receipt and the gaps above are recorded here and
on the task. Supplied main `4ac1f5f2586fb47b79a38f7d5bb575a906e352a5` was
merged into the task branch (recorded merge commit
`473686fe340bc18dd0a2a9896c4351182df2d9bf`, clean, no conflicts), so this
document reaches main when AQ publishes the task branch. No production
operation, deployment or new live probe was performed by this attempt.
