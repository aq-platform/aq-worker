---
title: Place offline Git history in the mapped attempt state
author: Jack
date: 2026-12-19
branch: fix/history-state-mount
cost: { minutes: 1, tokens: 0 }
id: l-88e7a89e
scope: repo
status: active
src: agent
touches:
  - crates/aq-observation-store/tests/local_intent/node.rs
  - crates/aq-worker/src/bin/aq-worker/service/recover_receipts.rs
  - crates/aq-worker/src/bin/aq-worker/service/recover_receipts/history.rs
  - crates/aq-worker/src/bin/aq-worker/service/recover_receipts/tests.rs
  - packaging/service/tests/test_install.py
  - packaging/service/worker-install-config.py
  - crates/aq-worker/src/native/launch/services.rs
  - crates/aq-worker/src/native/phase_profile_shared/report_terminal.rs
  - crates/aq-worker/src/native/runner/codex/running.rs
  - crates/aq-worker/src/native/runner/recovery/replay.rs
---

## Decided
Stage Git history with the attempt’s existing read-only snapshots. The worker can keep its short runtime directory elsewhere for Unix sockets.

## Tried and ruled out
A required-history job failed before the agent started. An earlier optional-history run had continued without the mount, masking the same path problem. Admission checked the mapped Git root correctly. The driver then built the snapshot beside its own temporary configuration outside that root. Co-locating the runtime with persistent data can make socket paths too long. Broadening the daemon mapping is unnecessary.

## Watch out
An attempt requesting history alone already qualifies for cleanup. Use the existing snapshot tree, preserve the canonical mapping check and leave the worktree free of the generated bare repository.

In the code:
ReadOnlySources::stage in crates/aq-sandbox-archive/src/projects.rs and Workspaces::has_resources plus end_siblings in crates/aq-node-git/src/workspaces.rs.
