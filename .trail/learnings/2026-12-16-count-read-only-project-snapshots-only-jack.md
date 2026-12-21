---
title: Count read-only project snapshots only when staging a sandbox
author: Jack
date: 2026-12-16
branch: recovery/return-writable
id: l-c06700eb
scope: repo
status: active
src: agent
touches:
  - crates/aq-worker/tests/docker_local/driver_cases.rs
  - crates/aq-worker/src/sandbox_driver/drive.rs
---

## Decided

Budget each transfer in its own direction. A read-only mount cannot appear in a result archive. Keep one aggregate allowance across all writable projects on return, as in stopped-workspace recovery.

## Tried and ruled out

A failed dashboard repair initially looked like a workspace too big for the laptop. Measuring the retained files showed a 319 MiB return under a 384 MiB setting. Its pinned server checkout had consumed 249 MiB at launch and left only 135 MiB for the return. Even a task with no edits could fail after installing dependencies. Raising the machine setting would hide the accounting error. Ignoring whole directories based on names could lose tracked files.

## Watch out

In the code: crates/aq-worker/src/sandbox_driver/drive.rs and native/runner/recovery.rs use the same host max_workspace_bytes. Include both the tar transport and decoded data in regression checks. du alone can hide hard-link expansion. The retained home tree had 334301187 bytes summed across regular files, including 212888431 bytes under node_modules. The input-only project was a read-only bind mount.
