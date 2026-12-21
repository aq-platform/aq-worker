# Local source workspace adapter (WRK-06)

This page records the WRK-06 baseline. The opt-in worker 0.3.3 transfer consumer,
cold downloads and journal format 4 are described in
[resumable source handoff](source-transfers.md).

The supported adapter is `source::GitClient`, talking only to aq-git's public Unix socket protocol 1. `GitService::start(executable, binary_sha256, state_root)` explicitly starts an operator-selected pinned executable, validates its hash and permissions, uses a private root and unique private socket, and verifies advertised artifact/profile/operation capabilities. `GitClient::new(socket, root)` connects to an already managed service. These runtime paths are never assignment fields or agent grants. Startup refusal and uncertain stop leave aq-git's ownership fence intact; no automatic fence clearing is attempted. One exception, in the worker service only (`aq-node-service` `AqGit::start`, swarm phase 1 ruling): when a slot's aq-git was killed (a crash, `systemctl kill`) its state keeps an active `incarnation.json`, and the next start would refuse it with `recovery_blocked`. The service then clears that fence with `aq-git recovery clear-fence` (`old_environment_stopped: true`, the evidence `{owner_lock: free, guard_pid, boot_id}`), and removes the killed aq-git's socket, only when no process holds the state's `owner.lock`: aq-git's guard and its engine hold that flock until they exit, and the kernel releases a flock its holder held when it dies, so a free lock proves the previous owner is gone. A held lock, or a socket that still accepts connections, leaves both in place and the slot retries. `GitService` itself never clears a fence.

`Runtime::reserve_source(offer, client)` applies ordinary shared capacity/pending-storage admission after validating the existing local worker binding against the frozen source UUID, identity and generation. Register local bindings using aq-git's public administration interface before admission; no worker remote credentials are accepted. Eligibility does not allocate a checkout. `import_base` imports a completed controller-staged base artifact under the private incoming area; it validates manifest identity, base and canonical digest plus current active retained receipt. The controller must durably publish the entire incoming artifact before calling it. Artifact transfer/download, authentication, and provisioned client credentials are separate consumers and are not implemented here.

`prepare_source` records preparation and a durable operation UUID before requesting a private exact-base workspace. A lost or malformed socket reply holds the reservation; reopening the journal and calling the same API replays exactly the stored request/UUID. Successful workspace paths must canonicalize inside the configured aq-git workspaces root. The synthetic fixture guardian starts its process in that workspace. The cooperative Linux subreaper guardian remains the supported writer profile; reattachment and hostile isolation are not claimed.

`bind_source_transfer` freezes the intended authenticated HTTP transfer UUID separately from the aq-git artifact UUID and validates the exact transport manifest bytes before any receipt is accepted. A central receipt must match that transport UUID, aq-git retention handle, frozen source and canonical manifest digest; those two UUIDs may differ.

`checkpoint_source` requires the guardian's stopped state and kernel `ECHILD` proof. `export_source` records the exact manifest/bundle pending bytes, attaches the artifact to a new immutable report superseding its predecessor, and preserves the workspace. Source-backed reports do not claim success until `acknowledge_source` verifies the central transfer/source/canonical-manifest receipt and adds that receipt to a new report revision. Report acknowledgement cannot release source storage before central retention. `retire_source` requires stopped writers, central receipt and explicit report retention release before asking aq-git to retire the clean checkpoint. Ordinary `retire` refuses to remove source state until that step succeeds.

`reclaim_source(attempt, expected_storage_generation, client)` refuses while any source owner in the repository is active or unacknowledged. It releases only the selected attempt's known transfer/checkpoint/base handles, then asks aq-git for conditional reconstructible cache eviction. aq-git separately rejects other unknown dependents. No cache operation deletes arbitrary folders, scans the fleet or treats upload completion as retention. Remaining pending results continue to count against node admission even after execution slots are released. Source operation history is bounded at 64 actions per attempt and the existing journal byte bound remains effective. Unknown local aq-git dispositions continue to hold execution resources as well as storage. A never-started source with no create intent can retire after explicit decline/result release without inventing a guardian proof. A pending or allocated create cannot use this shortcut.

The default configured storage profile permits at most 64 MiB bundles and 512 MiB expanded source data. Install the public administrator configuration described by aq-git `docs/operations.md` before provisioning/importing bases into the dedicated fresh root: `artifact_limits.json` with `max_bundle_bytes:67108864`, `max_expanded_bytes:536870912` and an operator-selected `disk_reserve_bytes`. The runtime verifies advertised capabilities against `--source-max-bundle-bytes` and `--source-max-expanded-bytes` (defaults above), refusing the large engine defaults until explicitly configured. Existing roots must already have operated under that profile; lowering a configuration file does not shrink existing data. Normal builds never read repository-private metadata.

This profile reserves one 512 MiB repository pool allowance per repository, plus at least 577 MiB declared workspace/artifact headroom per active source attempt; the fixture uses 1 GiB per attempt. Two projects sharing one repository pay its pool allowance once. The configured synthetic driver supplies an 8 GiB managed disk admission budget and 256 MiB pending artifact budget. Pending input/output staging is measured at local import/export boundaries, incoming files are removed only after current source retention is verified, and actual over-budget bytes remain protected while new admissions fail. Retired cache and unreclaimed artifacts remain charged until successful eviction/staging removal. Actual stopped workspace sizes are observed in a bounded traversal (100,000 entries, depth 64, no symlink following); unknown accounting places the node in persistent drain. Physical headroom is rechecked on the aq-git volume, even when the journal uses another volume. These are conservative admission/observation bounds with sampled aq-git enforcement, not hard OS quotas or a scale qualification.

After eviction, replaying an old transfer is historical evidence, even under a new import operation UUID. Deliberate rehydration requires a fresh central artifact export/transfer UUID and complete bundle under the unchanged authorized source binding. `import_base` rejects historical released receipts rather than claiming the cache is warm. This was verified against the pinned component using public calls only.

Configure the outbound synthetic driver with `run-execution --aq-git-binary /absolute/aq-git --aq-git-sha256 <binary-sha256> --aq-git-state-dir /absolute/private-root`, optionally `--git-executable /absolute/git`. The three aq-git flags are required together. After verifying the managed service, the driver advertises `source-workspaces-v1`; it admits only exact registered bindings whose frozen base is already available. Cold base downloads remain WRK-07. It prepares before guardian launch, checkpoints/exports after stopped proof, emits `source_pending`, and preserves the workspace/artifact/report without submitting completion. Recovery likewise withholds source reports without a central receipt. Without this configuration the default driver advertises neither source capability and refuses source-bound offers. No driver advertises `source-transfer-v1`. WRK-07 adds the resumable HTTP consumer and WRK-08 adds a production harness. This document does not claim those clients already exist.

## Verification

Ordinary `cargo test --workspace --all-features` uses deterministic public socket peers and needs no sibling checkout or service. The real fixture is explicit:

```sh
AQ_GIT_TEST_BINARY=/absolute/pinned/aq-git cargo test -p aq-worker --test source -- --ignored --nocapture
```

It creates unique disposable Git repositories and central/worker roots, uses real aq-git public operations, imports an exact base, runs the synthetic guardian in an independent workspace, checkpoints dirty source, exports and validates a central receipt association, retires only after release, evicts the cache, rejects an old released transfer, rehydrates a fresh transfer for another project, and verifies unsupported `.gitattributes` refusal and active-owner eviction protection. The same real fixture runs the actual `aq-worker run-execution` binary against a fake authenticated HTTP coordinator and its configured real aq-git service, verifies source capability negotiation and workspace preparation/collection, and proves no completion/report acknowledgement occurs before central retention. Normal tests cover lost create responses with reopen/replay, preparation capacity holds, same-ID changed binding conflicts, current binding mismatch, disk admission pressure and checkpoint refusal before stopped-writer proof.

Recorded binary: source `f3660a89cbeac0e068105af2926dfdcb06a1daad`, SHA256 `9de33fd4e79d68a9cb8c72532ee03825dca3a3dbaf979bcd8770a53ef8fe9d3a`, built in pinned Rust 1.96.1 Bookworm image `sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663`. Public source archive SHA256 is `8f6a2f8ce04361c3cabaff5de7274505e28a042235da18cc346086f47e4c6cd5`. No sibling tree or private metadata is a build dependency.

Worker implementation version is 0.3.1 and journal format is 3. Format 1/2 migrations retain old guardian evidence/reports without fabricating source ownership or transfer receipts. A retained frozen format-2 reader verifies that old workers refuse format 3 without changing the file. Protocol package remains independently versioned 0.2.0. Managed aq-git receives a Linux parent-death termination signal; its own lifecycle guard/fence decides cleanup certainty. Restart reconciliation retries pending source collection from stored operation IDs after guardian stop proof, without relaunching the agent.

Initial 0.3.0 candidate checks on 2026-10-30: 73 ordinary workspace tests passed (66 retained baseline plus seven new protocol/source/migration cases), the explicit pinned real aq-git/workspace/actual worker binary fixture passed in 2.90 seconds excluding compilation, formatting passed, and strict Clippy passed across all workspace targets/features. The ordinary suite includes the retained Linux guardian crash cases; the real fixture uses the small configured source profile. These developer results do not establish production harness, WAN transfer, filesystem hard quota or many-agent performance acceptance.

The 0.3.1 recovery fix retries the same durable stopped observation before delivering the final report. A retryable network/endpoint failure during this exchange previously exited the driver before entering its result-report retry loop. The bounded retry keeps the original observation/report identities and stopped proof, never renews execution authority, and preserves data on exhaustion or permanent credential refusal. A deterministic actual-worker HTTP fixture injects a post-stop 503, proves the old failure, then verifies identical observation replay, one report and no renewed grant/relaunch. The full 74-test suite, formatting and strict Clippy validate the corrected candidate; the prior real source-workspace fixture remains source-profile evidence, without claiming it was rerun for this narrow retry fix.

## Extended workspace source validation

The supplemental `GET /v1/git/grants/{attempt}/workspaces` response keeps
`workspaces[]` for siblings. Optional `primary_lfs_v1` describes the primary;
optional sibling `lfs_v1` and `submodule_v1` describe that sibling. An LFS-only
primary is a workspace resource even when the sibling list is empty. Absent
extensions preserve the existing JSON representation.

`NodeGit::verify_workspace_sources` joins a trusted primary admission and
supplemental plan to the retained checkouts. It verifies attempt association,
exact revisions, clean trees, sibling grants, committed pointers, child pins and
committed `.gitmodules` declarations, and rejects omitted source requirements.
Its returned typed inventories remain in memory. Inventory bytes never belong
in the 32 KiB grant or journal plan.

The source-transfer owner supplies `ManifestTransport`. Its request binds the
attempt, repository, binding generation, checkout revision, SHA-256 and byte
length. Verification rejects changed or truncated bytes before parsing. This
interface deliberately defines no additional HTTP endpoint: the existing native
source API1 client transfers a primary Git bundle and does not implement this
extended manifest exchange.

A `SourceRevisionChanged` error carries the approved identity and actual
trusted checkout revision for source preparation. The preparation owner must
obtain fresh authorization for that revision and its requirements. Verification
with a fresh plan preserves the original worktree grant and merged candidate;
it does not renew access, replay the merge, or authorize a sandbox launch.
Restart likewise preserves identities without restoring launch authority.

`NodeGit::verify_authorized_workspace_sources` also joins the primary project
and checks an injected `SourceAuthorization` before transfer and after final
checkout inspection. The existing execution owner must supply current grant,
deadline and operation-receipt checks; the journal is never that authority.
Errors from this owner are sanitized. The returned `VerifiedWorkspaceSources`
exposes typed identities, placement descriptors and verified inventories to
hydration/mount consumers, without persisting inventory bytes or granting launch
permission. An assignment expiring during transfer cannot produce these inputs.

Per owner clarification (decision `1472fcd9-bcee-4661-9ea1-4e1a57972f8a`,
revision 2), X3 exercises this boundary using injected local recorded transport
and fixture grants. The primary-only >32 KiB inventory case now includes explicit
expiry, renewal, restart and operation receipt replay. The return fixture covers
main adding an LFS rule, a gitlink, and both; stale assignments fail, a refreshed
compatible assignment reaches the recorded launch boundary once, and retries
retain its receipt and merged candidate. Missing support for either required
feature remains ineligible independently. These launch receipts belong to the
recorded execution peer, not a new production receipt or checkout format.

Trusted native preparation hydrates LFS through the authenticated source exchange,
verifies each manifest and object, and revalidates hydrated files before launch.
The Docker driver accepts these ordinary prepared files. `require_supported`
continues to refuse LFS on the legacy preparation path. Neither capability is
advertised pending coordinated peer rollout. Local fixtures do not establish
live peer interoperability.

### Checkpoint staging and resumable LFS uploads (L7)

Native checkpoint, recording (`POST /v1/agent/workspace/commits`), cancellation,
result and recovery paths stage sandbox edits through `NodeGit::stage` (`git add
--all` with existing literal submodule exclusions, plus `git add --renormalize`
whenever `.gitattributes` changes) using the configured offline Git LFS clean
filter. `NodeGit::inspect_commit_lfs` and `NodeGit::collect_lfs_range` recompute
effective `.gitattributes` (`git check-attr --source=<commit>`) and canonical
pointer inventories across every new commit in `base..head`, including
intermediate assets reverted at the tip, while rejecting malformed, uncleaned,
stray or uncached pointers.

Read-only sources are refused before upload (`finish_result_with_checkpoint`
rejects sibling endpoints, `finish_siblings_with_checkpoint` skips read-only
siblings, and `retain_lfs_range` enforces `Access::Write` and checks the sealed
workspace plan). Pending checkpoint objects are durably pinned under
`<repo>/lfs/pending/<attempt>.json` before upload and across push conflicts or
interrupted journals; `objects::evict` unions durable pending pins with caller
pins and fails closed on corrupt pin records.

Checkpoint writes use the authenticated
`/v1/git/grants/{attempt}/workspaces/lfs/{repository}` prefix. First stage the
exact frozen Git range with `PUT /checkpoint/bundle` (Range, transfer ID, size
and SHA-256 in the query; raw bundle body), then `POST /checkpoint` with JSON
`{operation_id, binding_generation, base, head}` to negotiate `{missing}`.
Upload each missing object with `PUT /checkpoint/{sha256}` (Range and size in
the query; raw streamed bytes), repeating negotiation until complete coverage
is durably verified. Only then persist the covering receipt and push the task
ref. The scoped read manifest binds repository, binding and granted commit,
and is revalidated even on an object cache hit.

The existing `<worktree>.lfs-journal.json` retains the exact original source and
checkpoint; `<worktree>.lfs-transfer.bundle` retains byte-identical staging
replays. Per-repository transfer IDs distinguish siblings sharing a checkpoint.
Writable sibling results include top-level `checkpoint_operation_id`. Each
sibling freezes its head before staging, preserving later edits on retry.
See [the shared wire contract](../tools/packaging/git-lfs-source-exchange.md)
for routes, headers, payloads and executable fixtures.

## Read-only submodule children (M4)

A sibling with `submodule_v1` is a read-only child of the primary, or of a
writable sibling, whose repository matches `parent_repository_id`. The child is
its own exact checkout at `checkout_head == gitlink_oid` from its own
repository cache (never child main, never `git submodule init`, never the
declared URL). `Node::start_siblings` requires every gitlink in a parent's
committed tree to be exactly an authorized direct child (literal path and OID),
the parent HEAD to equal `parent_commit`, and the committed `.gitmodules` blob
to declare that path once. Legacy preparation refuses a child's LFS rules;
trusted native LFS preparation requires that child's own authenticated inventory
and repository-scoped objects. Nested gitlinks, a stale parent commit, a wrong
OID or an unknown parent are refused, preserving the trusted checkouts.

The trusted parent keeps the gitlink's empty placeholder directory. Staging
(`projects::ReadOnlySources::stage`) checks that the placeholder and its
ancestors are real directories and that the placeholder is empty. It copies the
child checkout without `.git` into the per-attempt snapshot and charges its
expanded bytes to the workspace budget. It then bind-mounts the snapshot
read-only at `/aq/work/<path>` (or `/aq/projects/<parent>/<path>`). Target
collisions and overlaps are refused. Uploads leave the placeholder out, so the
daemon creates the mount point. Copy-back (driver and recovery) drops anything
returned at or below a child path and restores the trusted placeholder, so the
parent's gitlink is never changed. Only the docker-local backend accepts
children: `Provisioning::from_plan` refuses them for native-host and synthetic
backends, and staging without a worker-to-daemon mapping fails.

Tests: `aq-node-git` `submodule_child_checks_out_exact_gitlink_and_refuses_mismatches`
(real Git, A versus advanced main B, two attempts torn down independently);
`aq-sandbox-archive` `projects::mount_tests` (one and six children, ordinary
siblings, unsafe placeholders, missing snapshot, space, backends, malicious
paths); the docker-local driver test with the Docker API double; and
`submodule_docker::real_docker_*` in `docker_local_backend`, which uses the
CI `tests` job's Docker daemon and pinned image. It prints the `docker inspect`
mounts, expanded bytes and child hashes as JSON, and writes them to
`$AQ_EVIDENCE_DIR` when that is set. Without a daemon it skips, except under
`CI`, where it fails.

## Authorized delivered pin updates (M6)

A child-first submodule pin update uses `Workspaces.submodule_pin_update_v1`,
which carries a `PinUpdateEnvelope` (`schema_version: 1`, `operation:
"submodule.pin_update"`, `operation_id`, `attempt_id`,
`parent_binding_generation`, and scoped `payload` agreeing across peers on
`parent_repository_id`, `parent_commit`, `modules_blob_oid`, `path`, `old_oid`,
`child_repository_id`, `child_binding_generation`, `delivered_oid`, and
`delivery_receipt_id`). On ordinary work `checkout_head` must still equal
`gitlink_oid`; only a validated transition distinguishes the old parent pin `A`
(`gitlink_oid == old_oid`) from the protected delivered commit `C`
(`checkout_head == delivered_oid`).

`NodeGit::apply_pin_update` (also wired through `Node::start_siblings`) checks
current authority (`PinUpdateAuthorization`) and the parent worktree's `HEAD`,
`.gitmodules` blob, and actual index before fetching `C` through the existing
authenticated sibling machinery (`NodeGit::start`). It journals
`PinUpdatePhase::ChildFetched` in `<primary>.pin-update.json` (preserving both
source receipts for `A` and `C`), re-checks authority and the actual old pin in
the index, applies `git update-index --cacheinfo 160000,<delivered_oid>,<path>`
with direct argument passing (no shell interpolation, no `--add`), verifies that
only the selected mode `160000` entry changed while other gitlinks, `.gitmodules`
and non-gitlink entries stayed byte-identical, and persists
`PinUpdatePhase::IndexUpdated`.

`projects::ReadOnlySources::stage` and `gitlinks::protected` call
`aq_node_git::pin_update::require_applied`, refusing to mount `C` or commit until
`IndexUpdated` matches the sealed grant. Restart after `IndexUpdated` reuses the
verified transition; interruption between fetching `C` and editing the index
replays once and re-verifies the actual old pin. Conflicting newer pins surface
`PinConflict` or `GitlinkMergeConflict` with both revisions visible. The child
repository is fetched read-only and is never published or modified from the
parent task.
