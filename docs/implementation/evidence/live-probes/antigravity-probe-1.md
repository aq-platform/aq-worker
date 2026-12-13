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
