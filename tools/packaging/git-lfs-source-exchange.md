# Trusted workspace LFS exchange

The node uses its existing authenticated transport and configured Access headers
on `/v1/git/grants/{attempt}/workspaces/lfs/{repository}`. No upstream URL,
Git credential or node authorization header is exported into a task. Proxies
and redirects are disabled. Requests carry `aq-source-api-version: 1` and
`accept-encoding: identity`; responses carry `aq-source-api-version: 1` and
`cache-control: no-store`. Encoded responses are refused.

* `GET /{manifest_sha256}` returns the **exact hashed bytes** of
  `{repository_id, binding_generation, checkout_head, entries}`. Entries contain
  `{path, mode, blob_oid, sha256, size}`. The worker verifies length, digest,
  source identity, destinations and committed pointer blobs. `checkout_head`
  is the granted Git commit string. There is no entries-only manifest API.
* `GET /{sha256}/object?binding_generation=...&checkout_head=...&size=...`
  streams `application/octet-stream`. The scoped manifest and current grant are
  checked even for a cache hit. Incoming bytes are verified for size and digest
  before atomic installation; interrupted reads never become cached objects.

Writes use the existing checkpoint protocol. Range is exactly
`{operation_id, binding_generation, base, head}`; `operation_id` is the original
checkpoint UUID. The journal retains the exact source and frozen range.

1. `PUT /checkpoint/bundle` has Range fields plus `transfer_id`, `size` and
   `sha256` in its query, and the raw Git bundle in its body. Its only transfer
   ref is `refs/aq-git/transfers/{transfer_id}`, pointing at the frozen head,
   with the granted base as a prerequisite. The stable transfer identity derives
   from the attempt, original checkpoint and exact repository/binding/revision;
   siblings sharing a checkpoint have different transfer IDs. The worker keeps
   the bundle outside the checkout for byte-identical replay. Any 2xx acknowledges
   exact stage/replay only. The server derives trusted manifest identity and
   ownership; staging grants no permission to publish.
2. `POST /checkpoint` sends Range JSON and returns `{missing:[{sha256,size}]}`.
   The server independently enumerates coverage from the staged Git range,
   including intermediate commits reverted at its tip. The worker refuses
   duplicate or unsolicited missing objects using its own range inventory.
3. `PUT /checkpoint/{sha256}` has Range fields plus `size` in its query and
   raw streamed object bytes in its body. Any 2xx means verified object acceptance.
   There are no chunk offsets, `aq-lfs-write` headers or completion-echo API.
4. Repeat `POST /checkpoint` until the missing set is empty, meaning complete
   coverage was durably verified. A missing set that cannot shrink fails.
   Only then persist the local covering receipt and use the existing protected
   task-ref push. Network errors never create a success receipt. After restart,
   replay staging and negotiate again before transferring missing objects;
   an object accepted before a lost response is not uploaded again.

Writable sibling result reports include `checkpoint_operation_id` at the top
level alongside `workspaces`, preserving the original checkpoint identity.
Read-only siblings never enter the write exchange. Ordinary non-LFS ranges
skip the LFS network protocol.

Portable JSON examples for worker/server tests are in
`tools/packaging/fixtures/workspace-lfs.json`. Deterministic wire examples and
outgoing request capture live in
`crates/aq-node-git/src/lfs/test_exchange.rs`, `preparation_tests.rs` and
`checkpoint_tests.rs`. Bundle-restored primary/read-only child coverage is in
`workspaces/bundle_tests.rs`; its scoped GET fixture checks authentication,
exact source queries and warm-cache reauthorization without an object re-download.
The peer verifies bundles with Git and independently reads committed pointer
blobs; it is a contract fixture, not proof of a deployed server. Run:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
cargo test -p aq-node-git --locked --all-features --lib lfs:: -- --nocapture
# Set AQ_TEST_GIT_RUNTIME to the verified runtime root to exercise child hydration.
cargo test -p aq-node-git --locked --all-features --lib workspaces::bundle_tests:: -- --nocapture
```

Locally these use real Git and a deterministic offline filter when official
Git LFS is unavailable. The existing workspace CI installs the pinned official
runtime and runs the same cases with `AQ_TEST_GIT_RUNTIME`; the native workspace
job also runs checkpoint/restart and bundle-restored child hydration cases with
the packaged runtime. Packaged Docker cases stay in that job. The real
worker/server cross-service check is still required for L11; a fixture run does
not satisfy it.

Cache eviction excludes pending, retained and backup pins, skips active leases,
and preserves unknown objects. Disk admission reserves cache, working-copy and
sandbox expansion bytes before hydration. Restored journals preserve charges
and recoverable local work, but do not renew authority.
