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
