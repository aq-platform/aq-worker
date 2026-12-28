---
title: Skipped jobs can leave required PR checks missing
author: Jack
date: 2026-12-16
branch: recovery/worker-required-checks
cost: { minutes: 30, tokens: 68160 }
id: l-0b19ffba
scope: repo
status: active
src: agent
touches:
  - ".github/workflows/check.yml"
  - scripts/ci-push-policy.py
  - scripts/tests/test_ci_push_policy.py
---

## Decided

Keep every required check running for installer PRs. Restrict duplicate build suppression to branch pushes covered by a PR run. This keeps the branch protection contexts distinct.

## Tried and ruled out

Worker PR #297 looked green while GitHub still blocked it. The installer-only selector skipped the Rust jobs. GitHub recorded their literal job name expressions, so the two exact check names required by main never appeared. A manual full run published the expected names on the head, but relying on manual runs leaves unattended delivery stuck.

## Watch out

Compare the required names against the actual checks on the PR when diagnosing another green PR outside the queue. Keep the branch push suffix so a skipped unprotected push cannot supply the PR checks.

In the code: .github/workflows/check.yml, scripts/ci-push-policy.py and scripts/tests/test_ci_push_policy.py. The affected PR used c3bee31f.
