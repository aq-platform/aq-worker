# Trusted LFS source exchange

The node uses the existing worker credential (and configured Access headers) on
`/v1/worker/profiled/source/{attempt}/lfs/{member}`. These POST members extend
source API version 1; every reply must have `aq-source-api-version: 1` and
`cache-control: no-store`. Redirects and proxies are disabled. No upstream LFS
URL or Git credential is exported to a sandbox. Feature advertisement remains
unchanged; rollout requires the corresponding central peer implementation.

Executable request/response examples are in
`crates/aq-node-git/src/lfs/preparation_tests.rs`. Run them with:

```sh
AQ_TEST_GIT_RUNTIME=/path/to/verified/runtime cargo test -p aq-node-git --locked --lib lfs::preparation_tests -- --nocapture
```

The runtime has `bin/git`, `bin/git-lfs` and Git's HTTP helpers. The CI workspace
test job prepares the pinned official LFS client and runs this fixture.

* `manifest`: JSON `{attempt, source}`; source is the complete grant descriptor
  (repository, binding generation, checkout revision, manifest digest and size).
  Reply is raw immutable manifest bytes. The receiver bounds the stream, verifies
  length and SHA-256, then parses paths and compares pointer blobs with Git.
* `authorize`: JSON `{attempt, source, objects: [{sha256,size}], missing: []}`.
  Source is the exact repository/binding/revision identity. The peer reauthorizes
  each digest even for warm cache hits. Reply echoes the exact
  `{attempt,source,sha256,size}` read receipt.
* `object`: JSON `{attempt,source,missing:[{sha256,size}]}`. Reply is raw
  `application/octet-stream`. Only missing digests are requested. The node hashes
  a temporary file while streaming, checks size and digest, reauthorizes, fsyncs
  and renames it into the repository's LFS store. No partial file is a cache hit.
* `write-missing`: JSON `CandidateWrite` with attempt, original source identity,
  existing `checkpoint_operation`, `candidate_base`, `candidate_head`, and the
  unique `{sha256,size}` objects referenced across that entire Git range.
  Reply is `{request: CandidateWrite, missing: [{sha256,size}]}`. Repeated or
  unsolicited missing objects are refused.
* `write-object`: raw ranges of at most 65536 bytes. `aq-lfs-write` is JSON
  `{request: candidate identity without the objects list, object: {sha256,size}, offset, complete}`. Intermediate
  replies are empty; the final reply is the verified `{sha256,size}`. The peer
  must coordinate retries by checkpoint, range and digest, reject offset gaps,
  and never install partial objects. A restarted node starts a missing object at
  offset zero. Only the central trusted client can contact the upstream.
* `write-complete`: the original `CandidateWrite`; reply echoes that exact value
  only after the peer validates the complete candidate range and its objects.
  Failed or mismatched coverage never produces a local receipt or task-ref push.
  The existing result journal freezes the candidate before this exchange and
  records the push after it. Primary and writable siblings share the original
  checkpoint operation, distinguished by their exact repository identities.

The peer must authenticate every request against current authority, check source
membership and all identity fields, and verify that the candidate's complete Git
range has the stated object coverage before replying to `write-complete`.
The local test peer checks raw object hashes and lengths, echoes the bindings,
and deliberately corrupts coverage to exercise refusal. Multi-service peer
validation and container launches remain CI/deployment integration checks.

Cache eviction accepts only owner-proven reconstructible digests and excludes
pending, retained and backup pins. It skips active repository leases; unknown
objects and incoming files are preserved. Hydration leases live with the native
prepared input through placement. Native disk admission adds unique cache bytes,
per-path working bytes and sandbox expansion to its ordinary Git reservation,
persisting the charge before any miss is transferred. Restarted journals retain
that charge without recovering live authority.
