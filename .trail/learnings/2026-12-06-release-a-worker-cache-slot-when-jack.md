---
title: Release a worker cache slot when its owner drops the lock
author: Jack
date: 2026-12-06
branch: ops/retained-worker-recovery-7092
id: l-5575c0d0
scope: repo
status: active
src: agent
touches:
  - crates/aq-sandbox-archive/src/build_cache.rs
---

## Decided

Explicitly unlock the cache file when its owning worker guard is dropped. A concurrent process launch can briefly inherit the same open file description before close-on-exec. Closing only the parent's descriptor can leave the completed task's slot locked during the discard check.

## Tried and ruled out

The full archive suite passed once on the same source that failed CI. Repeating the suite with six test threads reproduced the identical failure on run 29. Holding a duplicate descriptor over the guard drop made the failure deterministic without a timing assumption.

## Watch out

Keep the assertion that a live owner's slot survives eviction. Waiting or retrying the test loses the distinction between a live owner and an inherited descriptor.

In the code:
- `crates/aq-sandbox-archive/src/build_cache.rs` owns the lock and the case that exercises both lifetimes.
