---
title: Keep context checkpoints separate from Antigravity planner responses
author: Jack
date: 2026-12-19
branch: fix/antigravity-checkpoint-metadata
cost: { minutes: 1, tokens: 0 }
id: l-11d62ece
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
Treat a checkpoint as progress. Only attribute counters to the selected model if the checkpoint identifies that model. Require planner responses to identify the selected model, and only let those responses supply tool calls and final answers.

## Tried and ruled out
Five failed runs on two workers ended just above 512,000 tokens on the largest recorded call, after many successful calls. All thirty other measured runs stayed below that point. The failure predates the recent startup change. This pattern suggests context compaction. A fixture with absent or auxiliary checkpoint metadata reproduced the same failure. The failing raw records were unavailable, so the live record type remains unconfirmed.

## Watch out
The observer uses the session model when processing usage. Even empty counters create a usage record. A missing model on a planner answer is still an error. Avoid logging raw transcripts or model strings to diagnose a mismatch.

In the code:
crates/aq-antigravity-mapper/src/docker_local/interactive/records.rs and crates/aq-observation-engine/src/formats/antigravity.rs
