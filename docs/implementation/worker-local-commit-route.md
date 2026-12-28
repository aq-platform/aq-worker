# Worker-local commit route

The agent's `POST /v1/agent/workspace/commits` belongs to the worker, not
aq-server. `aq-agent-channel::Forwarder::dispatch` calls `checkpoint::record`;
the native host's `try_checkpoint` then records through `aq-node-git`.
Worktree recording and managed recording retain their existing identity,
custody, content scans and retention checks.

## Incident evidence and limits

Supervisor message `076f1756-08ea-4414-9990-f5bce6a4c4c7` reports node
`ce69353e` (boot `60741a1b`) and the other online node running
`0.5.1+c4f7411bc2f5eaadda986a9428ae49bc20ca8c80`. That revision predates
`4653cd203c31dd36622ae2d7d86a7ae288183a94`:

```sh
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor 4653cd203c31dd36622ae2d7d86a7ae288183a94 c4f7411bc2f5eaadda986a9428ae49bc20ca8c80
```

Exit status: 1. Fix `4653cd20`, already present in supplied main `377bdb59`,
changed the native image build from `--features aq-worker/project_environments`
to `-p aq-worker --features project_environments`. The former selected a self
dev-dependency feature and omitted the production checkpoint handler.
Without it, `Forwarder::dispatch` forwarded the local route upstream.
Direct `git show` inspection of `c4f7411b:packaging/native-runtime/Dockerfile`
confirms the faulty feature argument; inspection of that revision's
`crates/aq-agent-channel/src/forward.rs` confirms the feature-gated handler.

The supervisor reports aq-server `4f24ee98107b27adcd6128607a79840fb2999309`
logged unmatched POST 404s at 2026-12-22 04:29:43Z and 04:32:34Z. That version
did not log the unmatched path. Its route table and the incident image digest
are unavailable in this checkout. The image/feature explanation matches a
reproduced failure; the precise incident path/image is not independently proven.
The routing correction is **server forwarding -> worker-local recording at
the same path**, not a rename to an invented server endpoint.

## Behavior

The native host now checks recording support before startup. The channel
recognizes the local commit route even without its optional recording feature
and answers 426 `upgrade_required`, `effect: none`, `retryable: false`, naming
the route and required worker upgrade. It sends no upstream request.

The legacy loopback adapter also normalizes commit-call 4xx `route_retired` or
`upgrade_required`, and unmatched 404s, to an explicit non-retriable 426 with
no commit effect. It preserves a typed refusal's request ID and replacement
route. It does not reinterpret application-specific 404s or transient 5xxs.
Ordinary channel forwarding and credential rotation retain their existing rules.

The companion server task had no implemented schema when investigated.
Tests stub its described top-level `code`, `effect`, `request_id`, and
`replacement_route` fields; they do not claim server interoperability evidence.

## Local verification

Build output and the comparison checkout are under `/tmp`, outside the retained
workspace. The comparison checkout is supplied main `377bdb59` with only the two
new regression tests inserted (and the route constant made visible to them).

- `cargo test --manifest-path /tmp/aq-worker-before-route-fix/Cargo.toml -p aq-agent-channel --locked --lib commit_`:
  exit 101; both regressions fail on the original implementation (410 vs 426 for
  the typed refusal, 404 vs 426 for the feature-less channel).
- `cargo test -p aq-agent-channel --locked --all-features --lib`:
  exit 0; 37 passed, including existing local commit recording/publication tests
  and the new typed-refusal/unmatched-404 mapping test.
- `cargo test -p aq-agent-channel --locked --lib`:
  exit 0; 26 passed, including both new regressions without checkpoint support.
- `cargo test -p aq-worker --locked --all-features --lib`:
  exit 0; 424 passed, 33 explicitly ignored qualification tests.
- `cargo clippy -p aq-worker -p aq-agent-channel --locked --all-features --all-targets -- -D warnings`:
  exit 0.
- `cargo fmt -- --check`: exit 0.
- `python3 scripts/build-budget.py --base-dir /aq/main`: exit 0; full comparison
  with `/aq/main`, 105 integration test binaries against limit/ceiling 105.
- `rg -n 'COMMIT_PATH|workspace/commits' crates/aq-worker/src`: exit 0; only
  startup diagnostics at `native/launch/claude_docker.rs:132,138`, no HTTP caller.
- Main fetch returned `377bdb59a1b91ec88fd86b3b1d1208fbb534eae7`;
  `git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main head`
  exited 0. No merge or conflict resolution was needed. No commits or pushes
  were made by this attempt.

Protected CI on the delivered revision, its run ID/SHA, and upgrading the
deployed worker/image remain delivery work for AQ.
