# OpenCode Live Probe 1

Live-verification probe for owner task `87b7ecb6-e317-4913-979b-da2a4488a230`
(OpenCode CLI harness support), covering its criteria 1, 2 and 4. An agent
cannot launch attempts, so this task is itself the real OpenCode attempt,
routed to harness `opencode` only.

## Probe Metadata

- **UTC time:** `2026-12-15T00:02:37Z` (recorded at write time via `date -u`)
- **Harness:** `opencode` (OpenCode CLI, running in "pure" mode:
  `OPENCODE=1`, `OPENCODE_PURE=1`, `OPENCODE_DISABLE_PLUGINS`-family flags set,
  config at `/aq/home/opencode/opencode.json`; worker `0.5.1+aa5f20fd` on
  desktop node `863c386e` per the task description, including `575db729`)
- **Model:** `ollama/qwen3.8:27b-96k` (owner-selected live standard-medium
  profile model, per the task owner comment of 2026-12-08T22:05:08Z)
- **Base SHA:** `f92754e245e3919d054eaaf4acbbfbb9fee12d4c` (current main of
  this project as AQ fetched it when this attempt started, supplied by the
  runner at `/aq/main`; `diff -rq /aq/main /aq/work` exited `0` with no
  differences before this file was created)

## `git rev-parse HEAD` Output

In the `docker-local` sandbox, `/aq/work` is materialized without a `.git`
directory (AQ records and publishes the result commit centrally when the turn
completes; a `.git` directory in `/aq/work` is not kept, so commits made with
`git` there are lost). Running `git rev-parse HEAD` in `/aq/work` exited with
code `128` and produced:

```text
fatal: not a git repository (or any parent up to mount point /aq)
Stopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set).
```

## Checks Executed

1. **Formatting (`cargo fmt --check`):**
   - Command: `export CARGO_TARGET_DIR=/tmp/aq-target && cargo fmt --check`
     (run in `/aq/work`)
   - Outcome: exit `0` (clean). No other build was run, as instructed.

2. **Workspace credential check:**
   - Method: recursive regular-expression scan of every file under `/aq/work`
     (via `grep -rIn`) for credential-shaped material: `aqa_…` agent
     credentials, `sk-ant-…`/`sk-…` API keys, GitHub `gh[pousr]_…`/
     `github_pat_…` tokens, AWS `AKIA…` keys, Slack `xox…` tokens, Google
     `AIza…` keys, JWT-shaped `eyJ….…` material, and `-----BEGIN … PRIVATE
     KEY-----` headers. This new file was scanned as part of the same pass and
     contains none of the above shapes.
   - Outcome: matches were found **only in unchanged baseline files** that are
     byte-identical to `/aq/main` (`diff -rq /aq/main /aq/work` exited `0`
     before this file was created):
     - `crates/aq-worker/tests/sandbox_runner/login.rs:15` —
       `sk-ant-oat01-fixture-subscription-token`, an explicit named test
       fixture used by the sandbox-runner login tests.
     - `crates/aq-handoff-note/src/lib.rs:406-416`,
       `crates/aq-sandbox-archive/src/redact.rs:62` — redaction-logic test
       fixtures (`aqa_` shapes built to exercise the secrets matcher; one
       value assembled at runtime as `"aqa_" + "Q".repeat(43)`).
     - `scripts/tests/test_template_tool.py:182,251,343,396` and
       `packaging/service/tests/test_install.py:1451` — scanner/test fixtures.
     - `docs/implementation/C3b-evidence/secret-shapes-red.log`,
       `C3b-evidence/review-red.log`,
       `C3b-public-constants-evidence/regression-red.log` — past redaction
       test-output logs of the same fixtures.
   - Recorded per instruction: **no live credential material found** — every
     hit is an existing test/scanner fixture or evidence log, already present
     on main and unchanged by this probe. No API keys, tokens, private keys or
     credential blobs were added by this attempt, and none were found outside
     those pre-existing fixture locations.

## Commit and publication

Per the sandbox's runner protocol, `AQ_AGENT_RESULT_COMMAND` is not available
here; the node runner commits the final `/aq/work` centrally at the end of
this turn and submits the final message as the AQ result claim. This probe
therefore does not create a local `git` commit (a `.git` directory in
`/aq/work` would be discarded) and does not attempt a submission itself.
Criteria 2 (successful result with changes, published like a Claude/Codex
result) and 4 depend on that runner-side commit, submission and acceptance,
which this attempt cannot verify from inside the sandbox; they are recorded
here as the publication path for this probe.

No source implementation changes, pushes, or live operations beyond the two
checks above were performed by this attempt.
