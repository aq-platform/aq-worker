# Antigravity Live Probe 1

Live-verification probe for task `f52809dd-1a6f-4d7f-8882-400ef57482d4` (evidence for owner task `385fa29d-c8bd-4bd1-9360-525ef58d21ce`).

## Probe Metadata

- **UTC time:** `2026-12-13T09:07:58Z`
- **Harness:** `antigravity` (`/opt/aq/harnesses/antigravity/agy`, CLI version `1.5.25`)
- **Model:** Gemini 4 Carbon (Medium)
- **Base SHA:** `3127f01ab4cf259d6021f8532be963084cad5649` (supplied by the AQ runner for `/aq/work` and `/aq/main`; `diff -rq /aq/main /aq/work` exited `0` with no differences before this file was created)

## `git rev-parse HEAD` Output

In the `docker-local` sandbox, `/aq/work` is materialized without a `.git` directory (AQ records and publishes the result commit centrally when the turn completes). Running `git rev-parse HEAD` in `/aq/work` exited with code `128` and produced:

```text
fatal: not a git repository (or any parent up to mount point /aq)
Stopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set).
```

## Checks Executed

1. **Formatting (`cargo fmt --check`):**
   - Command: `CARGO_TARGET_DIR=/tmp/aq-target cargo fmt --check`
   - Outcome: exit `0` (clean).

2. **Build budget (`scripts/build-budget.py`):**
   - Command: `python3 scripts/build-budget.py --base-dir /aq/main` (against `/aq/main` at `3127f01ab4cf259d6021f8532be963084cad5649`)
   - Outcome: exit `0`, `build-budget: OK (full comparison; checkout /aq/main)` (`105` integration test binaries; `aq-worker` lib `65300` lines).

3. **Workspace credential check:**
   - Scanned all files in `/aq/work` (`3947` files including this probe record) against `/aq/main` and against `packaging/sandbox/credential_scan.py` (`secret_shaped`, `credential_path`, `credential_link_path`), AQ agent-credential shapes, Antigravity/Gemini proxy capability shapes, OAuth login files (`antigravity-oauth-token`, `oauth_creds.json`, `application_default_credentials.json`, `auth.json`, `.credentials.json`, `.netrc`, `.git-credentials`), `.env` files, and PEM private-key headers.
   - Outcome: passed (`0` live credentials, `0` leaked login/OAuth or `.env` files in `/aq/work`, `0` secret-shaped or credential-path matches in added/modified workspace content, and all `3946` baseline files byte-identical to `/aq/main`).

## Publication evidence and remaining live verification

Recorded on 2026-12-13 from owner comment
`8e35901a-3819-4c73-a02b-ed2aba0cc699` (09:25:01.030Z) on task
`385fa29d-c8bd-4bd1-9360-525ef58d21ce`, read with
`aq comment list --limit 3`. These are owner-verified identifiers, not a new
Antigravity run by the integration attempt:

- Probe attempt: `88073bb6-be6b-5207-ac40-5706cf1f713a`.
- Session: `2a550f77-51d7-53f0-aacf-757f1dbe4299`.
- Desktop node: `863c386e`, boot `bd3356af`, slot `2` (abbreviated IDs as
  supplied by the owner); start `2026-12-13T09:05:14.726Z`, Antigravity exit `0`.
- Result: `449295f2-6599-41e4-83ba-e874589a7adf`, revision
  `46f93324e575acce5d67b6ca8646383e6d1abfd30788b748b32faff915f75c5e`.
- Published head: `3f6f65c147485dc037963225f5aa54398d471d04`; PR #260
  merged as `d59ace49dacd217db107d91b90449a3fed873ad5`, with passing
  PR CI run `49091198898`. The owner reports AQ confirmed completion and
  released the probe claim.
- Worker workspace credential check: owner cites comment `9c79ecdc`,
  `3,947` files scanned, zero hits.

The deployed worker release/image digest remains unknown. The harness binary
digest in the qualification document is not evidence of the deployed worker
release. Session model/usage attribution and observation continuity remain
unverified; the owner reports attempt activity has no observation source.
The second live cancellation and AQ proven-stop record are still outstanding
(owner references draft task `f93d50e3`). Redacted result/log credential
verification is also outstanding; the workspace scan does not cover those
surfaces.

Integration attempt `ac35c7d8-da37-5225-aaac-6ae493cef213` inspected the scoped
interface with `aq commands`: it provides no live-attempt launch, cancellation,
or session-observation inspection commands. `docker`, `antigravity`, and `agy`
are absent from PATH. No second probe was launched or cancelled here. The
published probe does not establish completion of the umbrella task. Preserve
the owner's referenced blocked integration report `9021f2ca`.

### Integration checkout checks (2026-12-13)

Runner-supplied main revision: `29494c4eb6969e30492ef619fde52e1d7134caac`.
The checkout has no Git metadata: `git rev-parse HEAD` exits `128`.

- `export CARGO_TARGET_DIR=/tmp/aq-target` followed by `cargo fmt --check`:
  exit `0`.
- `python3 scripts/build-budget.py --base-dir /aq/main`: exit `0`, full
  comparison against checkout `/aq/main`; 105 integration binaries and
  65,292 aq-worker library lines, both equal to the baseline.
- `python3 /tmp/antigravity-workspace-scan.py`: exit `1`. This temporary
  read-only scan uses the repository scanner's content/path/link checks,
  additional AQ credential shapes and OAuth/environment filenames, and
  byte comparison with `/aq/main`. It scans 3,948 files, with one changed
  file (this document). It reports 119 unchanged baseline files with content
  pattern matches and one credential-path flag, `.claude/settings.json`,
  also unchanged from main. No new content matches were found. Baseline
  matches have not been independently cleared; this is not a clean
  workspace credential attestation. Live result/log bytes were unavailable.
- `diff -u /aq/main/docs/implementation/evidence/live-probes/antigravity-probe-1.md docs/implementation/evidence/live-probes/antigravity-probe-1.md`:
  exit `1`, reviewed evidence-only addition. `diff -rq /aq/main /aq/work`:
  exit `1`, only this evidence file differs.

No source implementation changes, commits, pushes, or live operations were
performed by this integration attempt. The remaining acceptance evidence
cannot be obtained through its scoped interface.

## Operator evidence consolidation (2026-12-13, generation 6)

This section supersedes the outstanding-status statements above while preserving
that predecessor record. Integration attempt
`96f2212b-0f70-5ca4-a114-bc43b6268682` read `aq comment list --limit 15`.
Sources are owner comments `94430fe8-5b89-4bdf-9947-648e79ee9d5b`
(sweep 555), `77f303aa-34d1-4217-99ad-a39d4c088d8d` (sweep 554),
and `70fb439c-4ddd-4a80-9493-393135bdcb87`. These are operator attestations;
this sandbox did not inspect the production database, binary, archive or journal.

### Retained checkpoint

Before editing, the evidence file had Git blob ID
`e97367ad5ed6d21a9020bd854c17cf7b592c2fc9`, exactly the supplied patch's
postimage. Reconstructing the supplied binary patch from that postimage verified
SHA-256 `114f9fd5b9c2f8af1ecadb806b9b9772127e0c093286a7f9ddc75be76500c299`.
The retained change was already present; no patch reapplication was needed.
Runner-provided retained head: `d87509d1cbf90ec498efbd5be75722c2c93d9400`,
original base: `29494c4eb6969e30492ef619fde52e1d7134caac`, retained result:
`106312df-e33d-43a6-a4ad-13ac6f6c8500`, revision:
`bc18f57be61644a6c06e74a90acf33d6ca68066c517cce1da79a6e4ec98b8acd`.
The runner reports a clean integration of current main
`554d4b92f9c4748c717248100d038cc75d995fe5`, supplied at `/aq/main`.
`git rev-parse HEAD` still exits 128 because this sandbox has no Git metadata.

### Publication worker identity and observation failure

The previously recorded publication attempt, result and merged head remain the
publication evidence. Sweep 555 identifies its operative worker as the hand-built
`aq-node@ms1` binary `0.5.1+553cdfb2100c69024528d6aba473dbb1a50c6318`,
SHA-256 `eb974b2dc4681455de15a27c89997b9cab04bb8a5c7789364e18d13cf8aa61c6`,
live since `2026-12-13T09:03:20Z`. No published image digest exists for this
binary. This is the deployed worker binary digest, not the Antigravity CLI digest
or proof of a published worker release image. The integration laptop node
`54cc300b` is distinct from the probes' desktop node `863c386e`.

For publication session `2a550f77-51d7-53f0-aacf-757f1dbe4299`, the operator
reports zero rows in `observation_sources`, `observation_events`,
`observation_attempt_projections` and `observation_attempt_usage`, with one row
each in `terminal_sessions` and `work_delivery_observations`. Login-based
Antigravity registered no observation source; its transcript is published only
at exit. Criterion 2 fails: model/usage attribution and continuous session events
are not established. Independent repair task
`20fa9c9b-10b8-48c7-adcd-09144b1a3634` is context, not work or a dependency here.

### Second live attempt and proven cancellation

Sweep 554 records native probe `f93d50e3`, generation 1, attempt
`674efeec-5a0f-5c7e-b716-84ae017d890b`, actually Started at
`1797176301818` milliseconds since epoch on desktop slot 5, node `863c386e`,
boot `bd3356af`, model Google `gemini-4-carbon-medium`. Planned cancellation
`8a9abe2f-e7ef-4e6f-8306-00bd9fe84486` was issued after Started. AQ records
status `finished`, stop kind `stopped`, `cancelled_settled=true`, and receipt
`aq.native-stopped/674efeec-5a0f-5c7e-b716-84ae017d890b`, with operator-supplied
digest `b5457f861bab889a1be61b4c7eb9b8ca32e12e1d4ccd1c8059ea`.
This meets criterion 3's proven-stop requirement. Effects and source custody
are separate pending receipts; the stop receipt does not establish either.

### Credential findings and acceptance disposition

Sweep 555 reports that the full publication archive and node journal since
restart were searched: zero OAuth access/refresh token and zero email matches.
This supplements the publication workspace scan above; those specific searches
are not an exhaustive credential attestation. The cancellation slot 5 remains
quarantined under `credential_in_workspace`. Criterion 4 therefore fails;
no clean cancellation workspace/result/log claim is made. The slot and login
material were left untouched.

Criterion 1 has verified execution, edits, result capture and publication, plus
a deployed worker binary identity, but a published worker release/image is not
established: its strict deployed-release requirement remains unmet.
Criterion 5's attempt IDs, result IDs and deployed worker binary digest are
recorded here and in this task's consolidation comment; no image digest is
invented. Criteria 2 and 4 remain failing, and criterion 3 is met on operator
stop evidence. No implementation repair, native redispatch, deployment, commit
or push was performed by this attempt.

### Generation 6 focused checks and task record

- `export CARGO_TARGET_DIR=/tmp/aq-target` then `cargo fmt --check`: exit 0.
- `python3 scripts/build-budget.py --base-dir /aq/main`: exit 0; full
  comparison against main `554d4b92f9c4748c717248100d038cc75d995fe5`,
  105 integration test binaries and 65,292 aq-worker library lines, unchanged.
- `python3 /tmp/antigravity-workspace-scan.py`: exit 1; 3,949 files,
  one changed evidence document, 119 content flags in unchanged baseline files,
  zero new content flags, one unchanged `.claude/settings.json` path flag,
  zero link flags. Uses repository scanner functions plus additional AQ/private
  key patterns and login/environment filenames. Matches are not emitted as
  credential bytes and baseline matches remain uncleared. This heuristic scan
  does not inspect production results or logs.
- `diff -u /tmp/antigravity-retained.md docs/implementation/evidence/live-probes/antigravity-probe-1.md`:
  exit 1, reviewed this attempt's evidence-only append.
- `diff -rq /aq/main /aq/work`: exit 1, only this evidence document differs.
- `aq comment add - < /tmp/antigravity-consolidation-comment.txt`: exit 0;
  task comment `cf82b5f4-69af-4a9c-9400-1e8f1cd096a7` records the evidence,
  worker binary digest and explicit remaining criteria. It does not close the task.

No runtime tests were run for this documentation-only change. Consolidation is
complete; the umbrella task remains incomplete with criteria 1, 2 and 4 unmet.

## Final integration evidence (2026-12-16)

This section supersedes the remaining-open findings above for continuation task
`481baec2-ac6d-4ded-9180-21ca7e6dbd4f` (content revision 8). It preserves the
original evidence-only result `0f3c0c6a-7997-4f49-828d-f7bb0bbd97ca`, revision
`511b970e234da09b2e7f6dcd3107012823f7f8686061cb2ae5cdf1a732b07492`, and
PR #261 merged at `20a07ba9befa5a9c3a529a70d43bf5aebee65edd` as the starting
point. The earlier hand-built worker and failed observation findings remain
historical evidence; the qualifying run below uses a published release.

### Evidence provenance and deployed release

`aq comment list --limit 5` exited 0 and returned owner comments
`db2e9531-aba7-4991-a6c4-2b4a69fae660` (2026-12-16T04:00:24.982Z) and
`de9fa5bd-cf61-4073-873c-8cdd293e27f4` (2026-12-16T04:08:20.793Z), both
revision 1 on the continuation task. The following live findings are operator
attestations from those comments, not fresh probes or database/log inspection
by this sandbox.

| Release binding | Operator-verified value |
| --- | --- |
| Worker release revision | `426b209549aba75b9d62dcc9f8b67e622647b008` (PR #291) |
| Published worker image | `ghcr.io/aq-platform/aq-worker@sha256:a8bd2c519eae20477fb59b64b96638856eb71aed174ed5485c605a495afc0f1e` |
| Enrolled docker-local desktop | `863c386e-d38b-49a7-88c1-42bee4d9e4dc` |
| Desktop boot | `9b7a0f71-4cc5-44ab-b7b7-921459b5ffb6` |
| Qualifying slot / harness | Slot 3, native Antigravity CLI 1.5.25 |
| Model | `gemini-4-hydrogen-medium` |

The operator checked all four harnesses and heartbeat after deployment. This
release contains #258, #259, #264 and #269, including completed login-observation
fix `20fa9c9b-10b8-48c7-adcd-09144b1a3634`. No implementation or deployment
work for that separate task is performed here.

### Criterion 1: workspace edit, capture and publication — met

| Qualifying run identity | Value |
| --- | --- |
| Task | `ae694f9c-6cc9-4db4-9165-6ee38c3c9d21` |
| Attempt | `5cf17708-61c5-570b-8048-2325f4fa3333` |
| Session | `6d91007f-980d-55ed-a633-1e6719ec6bd6` |
| Started record | `e926b98c-1895-44d9-aa8d-25c4e0118e96` |
| Captured result | `915ccf76-5ce7-4df9-b8be-f1dae6e3164e` |
| AQ published revision | `0caef4a69ada155994732bc2e317832a513a4076` |
| Private fixture PR | #5, CI passed |
| Fixture merge revision | `a4f34890fa5eaab3f200b94198510d522d232158` |
| Single settlement run | `event-sha256:4783ec641ed1ce81403a9bc5ef25afb068a67a47578676fb2b0951f9493110d3` |

The operator verified that only the prescribed workspace marker changed. These
identities bind the authorized edit and its captured, published result to the
immutable deployed release above, satisfying the previously missing release
requirement.

### Criterion 2: live observation and usage attribution — met

The authenticated session matched the exact launch, desktop boot and
`gemini-4-hydrogen-medium` model for the qualifying attempt. Live snapshots
contained 7, then 10, then 17 events before release. All 17 session events
reconciled to the server aggregate, with no gap events. All 5 per-call usage
contributions matched the model, with input and output known. Unsupported and
unreported fields remain unknown; no zero values or numeric token totals are
inferred. These observations establish delivery during execution and consistent
attribution after the observation fix, rather than exit-only publication.

### Criterion 4: credential checks and cancellation disposition — met

The operator reported zero credential pattern matches in the qualifying run's
exact diff, captured report, session events and 30 desktop service log lines
from 04:03:36 through 04:05:09 UTC on 2026-12-16. The exact diff check covers
the prescribed workspace change. This is a bounded scan of those surfaces,
not a full workspace archive or historical journal credential attestation.

For the earlier slot 5 cancellation attempt
`674efeec-5a0f-5c7e-b716-84ae017d890b`, operator disposition
`cdbbb5ee-c65e-4960-a920-89b83a7c0e80` records inspection, no tokens or work
to keep, manual slot release and resolution of the stopped claim. The old
`credential_in_workspace` quarantine and proven-stop reports above are retained;
the historical finding is not retroactively declared clean. Cancellation was
not repeated. This criterion is finalized using the owner's supplied cleanup
disposition and bounded sanitized checks, not a new cancellation scan.

`aq question show cdbbb5ee-c65e-4960-a920-89b83a7c0e80` exited 1 with
`not_found` / HTTP 404 in this scope. The disposition is therefore recorded
from the two owner comments, not claimed as independently read. No credentials
were requested or inspected, workers altered, or further probes started.

### Local verification scope

The runner supplies main revision `98fea8a4d1f2c681ecdab5d26b6d2594795dfac0`
at read-only `/aq/main`. Before this append, `diff -rq /aq/main /aq/work`
exited 0 (identical trees). `git rev-parse HEAD` and `git status --short`
exited 128 because this materialized workspace has no Git metadata. The runner
will retain the final evidence edit; no local commit, push or AQ result
submission is performed. This change updates documentation only; no runtime
source changes or runtime tests are needed for the consolidation.

Local checks on this evidence change (all exit 0 unless noted):

- `export CARGO_TARGET_DIR=/tmp/aq-target` then `cargo fmt --check`: clean.
- `python3 scripts/build-budget.py --base-dir /aq/main`: full comparison
  against the runner-supplied revision above; 105 integration test binaries,
  65,243 aq-worker library lines, both equal to main; build-budget OK.
- `aq comment list --limit 5 > /tmp/antigravity-final-comments.json`: retained
  the 2 owner comments for a local evidence consistency check.
- `PYTHONDONTWRITEBYTECODE=1 python3 /tmp/antigravity-final-evidence-check.py`:
  passed; checks 2 owner comments, all 13 operator UUID/revision/digest values,
  criteria 1/2/4, event/usage counts and scan bounds, preservation of the
  historical document, and that only this documentation file differs from main.
  Repository scanner content/path checks plus the regular-file check report
  zero credential content/path/link flags in the changed document. This local
  scan does not extend the operator's production scan bounds. The temporary
  check and comment snapshot live under `/tmp`, outside the retained workspace.
- `diff -u /aq/main/docs/implementation/evidence/live-probes/antigravity-probe-1.md docs/implementation/evidence/live-probes/antigravity-probe-1.md`:
  exit 1, expected evidence-only append, reviewed.
- `diff -rq /aq/main /aq/work`: exit 1, only this evidence document differs.

The three open criteria (numbered 1, 2 and 4) are met on the cited operator
evidence. The predecessor's proven-stop finding is retained. No new live
verification or broader credential-cleanliness claim is made.
