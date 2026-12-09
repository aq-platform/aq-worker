# Read-only Git remote in task workspaces (worker half)

**Status:** Draft proposal for owner review (task `e7a3b1c9-…f002`, 2026-12-09).
Nothing here is implemented. The aq-server half (task `e7a3b1c9-…f001`) had not
posted its interface contract when this draft was written. §2 lists exactly
what this design assumes from it. Each assumption is marked **[C-n]** where it
is used, so the draft can be checked against the real contract when it arrives.

**Owner request (2026-12-09):** agents need read access to Git beyond the
snapshot of main at `/aq/main`. They should be able to fetch and read main's
history, their own `aq/<task-id>` branch and any repair refs they were granted.
Push must stay impossible from the workspace.

## 0. Prior art and current boundary

- `09b56f8b` (completed) gave sandboxes a read-only checkout of main at
  `/aq/main` (`aq_node_git::SANDBOX_MAIN`, `main_view`, `main_note`). That
  checkout is a tree with no `.git` and no history. This proposal adds history
  and refs. `/aq/main` stays as it is.
- `a4d9e40d` (completed): nodes seed every bound project's repository ahead of
  time (`aq_node_git::seed`). The node already holds the objects an agent
  usually asks for. This design still does **not** expose that shared
  repository to the sandbox (§4.1).
- `25d69e01` (completed): a fetch is stopped only after it stalls
  (`fetch_stall_timeout_ms`), not on a total-time limit. The sandbox fetch path
  follows the same rule (§5.4).
- `80e51340` / `ef057ab6` (canceled, Epic 0 W2): the earlier central aq-git
  fetch/push design. The node-side pieces that came out of it remain: one
  repository per project per node, a worktree per attempt, the
  `/v1/git/<repository>` proxy with `AQ-Attempt` scope, and push under lease.
  Those pieces keep a hard rule (`crates/aq-node-git/src/lib.rs`, module doc):
  *the sandbox never sees `.git`. Only the node fetches and pushes, using the
  node credential.* This proposal relaxes the rule for **reads only**, through
  a separate path. The node's fetch, push and publish code is unchanged.

Facts this design builds on:

- `/aq/work` is filled from the node worktree without its root `.git`
  (`aq_sandbox_archive::workspace::collect_tree`). Copy-back makes the node
  worktree hold exactly the collected entries, except `.git`. Source
  checkpoint/export therefore never reads a root `.git` from the sandbox.
- The agent channel (`aq-agent-channel`, spec 0006 §5) is a Unix socket at
  `/aq/channel/aq.sock`. It holds the attempt's `aqa_` credential in memory
  only, replaces any `Authorization` header the caller sends, refuses
  node/worker namespaces, and closes on stop, at grant end and on revocation.
  **The agent holds no secret.** Its forwarder is bounded: one request per
  connection, `MAX_BODY` 4 MiB, no `Transfer-Encoding`. That suits commands
  but not pack streams.
- `git` is present in the sandbox images (`/usr/local/bin/git`, 2.56 in this
  sandbox).

## 1. Goals and non-goals

Goals, numbered as the task's acceptance criteria:

1. Configure a read-only remote, `aq`, in the attempt workspace. It points at
   the aq-server-proxied aq-git smart-HTTP endpoint and authenticates with the
   attempt-scoped credential from the server contract.
2. Let agents run `git fetch`, `git log` and `git checkout` on allowed refs.
   Push is impossible.
3. The credential is never in tracked files, is gone when the attempt stops,
   and is excluded from checkpoint/export.
4. Checkpoint and publish behave as today. Fetched refs never become publish
   inputs implicitly.
5. Harness guidance text tells agents how to use this.
6. Provide a test plan.

Non-goals: write access of any kind, sharing the node's repository or its
object store with the sandbox, changing `/aq/main`, the commit-recording route
(`COMMIT_NOTE`) or the push/lease logic, and any change to the server's
ref-authorization policy, which is aq-server's job.

## 2. Assumed server contract (to be reconciled with f001)

The worker needs the following from aq-server. Names are placeholders and
will be replaced by f001's names.

- **[C-1] Endpoint.** A smart-HTTP endpoint per repository under the *agent*
  namespace, for example `/v1/agent/git/<repository_id>`. It serves only
  `GET …/info/refs?service=git-upload-pack` and `POST …/git-upload-pack`,
  protocol v0/v1 and v2. aq-server proxies it to central aq-git.
- **[C-2] Attempt-scoped read credential.** The credential is bound to
  (attempt, generation) and authorizes upload-pack only. It is either the
  attempt's existing `aqa_` agent credential with a git-read scope added, or a
  separate token issued through a node-authenticated exchange
  (`NodeIssuer`-style) with the same lifetime and rotation rules as `aqa_`.
  Either way it lives only on the node, in the channel process (§4.2).
- **[C-3] Ref scope enforced by the server.** The ref advertisement lists only
  `refs/heads/main`, `refs/heads/aq/<task-id>` and the granted repair refs.
  `want`s of objects not reachable from those tips are refused (equivalent to
  `uploadpack.allowReachableSHA1InWant` limited to the advertised tips).
- **[C-4] Push refused by the server.** `service=git-receive-pack` and
  `POST …/git-receive-pack` answer 403 with this credential, whatever the
  worker does.
- **[C-5] Stale generation and revocation.** A request carrying a credential
  for a superseded generation, or for an ended or revoked attempt, gets a
  distinct status and a JSON error code, for example 409 `stale_generation`
  and 401 `session_revoked`. It never gets a partial pack.
- **[C-6] Streaming.** Responses may be large and are streamed. The endpoint
  does not require the 4 MiB command-body bound.
- **[C-7] Grant shape.** The worker learns the repository id, the task ref and
  the list of granted repair refs from the attempt's git grant
  (`GET /v1/git/grants/<attempt>` or its `/workspaces` form) through a new
  optional field, for example `read_refs: ["refs/heads/…"]`. Old grants without
  the field mean no repair refs.
- **[C-8] Capability.** The server offers the read remote only to workers that
  advertise `agent-git-read-v1`. Workers without the capability behave as
  today.

If f001 instead hands the sandbox a credential directly (a token file rather
than a channel-held credential), §4.3 gives the fallback. The rest of the
design is unchanged.

## 3. Agent-visible result

Inside the sandbox:

```text
/aq/work/.git        gitfile: "gitdir: /aq/git"   (never collected, §4.4)
/aq/git/             private repository, outside /aq/work
  config             remote "aq": url = aq://<repository_id>
                                  fetch = +refs/heads/main:refs/remotes/aq/main
                                  fetch = +refs/heads/aq/<task-id>:refs/remotes/aq/aq/<task-id>
                                  fetch = +<repair ref>:refs/remotes/aq/<repair ref sans refs/heads/>
                                  pushurl = aq-no-push://refused
                     remote.pushDefault unset; no credential.* entries
  shallow            start commit (and main head, if fetched at start)
  HEAD, index        detached at the attempt's start commit; index matches /aq/work as supplied
```

`git status`, `git diff` and `git log -1` work at once. History needs
`git fetch --deepen=N aq` or `git fetch --unshallow aq` (§6).

## 4. Design

### 4.1 Preparing the sandbox repository (node side, aq-node-git)

At attempt start, after the worktree and the `/aq/main` view exist, the node
builds `/aq/git` for the sandbox:

1. `git init --bare` into a staging directory beside the worktree (outside its
   tree, like `main_view`, `<path>.git-view`), then set the config shown in §3.
   The refspecs come from the grant ([C-7]). Each ref goes through the same
   validation as `valid_task_ref` / `oid` before it reaches argv or a config
   file.
2. Write one pack holding **only** the start commit, at depth 1. If the
   `/aq/main` view was created, also include main's head commit at depth 1.
   Use `git pack-objects --revs` with `--shallow` boundaries. Write `shallow`,
   point `HEAD` detached at the start commit, and run `git read-tree` so the
   index matches the supplied tree. The pack is charged against the same
   sandbox copy bound as the tree. If it does not fit, the remote is set up
   empty (no pack, no index), and the note says so (§6).
3. The node's shared repository is never mounted, and no `alternates` file
   points at it. That repository holds other attempts' refs
   (`refs/aq/unpushed/<attempt>`, other tasks' branches) and their objects.
   Exposing it would widen read scope beyond [C-3]. Everything the agent gets
   beyond the start pack comes through the server, under the server's ref
   policy.
4. The sandbox driver copies the staging repository to `/aq/git` and writes
   the `/aq/work/.git` gitfile after the tree copy. It removes the staging
   directory together with the worktree (`discard`, the same place that
   removes `main_view`).

This step runs only when the offer carries [C-8] and the grant has [C-7]. Any
failure in it is logged, leaves no `/aq/git`, and omits the note. The attempt
still runs, as today.

### 4.2 Transport: `git-remote-aq` and a channel git lane

Git has no setting for HTTP over a Unix socket, and the channel's command
forwarder is bounded (§0). Two pieces fill the gap.

- **`git-remote-aq`** (a multicall name of the installed
  `/opt/aq/bin/aq-worker`, on `PATH` as the harness checkpoint already is).
  Git runs it for `aq://<repository_id>`. It binds an ephemeral listener on
  `127.0.0.1` inside the sandbox and execs git's own `git remote-http aq
  http://127.0.0.1:<port>/v1/agent/git/<repository_id>`. It then relays each
  accepted TCP connection to `/aq/channel/aq.sock`. Git's own smart-HTTP
  client therefore does all the protocol work. The shim only rejects the
  following, before anything leaves the sandbox:
  - any path other than `info/refs?service=git-upload-pack` and
    `git-upload-pack`,
  - any `service=git-receive-pack` request,
  - any `Authorization` or `Cookie` header.

  The `aq-no-push://` push URL has no helper, so `git push` fails locally with
  "unable to find remote helper". This is defense in depth only. [C-4] is
  authoritative.
- **Channel git lane** (aq-agent-channel). This is a separate route table for
  the [C-1] prefix, alongside the existing forwarder rather than through it.
  It allows only the two upload-pack paths and methods. It injects the
  attempt-scoped credential [C-2] and streams request and response bodies.
  Response bodies are allowed to be chunked; request bodies are capped at
  1 MiB, since a fetch's negotiation POST is small. It has its own
  concurrency limit (2 streams per attempt) so pack transfers cannot starve
  commands or the checkpoint route. Redirects are off, as in the rest of the
  channel.

  When the channel closes (stop, grant end, revocation), the lane aborts every
  in-flight stream and drops the credential. The channel already zeroizes it.
  The lane never retries an upstream request. A failed fetch is reported to
  git, and the agent decides whether to retry.

### 4.3 Fallback if [C-2] puts the credential in the sandbox

If f001 requires the sandbox to present the credential itself:

- The node writes it to `/aq/channel/git-credential`, mode 0400, owned by the
  agent user. That directory is a node-managed bind that is not part of
  `/aq/work` and is not collected.
- `git-remote-aq` reads the file per connection and sets the header. The value
  is never written to `/aq/git/config`, to `credential.helper` output, to
  argv or to the environment.
- The node rewrites the file on rotation and deletes it as the first step of
  stop, before the copy-back. The collected-tree credential scan
  (`aq_sandbox_archive::workspace::credential_shaped`) recognizes only the
  `aqa_` and Claude token shapes. If f001's credential has a different shape,
  the scan has to learn that shape too, so a copy pasted into `/aq/work`
  refuses the result.

The channel-held form (§4.2) is preferred. With it, AC3 holds structurally:
the sandbox never holds the secret.

### 4.4 Checkpoint, export and publish (unchanged)

- `collect_tree` skips the root `.git` entry, whether it is a directory or a
  gitfile. `/aq/git` is outside `/aq/work`. Neither reaches copy-back,
  `NodeGit::record` / `finish` or source checkpoint/export. No change is
  needed in those paths. Tests pin the behavior (§7).
- Hibernation (`aq-worker` `hibernation::archive`) snapshots a workspace
  *including its git directory*. It must keep snapshotting the node worktree,
  not `/aq/git`. On continuation the node builds a fresh `/aq/git` for the new
  incarnation (§4.1), so fetched objects are not carried over and nothing in
  them can hold a credential. T4 covers this.
- What the node commits is the **content** of `/aq/work`, with the node's
  start commit or recorded commits as parent. That is unchanged. A ref the
  agent fetched, a branch it created, or a commit or merge it made in
  `/aq/git` is never a parent, never pushed, and never named in a result
  header (`AQ-Pushed-Ref` / `AQ-Pushed-Head`).
- An agent that runs `git checkout <ref> -- .`, or switches HEAD so the
  working tree changes, has changed files in `/aq/work`. Those changes are
  delivered like any other edit, as content in the reviewed diff, not as
  history. The harness note says so (§6).
- `aq environment try` and the commit-recording route keep using the node
  worktree. Neither reads `/aq/git`.

### 4.5 Stop, cancel and generation fencing

- **Stop / cancel.** The channel closes first, which aborts lane streams. A
  `git fetch` that is running sees a broken connection, exits non-zero and
  leaves `objects/pack/tmp_pack_*` or `.keep` files under `/aq/git`. Git does
  not update refs after a partial pack. Stop does not wait for the fetch:
  writer-stop proof is still the guardian's. `/aq/git` is removed together
  with the sandbox.
- **Stale generation.** The lane is bound to the channel's attempt identity
  (attempt + generation, `AttemptIdentity`). A server answer of [C-5]
  `stale_generation` or `session_revoked` closes the lane for good, using the
  channel's existing revocation handling. The shim then gives git a terminal
  HTTP error, so `git fetch` prints `fatal: … 409` / `401` and AQ's fixed
  message. There is no retry or re-issue. A successor attempt gets its own
  channel, credential and `/aq/git`.
- **Stall.** The lane stops a stream only after no bytes arrive for the
  node's `fetch_stall_timeout_ms`, never on a total time (`25d69e01`).

### 4.6 Limits

The objects land in `/aq/git` on the sandbox disk and count against the
template's disk limit, as `/aq/work` does. The lane does not add a separate
byte budget in v1. A follow-up can add one if measurements call for it. Lane
traffic is outbound from the node to the server origin the node is already
enrolled with (`Origins::Node`). No new external service is introduced.

## 5. Code touched (implementation plan, not done here)

| Crate | Change |
| --- | --- |
| `aq-node-git` | `sandbox_repo` module: build the staging repository (§4.1) and the guidance text (`git_note`, beside `main_note`). Remove it in `discard`. |
| `aq-node-git` `transport` / `workspaces` | Parse the optional `read_refs` grant field [C-7]. Validate each ref like the task ref. |
| `aq-agent-channel` | Git lane: route allowlist, credential injection, streaming, 2-stream limit, abort on close, terminal stale/revoked handling. |
| `aq-worker` | `git-remote-aq` multicall entry. The sandbox driver copies `/aq/git` and writes the gitfile. The `agent-git-read-v1` capability. |
| `aq-sandbox-archive` | No behavior change. Add tests pinning the exclusion of a `.git` gitfile (§7). |

New tests go into existing test binaries (AGENTS.md, build health). The
aq-worker lib-line ratchet applies: most of the code belongs in `aq-node-git`
and `aq-agent-channel`.

## 6. Harness guidance text

When the remote was prepared, the node appends this text, filled in like
`main_note`, after the `/aq/main` note:

> /aq/work has a read-only Git remote named `aq`. It starts shallow: only the
> commit /aq/work began from is present. To read history, run
> `git fetch --deepen=200 aq` or `git fetch --unshallow aq`. To get current
> main and your task branch, run `git fetch aq`, then use `git log aq/main`,
> `git log aq/aq/<task-id>` or `git diff aq/main...HEAD`. Repair refs granted
> to this task: `<list, or "none">`; they fetch the same way. Only these refs
> exist on the remote; other refs and pushes are refused. Fetches go through
> AQ and stop when your attempt ends.
>
> The repository lives in /aq/git and is not kept. AQ delivers the files in
> /aq/work, not your Git history: branches, commits, merges and fetched refs
> made here are discarded. If you check out another ref, its files become your
> edits in /aq/work and are delivered as changes. To keep an intermediate
> commit, use the AQ commit route described above.

If the start pack did not fit the copy bound, the first sentence becomes:
"It starts empty because the start commit did not fit the sandbox copy bound;
run `git fetch --depth=1 aq` first." If the remote was not prepared, the note
is omitted.

## 7. Test plan

Unit and integration tests use deterministic fakes: a fake smart-HTTP
upstream, either `git http-backend` behind a local test server or a scripted
response, and a temporary repository. There are no real sleeps; a held
response stands in for a slow fetch. Each test goes into the existing binary
for its area.

| # | Area | Test |
| --- | --- | --- |
| T1 | aq-node-git | The staging repo has the depth-1 start pack, a `shallow` file, the index equal to the tree, the exact refspecs from the grant, `pushurl = aq-no-push://…`, and no `credential.*` / `http.*.extraHeader` keys. |
| T2 | aq-node-git | A grant ref that fails validation (`..`, `.lock`, a non-`refs/heads/` name, a newline) refuses the setup. The attempt still prepares, without `/aq/git` and without the note. |
| T3 | aq-node-git | The start pack over the copy bound gives an empty remote and the "starts empty" note. |
| T4 | aq-sandbox-archive, aq-worker hibernation | `collect_tree` excludes a root `.git` *gitfile* as well as a directory. Copy-back leaves the node worktree's `.git` alone when the sandbox had a gitfile. A hibernation snapshot of an attempt with `/aq/git` holds no entry from `/aq/git`. |
| T5 | aq-agent-channel | The lane forwards `info/refs?service=git-upload-pack` and `POST git-upload-pack` with the injected credential. It refuses `git-receive-pack` (both forms), other paths and a caller `Authorization`, all without contacting upstream. |
| T6 | aq-agent-channel | Streaming: a response larger than `MAX_BODY` is relayed intact. A request body over 1 MiB is refused. A third concurrent stream waits, and command requests still succeed while two streams are held. |
| T7 | aq-agent-channel, **cancel mid-fetch** | Upstream sends half a pack and holds. `close()` is called. The held stream is aborted within the test's bounded wait, the client sees EOF before the pack end, no further upstream request is made, and the lane holds no credential after close (asserted through a test seam; the channel's existing close path already drops its `Zeroizing` credential). |
| T8 | aq-agent-channel, **stale generation** | Upstream answers [C-5] `stale_generation`. The lane closes, and later lane and command requests are refused locally. No re-issue is requested and no retry is sent. The same holds for `session_revoked`. |
| T9 | aq-worker (end to end, existing native runner test binary) | Real `git` + `git-remote-aq` + channel + fake upstream backed by `git http-backend`. `git fetch aq` gets `main` and the task ref. A request for a non-advertised ref fails. `git push aq` and `git push aq-no-push://…` both fail, and the fake upstream records zero receive-pack requests. |
| T10 | aq-worker, cancel mid-fetch end to end | During T9's fetch, hold the upstream and cancel the attempt. `git fetch` exits non-zero, the stop completes without waiting on it, the collected tree and the result's pushed head equal a run without the fetch, and the `tmp_pack_*` files are not in the export. |
| T11 | aq-worker, publish unchanged | The agent fetches `aq/main`, makes a commit and a merge in `/aq/git`, and edits one file. The published task ref's parent is the start (or recorded) commit, the pushed tree is the `/aq/work` content, and no fetched ref is named in the result headers. |
| T12 | aq-worker, credential absence | After any of T9–T11, no file under `/aq/work` or `/aq/git` and no process argv or environment holds the credential. The test builds the credential string at run time. With the §4.3 fallback, `/aq/channel/git-credential` is gone before copy-back. |
| T13 | capability | A worker without `agent-git-read-v1`, or a grant without [C-7], prepares exactly as today: no `/aq/git` and no note. |

Live qualification on docker-local and Podman, once f001 is deployed: one
attempt fetches main history and its own branch, `git push` fails, cancel
during an `--unshallow` fetch, and a superseded generation is refused. The
evidence is recorded under `docs/implementation/`, as for `09b56f8b`.

## 8. Open questions for the owner

1. Use a channel-held credential (§4.2, preferred) or a sandbox token file
   (§4.3)? This depends on f001.
2. Should the start pack also include main's head when `update_from_main` is
   false? (Current proposal: include it whenever `/aq/main` exists.)
3. Is a per-attempt byte budget on the lane wanted in v1, or a follow-up
   (§4.6)?
