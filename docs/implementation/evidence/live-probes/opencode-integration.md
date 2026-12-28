# OpenCode integration operator evidence

Task: `84a0156f-0000-4000-8000-0000000001c1`.
Integration task: `87b7ecb6-e317-4913-979b-da2a4488a230`.
Collected on 2026-12-21 by attempt `97368b3f-565e-5f27-8a34-921aaa7f757f`.

This document was absent from supplied main
`4ac1f5f2586fb47b79a38f7d5bb575a906e352a5`. This record consolidates the
accessible historical evidence and the new retained-source scan; it does not
attest that the outstanding operator criteria are complete. The earlier
integration result `e638c523-03d1-4896-8d34-636c5ccf071e` is referenced by the
assignment but its document is not in this workspace.

## Global supervisor credential scan summary (comment 975e0741)

Recorded from owner comment `975e0741-19ba-435f-a573-05e245137556` on
integration task `87b7ecb6-e317-4913-979b-da2a4488a230` (posted
2026-12-21T04:18:53Z by the global supervisor; read with
`aq comment list --task 87b7ecb6-e317-4913-979b-da2a4488a230 --json`, exit 0).
Counts and shape types only; no raw values are reproduced here.

| Scope | Matches | By type |
| --- | ---: | --- |
| Retained result `355c3e09-baed-4b81-81d2-279abc87d1de` patch (4,985 bytes, SHA-256 `8da6f8cf…`) | 1 | API-key shape: 1 (in added `opencode-probe-1.md`) |
| Full source at main `e20ac30a51f607c2e75659b634c7c1cd83688f0b` | 38 across 17 files | AQ: 5; API-key: 21; JWT: 8; private-key header: 4 |
| Worker logs for attempts `2cb3257a` and `34bd7acb` | not scanned | unavailable |

The matches are mostly fixtures, evidence logs and documentation. Their
**authenticity is not established**: pattern matching cannot tell a real
credential from a fixture, and this is not a clean-result claim.
Classification of each match is task
`84a0156f-0000-4000-8000-0000000001d0`. The per-file breakdown is in
section 3 below.

## Unverified operator-only gaps

Cause: no host access (2026-12-21). Neither the task sandbox nor the global
supervisor can read host or operator records. These items moved to follow-up
task `84a0156f-0000-4000-8000-0000000001c9`. Until that task closes them they
are **unverified**:

| Gap | Attempt(s) | Status |
| --- | --- | --- |
| Worker release digest and credential-leak-fix ancestry (fix commit an ancestor of the deployed worker source) | `2cb3257a-c1dc-59ba-904b-6292ca8ee149` | unverified; see section 1 |
| Ollama AQ events/usage export (provider, model, usage, observation gaps) | `2cb3257a-c1dc-59ba-904b-6292ca8ee149` | unverified; see section 2 |
| Worker-log credential scan | `2cb3257a-c1dc-59ba-904b-6292ca8ee149` | unverified; not scanned |
| Worker-log credential scan | `34bd7acb-f806-5a0d-9e65-981a3c26aabe` | unverified; not scanned |

Classification of the source/patch matches above is tracked separately in
`84a0156f-0000-4000-8000-0000000001d0`.

## 1. Historical worker release and fix inclusion: unverified

Successful probe attempt: `2cb3257a-c1dc-59ba-904b-6292ca8ee149`, task
`d26cbd97-07d1-47f7-8892-3f8cbc4213d1`, result
`355c3e09-baed-4b81-81d2-279abc87d1de`, revision
`e47f90658ed358b56343781af4c30ba839ba947228e4a255e174f9556ab69a1f`.
The retained result reports success and a published source head
`e20ac30a51f607c2e75659b634c7c1cd83688f0b`.

The [probe report](opencode-probe-1.md) describes worker `0.5.1+aa5f20fd`
on node `863c386e` **per its task description**. That is not an operator
attestation of the historical binary/image digest. The current attempt's
node binding is not proof of the earlier attempt's placement or build.
No historical release digest, deployed worker source revision, or definitive
credential-leak fix revision has been obtained here. Consequently no
fix-to-deployed-worker ancestry check can be performed. The result's source
revision is the agent workspace, not the worker executable's source revision.

Required operator evidence: historical attempt-to-node/build binding, immutable
release/image digest and source provenance, exact merged fix revision, and
`git merge-base --is-ancestor <fix-commit> <deployed-worker-source-commit>`
with its exit status. Neither a current image nor ancestry of the probe's
workspace substitutes for those records.

## 2. Ollama event and usage attribution: unverified

The historical probe report names `ollama/qwen3.8:27b-96k`. This is a
reported model selection, not verified AQ event/usage attribution.
`aq commands` (exit 0) exposes retained-result and comment reads but no
session-event, usage, deployment-history, or worker-log reads for this attempt.

| Observation gap in this evidence collection | Cause / required closure |
| --- | --- |
| Successful probe's AQ session identity and complete event stream | Session API absent from scoped grants; operator must export every page and identify query bounds/cursors. |
| Provider/model and usage accounting | Usage API absent; operator must supply accepted provider `ollama`, model, usage categories/values and their attempt/session linkage. |
| Observation-gap count and causes | Event and usage records unavailable; neither zero gaps nor individual runtime gap causes can be established. Operator must enumerate each actual gap and cause. |

These are access gaps in this record, not a claim that AQ emitted runtime
observation gaps. Retained-result `complete: true` describes result retrieval,
not event-stream or accounting completeness.

## 3. Credential-shape scan: source/patch findings escalated; logs unscanned

Exact result retrieval commands (both exited 0):

```sh
aq run result.review.show -p report_id=355c3e09-baed-4b81-81d2-279abc87d1de -p revision=e47f90658ed358b56343781af4c30ba839ba947228e4a255e174f9556ab69a1f --json > /tmp/opencode-result.json
aq run result.review.patch -p report_id=355c3e09-baed-4b81-81d2-279abc87d1de -p revision=e47f90658ed358b56343781af4c30ba839ba947228e4a255e174f9556ab69a1f --json > /tmp/opencode-patch.json
```

Queries omitting the exact revision returned HTTP 400; adding the revision
resolved retrieval. The patch API served a complete base64-encoded Git patch.
The scanner below verified its size (4,985 bytes) and SHA-256
`8da6f8cf5ecbc1f2e46ba25a67f42cd8cd078e456686ddf2f25d71552183f1d4`
before scanning it. It also scanned all 3,964 regular files (53,175,569 bytes)
in the recorded source head via `git archive`; no working-tree substitutions,
file-type exclusions, or raw match output were used. Git symlinks/submodules
are not regular-file contents and are not followed.

Command: save the following Python block as `/tmp/check-opencode-credentials.py`,
then run `python3 /tmp/check-opencode-credentials.py > /tmp/opencode-scan.json`.
Executed here: exit 0 (scan and integrity checks completed; this exit status
**does not mean no matches**).

```python
import base64
import hashlib
import json
import re
import subprocess
import tarfile
from pathlib import Path

head = 'e20ac30a51f607c2e75659b634c7c1cd83688f0b'
git = ['git', '-c', 'safe.directory=/aq/git-source', '--git-dir=/aq/git-source']
patch = json.loads(Path('/tmp/opencode-patch.json').read_text())['data']['patch']
raw = base64.b64decode(patch['value'], validate=True)
assert patch['complete'] and patch['served'] and patch['head'] == head
assert len(raw) == patch['size'] and hashlib.sha256(raw).hexdigest() == patch['sha256']
patterns = {
    'aq': rb'aq' + rb'a_[A-Za-z0-9_-]{32,}',
    'api-key': rb'sk' + rb'-(?:ant-)?[A-Za-z0-9_-]{20,}',
    'github': rb'(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]{20,}',
    'aws': rb'AKIA[A-Z0-9]{16}',
    'slack': rb'xox[baprs]-[A-Za-z0-9-]{20,}',
    'google': rb'AIza[A-Za-z0-9_-]{30,}',
    'jwt': rb'ey' + rb'J[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}',
    'private-key': rb'-----BEGIN (?:[A-Z]+ )?PRIVATE KEY-----',
    'refresh-token': rb'refresh_token[\s"\x27]*[:=][\s"\x27]*[A-Za-z0-9_./+-]{32,}',
}
compiled = {k: re.compile(v) for k, v in patterns.items()}
def scan(name, data):
    return [{'path': name, 'category': key, 'count': len(matches)}
            for key, regex in compiled.items() if (matches := regex.findall(data))]
findings = scan('retained.diff', raw)
files = 0
size = 0
archive = subprocess.Popen(git + ['archive', head], stdout=subprocess.PIPE)
with tarfile.open(fileobj=archive.stdout, mode='r|') as tree:
    for entry in tree:
        if entry.isfile():
            data = tree.extractfile(entry).read()
            files += 1
            size += len(data)
            findings.extend(scan(entry.name, data))
assert archive.wait() == 0
print(json.dumps({'head': head, 'patch_bytes': len(raw), 'patch_sha256': hashlib.sha256(raw).hexdigest(),
                  'source_regular_files': files, 'source_bytes': size,
                  'findings': findings, 'worker_logs': 'unavailable; not scanned'}, indent=2))
```

Results (no matched credential material retained):

- Exact historical patch: **1 API-key shape**, in the added probe report.
- Full historical source: **38 matches across 17 files**: 5 AQ shapes,
  21 API-key shapes, 8 JWT shapes, and 4 private-key headers.
- These shapes occur in fixtures, documentation and evidence logs; their
  authenticity is not established by pattern matching. This is not a clean
  result attestation. Historical finding adjudication is requested from the
  supervisor. The current main probe report redacts the quoted fixture;
  that does not alter the retained historical patch.

| Historical source path | Shape category | Matches |
| --- | --- | ---: |
| `crates/aq-handoff-note/src/lib.rs` | aq | 4 |
| `crates/aq-sandbox-archive/src/redact.rs` | aq | 1 |
| `crates/aq-session-host/src/private_inputs/tests.rs` | api-key | 2 |
| `crates/aq-session-host/tests/fixtures/native-stdin-peer.c` | api-key | 1 |
| `crates/aq-session-host/tests/local_tmux/native_private.rs` | api-key | 3 |
| `crates/aq-worker/tests/sandbox_runner/login.rs` | api-key | 1 |
| `docs/implementation/C3b-evidence/review-red.log` | jwt | 4 |
| `docs/implementation/C3b-evidence/secret-shapes-red.log` | jwt | 3 |
| `docs/implementation/C3b-public-constants-evidence/capability-label-root-cause.log` | api-key | 1 |
| `docs/implementation/C3b-public-constants-evidence/metadata-red.log` | api-key | 1 |
| `docs/implementation/C3b-public-constants-evidence/regression-red.log` | private-key | 1 |
| `docs/implementation/C3b-public-constants.md` | api-key | 1 |
| `docs/implementation/evidence/live-probes/opencode-probe-1.md` | api-key | 1 |
| `docs/operations/task-postgres.md` | api-key | 5 |
| `packaging/service/tests/test_install.py` | api-key | 1 |
| `scripts/tests/test_boat_materialize.py` | api-key | 1 |
| `scripts/tests/test_template_tool.py` | api-key | 3 |
| `scripts/tests/test_template_tool.py` | jwt | 1 |
| `scripts/tests/test_template_tool.py` | private-key | 3 |

The full worker logs for attempts `2cb3257a-c1dc-59ba-904b-6292ca8ee149`
and `34bd7acb-f806-5a0d-9e65-981a3c26aabe` are unavailable in this sandbox:
**neither set was scanned**. Operator follow-up must identify log inputs,
retention/truncation coverage, immutable input digests, exact scan command,
exit status and counts, and escalate any findings without quoting values.
Filtering logs to lines containing the attempt UUID would not establish
full-session log coverage. A regex scan detects only its listed shapes; it
cannot establish absence of every possible credential format.

Findings were escalated via `aq message send --to supervisor` (exit 0), message
`d7092e25-eb98-4c8e-806a-6bbc4fecad50`; corrected arithmetic was sent in
`7ed2aec4-b9ab-4556-9ab2-412b67f188fb` (exit 0). Correct counts are those above.
Both responses reported `queued`, with delivery `not_attempted`; acknowledgement
and operator adjudication are unconfirmed.

## Preserved cancellation evidence

Integration task comment `84a0156f-0000-4000-8000-00000000014e`, read using
`aq run comment.list --param task_id=87b7ecb6-e317-4913-979b-da2a4488a230`
(exit 0), records the supervisor's live cancellation of separate attempt
`34bd7acb-f806-5a0d-9e65-981a3c26aabe`: OpenCode/Ollama, desktop node
`863c386e`, stop `stopped`, stopped-at `1797814047132`, proven-stop receipt
`ce30b78f9ee899c2a76d145f1ec19894310e52179bf11d390a4431a4b278f389`.
This preserves the supplied cancellation evidence; it does not provide the
missing worker logs or successful probe's event/usage records.

## Operator requests and handoff

Supervisor request `d3e1c4fb-3a35-45b5-92e9-70342474749e` supplies exact
host discovery commands (`docker ps`, image/container inspection, and
attempt-bound `journalctl` discovery), requests complete owner-side event/usage
exports and log scans, and requests a summary comment on the integration task.
Follow-up `48d4d03a-e05f-42c7-b005-39c868ae0c58` corrects result retrieval
parameters and supplies the full integration task UUID. All were queued;
operator evidence has not been received at this writing.

The scoped `task.comment.add` command targets only the agent's own task
(`aq run task.comment.add --describe`). Summary comment `adfa47d0-ccf0-403a-b8aa-8ba60c75740a` was posted on this
task with `aq run task.comment.add --param body=...` (exit 0); the
supervisor must post the requested summary on integration task `87b7ecb6`.
That second comment remains unverified, not implicitly completed by sending mail.

The authorized main fetch endpoint returned
`4ac1f5f2586fb47b79a38f7d5bb575a906e352a5`, equal to the supplied managed
checkout's `base` and `head`. No merge or conflict resolution is needed against
that fetched revision. AQ retains and publishes the document; no commit or
push was made locally. A later main change requires AQ integration.

## Local validation

- `CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target cargo fmt --all -- --check`:
  exit 0.
- `python3 scripts/build-budget.py --base-dir /aq/main`: exit 0, full comparison
  against supplied main `4ac1f5f2586fb47b79a38f7d5bb575a906e352a5`,
  105 integration test binaries, limit 105, baseline `/aq/main`.
- `python3 /tmp/check-opencode-evidence.py`: checks the embedded scanner,
  reproduces its reported counts, scans this new document, verifies its local
  link, and compares the full workspace to `/aq/main`; exit 0, only this
  document differs, no document shape matches or conflict markers. The first
  run exited 1 because its comparator included write-permission bits from the
  read-only baseline; comparing content, symlinks and executable bits instead
  fixed the checker. The subsequent run exited 0; no repository files were
  changed to address that checker error.
- `git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main head`:
  exit 0 against fetched main above. No unresolved paths.

The document diff was reviewed. No Rust implementation changed; Rust tests,
full CI, deployment and new live attempts were not run. Criteria 1 and 2
remain unverified, criterion 3 lacks both worker log scans, and criterion 4
lacks the integration-task comment and the missing operator evidence.

The criterion numbers in the paragraph above refer to attempt `97368b3f`'s
earlier assignment. Task `84a0156f-0000-4000-8000-0000000001c1` (revision 5)
now records the supervisor scan summary and the operator-only gaps above. The
operator evidence itself is tracked in `84a0156f-0000-4000-8000-0000000001c9`.
Match classification is tracked in `84a0156f-0000-4000-8000-0000000001d0`.


---

## Retained PR #354 evidence (87b7)

The following record is preserved from PR #354 head
`3ccbdf09c92bd403b1944804fd67a345eb98fea0`. It is appended to the complete
01c1 record above from main `064d6ebd2f389a4c204b829632e8da72f5aa51e6`;
no earlier content is replaced. Its criterion numbers, scan results and
delivery statements describe that historical consolidation attempt, not this
integration. The operator-only gaps remain unverified as detailed above.
AQ must record the merge parents and publish this reconciled tree before
PR ancestry and CI on the integrated head can be attested.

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
