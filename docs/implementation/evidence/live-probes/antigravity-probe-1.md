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
