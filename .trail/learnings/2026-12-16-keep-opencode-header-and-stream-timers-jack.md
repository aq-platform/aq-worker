---
title: Keep OpenCode header and stream timers together for cold local models
author: Jack
date: 2026-12-16
branch: recovery/ollama-cold-start
cost: { minutes: 45, tokens: 294196 }
id: l-7b4f406a
scope: repo
status: active
src: agent
touches:
  - crates/aq-opencode-mapper/src/lib.rs
  - crates/aq-opencode-mapper/src/ollama/tests.rs
---

## Decided
Use the same finite wait for headers and streaming on both local routes. Local model preparation can delay the first byte beyond five minutes. The worker enforces the overall task deadline.

## Tried and ruled out
A real cold Ollama request ended at five minutes and the model loader started again. An isolated delayed chat endpoint reproduced the second request with the default settings. Extending only the header wait stalled the client and memory use grew rapidly. Extending both waits returned the expected content on the original request.

## Watch out
In the code: crates/aq-opencode-mapper/src/lib.rs config builds provider options for OpenCode 1.18.35. Exercise the main streaming chat request against a loopback stub with a 316-second delay before headers. Answer title generation immediately and count it separately. Bound memory on the test process. A quick warm request cannot reveal this failure.
