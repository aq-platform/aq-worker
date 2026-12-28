# Install the aq-worker service (Linux and WSL2)

This installs `aq-worker` as an always-on systemd user service with one or more
nodes, each running a server-controlled count of agent slots, enrolled with a single-use code. It is separate from the per-profile
container worker in [install-worker.md](install-worker.md). macOS is not
supported yet; the script refuses it.

## Prerequisites

- Linux, or WSL2 with systemd. For WSL2 follow "Prerequisites" in
  [install-worker.md](install-worker.md) (`/etc/wsl.conf` with `[boot]
  systemd=true`, then `wsl --shutdown` once).
- Permission to enable systemd linger. The installer enables and verifies it,
  using sudo if needed, so the service starts at boot without a login session.
- On WSL2, Windows PowerShell interop and `WSL_DISTRO_NAME` must be available.
  The installer registers the Windows sign-in task and keepalive automatically
  using the bundled `aq-wsl-autostart.ps1`. This service uses rootless Podman
  and does not need Docker Desktop. Windows starts the distro at **sign-in**;
  it does not run the worker before anyone signs in.
- WSL2 host load: see "Windows host load (WSL2)" in
  [install-worker.md](install-worker.md). The script prints the probe command
  when the host-load file is missing and never runs it.
- The rootless sandbox daemon: either its socket already exists at
  `$XDG_RUNTIME_DIR/aq-sandbox/podman.sock`, or pass `--sandbox-bundle
  podman-linux-amd64.tar.gz` and the script installs and starts it. Without
  either it exits with code 4.
- A single-use enrollment code, created from the Swarm page ("Add or update machine").

## The bundle directory

`--bundle DIR` holds:

- the four binaries `aq-worker`, `aq-session-host`, `aq-agent` and `aq-git`
  (the sandbox driver is `aq-worker` itself: `aq-worker sandbox-harness`);
- `native.json`.

Copy `native.json` from an enrolled machine of the same build. `native.json` pins exact
image and tool digests, so a file from another build will not match the binaries.
`--native-template` overrides the default.

A worker lists no repositories. It runs work for any repository the server's offer names:
the repository (its id, identity and binding generation come with the offer's source) is
registered with the slot's `aq-git` the first time the slot sees it, and again from the
attempt's recorded offer when the service restarts and recovers the attempt. A changed
binding generation is refused. Sibling workspace sources come from the offer's workspace
plan through node Git and need no entry either. Hand-started sessions take their repository
from the server's session spec. Adding a project needs no change on any worker.

`service.toml` no longer has `repositories` or `[manual.source_slugs]`, and
`aq-worker service enroll` has no `--repositories`. An installed `service.toml` that
still has either is rewritten once when the worker loads it, without them and with every
other setting kept (the file as it was stays beside it as
`service.toml.before-repository-removal`), so a remote update needs no edit. A document
parsed without that rewrite (a hand-written one) is refused with a message that says to
remove them. Object format: the offer's binding does not carry one, so the worker registers
repositories as `sha1`.

### Sandbox disk headroom

When sandbox storage falls below the node's configured free space, the worker
looks for rebuildable project caches on the affected filesystem before declining
work. Within each configured project it removes idle task slots in order of last
use, then sealed generations with no remaining overlays, oldest first. Even the
last toolchain key can lose its cached outputs under disk pressure. A future build
can repopulate them. Normal cleanup when opening a slot still uses the configured
key, size and age limits.

One sweep can run per cache root. It skips busy projects and locked slots, keeps
unfinished generations and preserves a project when overlay markers are unclear.
It checks free space before each removal and rechecks sandbox admission after
reclaiming space. Other filesystems, workspaces and journal evidence are outside
the sweep. If headroom remains insufficient the worker continues to defer work.

### After a failed attempt

A slot whose attempt failed is settled at once and comes up again. It reports to the
server (heartbeat, inventory) while it waits and only asks for no offer until the pause
has passed. Configure the pauses and recovery pass limit with the optional `[retry]` keys
in `service.toml`.

| Key | Default | Meaning |
| --- | --- | --- |
| `offer_pause_ms` | 3000 | After the server refused the slot (409, another 4xx, 503), one offer failed before its launch (its source, a local `aq-git` refusal), or the server was not reached. |
| `offer_pause_max_ms` | 30000 | Ceiling of that pause. It doubles while the same kind of failure repeats and starts again after another kind or a finished attempt. |
| `fault_backoff_start_ms` | 30000 | After any other failure (the sandbox, the disk, a refused credential) and after a failed recovery. Doubles until an attempt finishes. |
| `fault_backoff_max_ms` | 300000 | Ceiling of that back-off. |
| `recovery_pass_limit` | 6 | Failed recovery passes, or failed owed pushes, before the attempt's state moves to a reconciliation archive and the slot takes work again. Minimum 2. Source retention, transient transfer failures included, archives one pass earlier. Until then the slot reports `recovery_retry`. The count starts again when the worker build or the server build changes. |
| `recovery_hold_max_ms` | 1800000 | How long one continuous recovery hold may keep a slot before its state is archived the same way. From one second to one week. |

Neither limit applies while the slot's agent still runs: failed passes are not counted and the
hold time starts once the agent has ended.

A reconciliation archive (`reconciliation/<archive-id>` in the slot's state) keeps the journal
and the checkout and is never pruned. The machine report lists it as a recovery incident.
After the cause is fixed, the server's `slot_recover_archive_v1` order or
`aq-worker service recover-archive --profile <name> --node <n> --slot <n> --archive-id <id>`
puts it back into its slot, which recovers it when it is next idle.

A slot that fails as it starts cannot report; it waits the same time without reporting.

When the server's control reply carries `limits.recovery_pass_limit` (its `node-limits`
Settings value), that value replaces `[retry].recovery_pass_limit` from the next pass on: 0
never archives a slot for the count of failed passes, and 1 is read as 2. A server that sends
none leaves the `service.toml` value in force.

## Install

```sh
packaging/service/aq-install.sh --server https://aq.example --bundle ~/aq-bundle \
  --profile local --nodes 2 --machine-key my-box
```

Options: `--profile` (default `local`; lower-case letters, digits and `-`, at
most 32 characters), `--nodes` (default 1, at most 8; `--slots` is its legacy alias), `--name`,
`--machine-key`, `--cf-service-token`, `--native-template`,
`--sandbox-bundle` and `--reconfigure`.

The script refuses to replace a `~/.local/bin/aq-worker` that is not its own
link, and warns when the container worker `aq-worker@local` is running too.

The script, in order:

1. checks the platform, systemd and the machine key, then enables and verifies
   linger; on WSL2 it also installs the Windows sign-in task and starts its
   keepalive. A startup setup failure stops the installer before enrollment;
2. makes sure the sandbox daemon is running and enabled for the next boot,
   even when its socket already exists;
3. installs the four binaries into `~/.local/share/agent-q/runtime/` and links
   `~/.local/bin/aq-worker`;
4. runs `aq-worker service enroll`, which prompts for the code. A profile that
   is already enrolled is skipped (pass `--reconfigure` to enroll it again);
5. runs `aq-worker service install` (writes the user unit `aq-node@PROFILE`
   and starts it, or restarts it when it is already running);
6. prints the Windows probe command on WSL2 if needed;
7. prints `aq-worker service status`.

Rerunning the installer on an enrolled profile also repairs boot startup without
consuming another enrollment code. To check an existing installation:

```sh
loginctl show-user "$USER" -p Linger --value       # yes
systemctl --user is-enabled aq-sandbox-podman.service aq-node@local.service
systemctl --user status aq-node@local.service
```

Use the actual profile instead of `local`. For the Windows task and removal
commands, see "Autostart" in [install-worker.md](install-worker.md).

The enrollment code is typed at the prompt, or piped as the first stdin line.
With `--cf-service-token` the next two prompts (or lines) are the node's Access
client id and secret. Nothing secret is ever put in an argument, the
environment, a log or a unit file. The code works once.

`enroll` checks every argument (the server origin, the native template)
before it reads the code, so a typo never uses it up. The
server must be `https`; plain `http` is accepted only to `127.0.0.1` or `::1`.
If the machine key claim fails after the code was redeemed (for example the key
is in use), run the same command again: it resumes at the claim and needs no
new code. If Cloudflare Access refused the stored token at the claim, resume
with `--reconfigure --cf-service-token` and the new Access client id and secret.
The node credentials are written only once the claim succeeds, all of them
together. If a run stopped after the claim but before it saved the nodes, the
rerun says so: revoke the machine and enroll again with a new code.

### The machine key

The machine key is the one name for the machine: the Swarm page shows it, and
start, stop, drain and revoke act on it. It is `--machine-key`, or else the
lower-cased host name. It must match `[a-z0-9][a-z0-9-]{0,62}`. Node 1 claims it
on the server; the other nodes are minted under it. The machine's label is the
key too, unless `--name` gives another.

### Where the service keeps its files

- Configuration: `~/.config/agent-q/service/PROFILE/` (`service.toml`,
  `machine.json`, `native.json`, one `slots/N/worker.toml` per enrolled node).
- Durable state: `state_root` in `service.toml`, by default
  `~/.local/state/agent-q/service/PROFILE/`: each slot's journal, Git state,
  materials and archives. Archives are a rolling set over the whole state root:
  one older than `max_age_days` (default 14) is deleted, then the oldest until
  all together take at most `max_mb` MiB (default 20000). Both are keys of
  `[kept]` in `service.toml`; the service checks them each time a slot archives
  an attempt. Nothing deletes kept sandboxes yet; release them by hand (below).
- Runtime files: every Unix socket (aq-git's, tmux's, the session host's) and
  the session host's per-launch directories live under a short runtime root,
  `$XDG_RUNTIME_DIR/aq/PROFILE/` (for example `/run/user/1000/aq/local/`), or
  `/tmp/aq-UID/PROFILE/` when `XDG_RUNTIME_DIR` is unset. Each slot has
  `K/git.sock` and `K/host/` for node K's first agent; later agents use
  `K-N/git.sock` and `K-N/host/`. The service creates the root
  0700 and refuses one that is a symlink, belongs to another user or is open to
  others. These files do not survive a reboot, and need not.

A Unix socket path holds at most 103 bytes here, so `service.toml` is refused
at load (and `enroll` refuses before it reads the code) when a slot's socket
path would be longer; the error names the path and its length. With the
default runtime root this only happens for a long profile name (more than about
20 characters under `/run/user/1000`). Use a shorter profile, or set
`runtime_root = "/absolute/short/dir"` in `service.toml`: its parent must be
owned by you and writable only by you.

Agent capacity is a server Setting per node. Increasing it does not mint or enroll another
node. Existing `service.toml` files with `slots = N` still describe N nodes; new files say
`nodes = N`. A binary update keeps every node. See [multi-agent nodes](multi-agent-nodes.md)
for independent recovery, shared manual/queued capacity and explicit node retirement.

### Allowing the machine

There is no allow-list step. An enrolled machine is allowed automatically on
every credential and project that sets `allow_enrolled_nodes = true`. That flag
is set once per credential and project, never per machine.

### The Access token

If the server sits behind Cloudflare Access, add `--cf-service-token` and give
the node's Access client id and secret when prompted.

## Start, stop, drain and revoke

All four are on the machine's pane on the Swarm page.

- **Start worker**: the machine is offered work again.
- **Drain**: no new offers; running attempts finish.
- **Stop worker**: no new offers, and every running attempt is stopped. Its
  workspace is copied back, the work is committed and a handoff note is posted
  on the task thread. The task gets a new attempt that starts from that saved
  commit.
- **Revoke machine**: every node's credential is revoked and the service stops
  polling. Nothing can be minted under the key until a fresh enrollment.

Handoffs caused by Stop (`service_stop`) or by the owner taking over
(`owner_stop`) are not charged to the retry, lineage-time or sandbox-minute
budgets, so stopping a machine repeatedly never exhausts a task. A crash
restart is still charged, so a crash loop stays bounded.

### Is a handoff's work saved?

The handoff note is the driver's claim, written after the copy-back and
before the node commits, pushes or uploads anything, so it only says the work
"was copied back". The work is saved only when the result report proves it:

- a node-git attempt pushed its commit to the task ref (`AQ-Pushed-Ref` and
  `AQ-Pushed-Head` on the report, a `candidate_oid` on the handoff); its
  `source_receipt_ids` is `[]` by design;
- any other attempt names a central retention receipt in `source_receipt_ids`
  (a `source_transfers` row).

A node-git attempt pushes each commit it records to the task ref in the
background as it is made, and its result commit when it stops, so central
aq-git holds its work before the report. A failed background push does not
fail the record: `service status` shows it as "recorded commits of attempt
... not pushed yet", and the next record or the result push retries it. In a
project whose files use Git LFS, aq-git refuses pushes made before the result
(no LFS receipt yet); after the first such refusal the attempt leaves
everything to the result push. When the result push fails (the server refused it, or
another writer moved the task ref), the commit stays on the attempt's
worktree HEAD and the report waits. Each recovery pass retries the push with
the same commit until it lands, or until the server refuses the attempt as
closed (HTTP 403). `service status` shows the reason on the slot.

A report with `source_receipt_ids=[]` and `AQ-Push-Conflict: true` came from
an older worker, which kept the commit under `refs/aq/unpushed/<attempt-id>`
in the node repository for the project (`node_git.repositories` of the native
template, then `<repository>.git`). Read it with
`git -C <repository>.git show --stat refs/aq/unpushed/ATTEMPT`.

## Restart behaviour

After a service restart, a reboot or `wsl --shutdown`, the service recovers
each slot's interrupted attempt: it saves what the attempt had, reports it
once (a second recovery reports nothing new), and the server gives the task a
fresh attempt from the saved work. An attempt that fails while the service
runs is recovered the same way before the slot takes new work. Idle slots
start polling again. If every poll is refused, or recovery cannot reach the
server, a slot backs off from 30 s up to 300 s instead of looping.

A slot whose recovery is held (for example its sandbox is gone) stays held
until the owner releases it; the other slots and the service keep running,
even when every slot is held.

Recovery errors that are not a hold (`recovery_retry`) are retried at most
six times in a row (about 12 minutes at the default back-off). After that
the slot is held as `recovery_exhausted: attempt ATTEMPT: ...` with the last
error, shown in `service status` (the server sees `recovery_exhausted`). The
slot's state and the attempt's sandbox are kept. The held slot is rechecked
every minute and freed as soon as recovery succeeds; a recheck that fails
again keeps the hold without another round of retries.

### Diagnose a held slot

Available slots also support scoped [positive stop evidence](available-slot-evidence.md).
Pass `--expected-boot-id` and `--expected-generation` to match the historical
attempt; absence or slot reuse alone produces unknown, never stopped.

Run the diagnostic on the enrolled host as the service owner. Use the local
enrollment number for `--node` and the server's node UUID for `--node-id`.

```sh
aq-worker service diagnose-hold --profile "$profile" --node "$node" \
  --node-id "$node_id" --slot "$slot" --expected-attempt-id "$historical_attempt"
```

Each invocation reads the selected slot's current state under its recovery
lock. The JSON includes the observation time, allowlisted hold code, the
attempt named by the hold, and any validated local journal identity and stop
receipt digest. Fixed evidence-gap codes keep raw errors, paths, journal
contents and credentials out of the output.

Compare the local attempt, launch boot, assignment generation and stopped
receipt digest with the AQ owner's authoritative record for that node and slot.
Supply `--expected-generation` when the server generation is known. An unnamed
hold may show the journal's sole candidate with `hold_attempt_missing`. Keep
holds with missing or mismatching evidence and send the scoped JSON to the AQ
owner. Retry `current_state_unavailable` or `slot_state_changed` between
background recovery checks.

The hosted receiver can collect the same evidence over its authenticated
`POST /v1/worker/diagnostics` poll. Version 2 retains the empty poll body and
advertises `X-AQ-Receiver-Version: 2` and
`X-AQ-Receiver-Features: held_slot_diagnosis_v1`. The server can deliver a
`held_slot_diagnosis_v1` job to an enrolled node that advertises the feature.
The job supplies `operation_id`, `node_id`, the historical attempt's `boot_id`,
one runtime `slot`, `expected_attempt_id` and `expected_generation`. The
receiver selects the profile and local node number from its installation.

For a profile installed locally with `aq-worker service install`, activate the
diagnostics receiver as the same service owner. Use the profile directory
that contains the running service's `service.toml`.

```sh
profile=ms1
config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/agent-q/service/$profile"
unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
python3 packaging/service/worker-install-config.py install-hold-receiver "$config_dir"
systemd-analyze --user verify "$unit_dir/aq-hold-diagnostic-$profile.service" \
  "$unit_dir/aq-hold-diagnostic-$profile.timer"
systemctl --user status "aq-hold-diagnostic-$profile.timer"
journalctl --user -u "aq-hold-diagnostic-$profile.service" -n 20
```

This enables a separate user timer using the profile's existing HTTPS
enrollment. The receiver finds the active `aq-node@PROFILE.service` process,
checks its service configuration and runs the diagnostic from that process's
executable. The timer starts independently of the worker and polls every ten
seconds after a pass finishes. Use the existing control receiver for hosted
profiles.

After the server's supervisor capability is deployed, confirm a fresh version
2 advertisement with `held_slot_diagnosis_v1`, request diagnosis for the held
slot and record the production operation ID and report status. Compare the
report with the server's historical node, boot, slot, attempt and generation.

The acknowledgement uses the existing `operation_id` and `report` envelope.
The report has phase `held_slot_diagnosis` and a `details.status` of
`observed`, `stale_node`, `assignment_mismatch`, `unavailable`, `unsupported`
or `invalid_scope`. A held-slot identity mismatch includes the bounded
`details.expected_identity` described in [the held-slot identity contract](held-slot-identity.md). `ok` is true for
`observed`. Read `details.diagnosis.missing_evidence` for evidence gaps even
when the journal identity matches. Every `unavailable` report also includes a
nonempty `details.missing_evidence`, including setup errors and
`recovery_in_progress` when a recovery pass owns the current slot before any
binding is durable. Once a binding is published, a request with the reported
identity is answered while recovery owns the slot: `observed` with the journal
identity from the published snapshot, and
`missing_evidence = "recovery_in_progress"`. Identity mismatches are still
reported as such, and the local `diagnose-hold` output also gives
`next_action = "retry_inspection"`. The workspace that pass may be changing is
not observed. A hold naming
the requested attempt can include `recovery_failures.count` and
`recovery_failures.last_cause` from its saved failures file. The last cause is a
bounded category; private diagnostics stay on the node. Repeating a pending
operation with the same scope returns its saved report.

Before native recovery, verify the physical stop, retained checkout or sandbox
custody, and server disposition for that exact generation. Preserve the source,
journal, result and grant records. Confirm recovery using a later Started
receipt with a distinct attempt on the same node and slot. Check subsequent
Started receipts on sibling slots for continued work.

### Stopped output uploads

A stopped journal can have a frozen output checkpoint and upload with a missing
source receipt. `service diagnose-hold` includes its output commit, transfer ID
and any journaled receipt ID. Normal service recovery checks the original
transfer with the AQ server and replays its saved upload when necessary. A
matching central Git receipt is required before the service detaches the
generation. The custody directory keeps the original result outbox and checkout.

An enrolled host owner can request the same recovery for an absent sandbox with
`service recover-checkout --terminal-retention --detach`, using the original
attempt ID and `--expected-head` set to the frozen output commit. For
`terminal_retention_pending`, share the slot diagnosis and recorded cause with
the AQ owner. Have the server owner check the transfer under the original node,
boot, attempt, generation and repository binding. If status or replay is
refused, keep the generation held until the server can confirm the exact output.
A terminal custody receipt for the admitted input covers only that input.

After detachment, use `service status` to locate the custody checkout. Verify
the output commit with `git cat-file -e <commit>^{commit}` and compare the log's
output receipt with the server's retained transfer. Record a distinct later
Started receipt for each recovered slot. Central source custody and result
report recording are separate operations.

### Stopped attempts with missing workspace evidence

Use `service diagnose-hold` with the original node, slot, boot, attempt ID and
generation. `journal_unreadable` calls for checking access and retrying the
scoped diagnosis. `journal_attempt_missing` means no matching readable journal
was found in the inspected slot history. The local JSON includes a
`next_action` for those cases.

When the original journal has a physical stop, its acknowledged stop receipt
and the recorded result scope, the local diagnosis includes `source_workspace`
and the `stopped_receipt_digest` to match with the server. It works before a
result report has been recorded. `present` identifies the original pinned
checkout. `recorded_path_missing` records absence at the original path under the
pinned Git root at inspection time. `unverified` calls for checking directory
identity, permissions and any redirected route. The enrolled v1 receiver
projects its existing fields, so collect the local JSON from the service owner
and keep it with the disposition evidence.

For a stopped driver that owes source, `completion_waits` contains the latest
allowlisted receipt per stage from its private wait journal: `notify`, `copy_back`,
`outcome_claim`, `source_retention`, `stop_report`, `reconcile_native`, `native_upload`.
These receipts are bound to the original journal's boot, attempt and generation and
can be read while recovery owns the writer. The enrolled receiver sends them
along with `journal_attempt.report_intent_recorded` and `journal_attempt.result_failure`
only when the server's `held_slot_diagnosis_v1` job includes
`"accepted_sections": ["post_stop_v1"]`. Without that explicit acceptance, the
server-bound body retains the legacy v1 shape, including on receipt replay.
Unknown section names grant no acceptance. Local Rust diagnosis retains the
receipts regardless of server support; no transcript text or local paths are included.
`completion_waits` is an optional, non-null array of at most seven entries, one
latest entry per stage, read from at most the last 16 KiB of the wait journal.
Each entry has `attempt_id` (the scoped UUID string), `wait` (one of the stages
above), `state` (`started`, `completed`, `bound_exceeded`, `failed`) and
`observed_at_ms` (a u64 integer, including zero). Empty local evidence omits the
array. The optional journal fields are `report_intent_recorded` (non-null boolean)
and `result_failure` (null or `owner_unavailable`, `execution_unavailable`,
`storage_uncertain`, `stop_unknown`, `source_retention_unknown`, `report_unknown`,
`report_upload_pending`, `scope_changed`). Older workers may omit either field.
Local diagnosis receivers poll enrolled nodes independently so a slow sibling does not delay another node's reply.

The node owner fences a driver that exceeds 300 seconds after notify completed,
including a driver stuck in synchronous claim I/O or copy-back. Copy-back's
network bound remains 120 seconds and native upload's bound remains 120 seconds.
Native stop, completion and recovery passes each have a 300-second bound and
emit a typed failure. Stopped completion effects keep their original custody
owner until in-flight Git and filesystem work finishes; recovery retries a busy
owner, and reconciliation archiving refuses its locked state root. A timeout
never authorizes destroying the sandbox or releasing unretained source. Claude
final handoffs whose transcript ends without a Stop marker receive the same
30-second grace as Codex. Intentional Claude yields without a final handoff
continue waiting for their original background work.

Before requesting a terminal disposition, the enrolled host owner and the AQ
owner must establish that the attempt's output is absent. Tie the evidence to
the original assignment and stopped receipt. Check the local checkout,
container and work volumes, slot archives and detached custody, and have the
AQ owner check central aq-git refs and retention receipts, source transfers,
and outstanding effects or publication. Record the checks and their results
in the task. If any custody is found, use that source's recovery path. If any
check is inconclusive or an effect is unresolved, keep the hold and escalate
the specific missing evidence.

Once those checks establish loss and effects are accounted for, an authorized
AQ owner can end the stopped attempt's lineage with `attempt.abandon`. Include
the evidence references in its reason and record the receipt from
`attempt.disposition.show`. The disposition releases the task claim for a
fresh lineage and preserves the old source and effect records. Verify the
claim release and the new attempt separately. The operator supplies the
custody and effects checks for this command.

### Stopped npm workspaces

Stopped-work recovery can omit a disposable top-level `node_modules` symlink
from copy-back. It never follows the target or changes the stopped original.
The node checkout must have no entry at that path, or only the same link
(same target, untracked), which the copy-back then removes without following
it. Neither Git HEAD nor the index may track it or its descendants, and the root `.gitignore` in HEAD,
the node checkout and the returned tree must ignore it. A directory-only
`node_modules/` rule counts as install intent even though Git would not ignore
a symlink with that name.
Recovery uses the configured node Git executable, or Git on the worker's
PATH when none is configured. Missing or unreadable tracking evidence,
duplicate entries, changed ignore intent or another unsafe path
refuses recovery before copy-back writes. Credentials and sandbox ownership
still pass the existing checks. Refusals retain the stopped workspace and
show `copy_back_refused: attempt ATTEMPT: path PATH` in `service status`, with
the path bounded to 160 printable bytes.

After deploying this worker, restart the service using the upgrade procedure
below. Its ordinary recovery scans the retained journal, including attempts
already stopped or held before the upgrade; no new attempt or journal rewrite
is needed to apply the dependency-link check. Held slots are also rechecked
while the service runs. A retry keeps the original pending result submission
when available and resumes the journaled result, so it cannot create a second
result. Without a pending submission it records a failed handoff listing the
copied source changes. `recover-checkout --original-checkpoint` intentionally
excludes sandbox edits and does not verify recovery of those edits.

For the dashboard benchmark, the operator should open the task's Work view
(or use the supported `task.work` command under their own task-read scope)
and locate attempt `35f4785a-9083-5c27-b919-d5bfc14d1d41`. Confirm that
`stopped_result_recovery_pending` has resolved and inspect that attempt's
original result and source retention evidence, rather than a later attempt's
report. Use the report's pushed head / handoff `candidate_oid`, or its central
`source_receipt_ids`, as described in **Is a handoff's work saved?** above.
Inspect the retained commit's diff against its input checkpoint to verify the
benchmark edits, and its tree to confirm `node_modules` is absent. Repeating
the read should show the same result and source identity. A pending status,
copy-back message alone, empty receipt list without a pushed head, or push
conflict is not proof that the work reached the successor. If recovery still
refuses, retain the original and escalate the exact attempt and bounded path
shown by `service status`; do not infer the offending path for other slots.

After a crash, `systemctl --user kill` or a reboot, the attempt's session host
(its guardian) died too and cannot prove its own stop. The restarted service
looks for an outside proof that every process of the lost host is dead:

- `boot_changed`: the machine rebooted since the attempt started (the recorded
  boot id differs from `/proc/sys/kernel/random/boot_id`);
- `cgroup_teardown`: the service runs under systemd, the lost guardian's own
  process is gone, and the unit's cgroup holds only the service, the live
  guardians it knows (agents that outlived a service restart) and their
  descendants. This is checked for the one guardian on each recovery pass, so
  an agent that still runs does not keep another slot held.

With a proof, the service stops the attempt's sandbox (it is kept, never
destroyed), copies the sandbox's work back into the attempt's worktree,
commits it and pushes it, with the commits the agent recorded, to the
attempt's task branch. It then asks the server to release the attempt
(`POST /v1/worker/lost-attempts`, with the proof). The server fails it as
`lost_after_reboot` (not charged to the retry, lineage-time or sandbox-minute
budgets) or `lost_after_crash` (charged, like any crash) and retries the task.
`lost-ATTEMPT.json` in the slot's archived state records the pushed commit
(`salvaged`, `work`), and the slot is free again. Release the kept sandbox
with `service release-sandbox` (below).

While the push cannot land for a passing reason (aq-git or the server is
unreachable), the slot is held as `lost_attempt_work_unpushed`, nothing is
released and each recovery pass tries again; after `recovery_hold_max_ms` the
attempt's state is archived, as for any hold. A push the server refuses (the
attempt no longer holds its task), or one that failed `recovery_pass_limit`
times for another reason, does not hold the slot: the attempt is released and
its commit stays in the worktree, where the slot's owed push keeps it under
`refs/aq-kept/ATTEMPT`. A sandbox that cannot be copied back (none, no staging
evidence, a credential in its tree) is left as it is and only the recorded
commits are pushed.

Target (2026-11-13, implementation pending): after a successful salvage the
sandbox is deleted at once. A sandbox whose salvage failed is kept
only for inspection: at most `preserve.max_count` per machine (default 2),
each for at most `preserve.max_age` (default 3 days), then the service deletes
it. Both are settings. `service release-sandbox` then only deletes one sooner.
A planned restart or stop is unchanged. Details: worker spec 0001 §16.
Without a proof the slot is held and the proof is looked for again on each
recovery pass; if the server refuses the release, the slot is held for the
owner and the reason is logged.

The slot's aq-git was killed too. The restarted service removes the socket it
left and clears its ownership fence (`aq-git recovery clear-fence`), but only
when no process holds the aq-git state's `owner.lock`; otherwise the slot
retries with backoff. Which claimed sandboxes were preserved is read from the
recorded claims (durable state), so a reboot that empties the runtime directory
changes nothing: a preserved sandbox (its work was never copied back) is never
destroyed by the service, and other claimed sandboxes are still released.
Release a preserved one once you have looked at it:

```sh
aq-worker service release-sandbox --profile local --node 2 --slot 1 \
  --attempt-id ATTEMPT --reason "inspected; work not needed"
```

It refuses an attempt the slot's recovery still holds for salvage (its sandbox
holds the unsaved work), unless you pass `--force`. A lost attempt's record
(`lost-ATTEMPT.json`) marks its sandbox as kept; the service never destroys
it, even when the attempt had recorded a claim (`claim_unreported`: its work
is then in the archived worktree).

The stop timeout of the unit is the profile's `shutdown_grace_ms` plus 30 s
(a drop-in, `aq-node@PROFILE.service.d/stop.conf`).

## Upgrade

Install the new bundle's binaries over the old ones, then restart the unit:

```sh
for f in aq-worker aq-session-host aq-agent aq-git; do
  install -m 0755 ~/aq-new-bundle/$f ~/.local/share/agent-q/runtime/$f
done
systemctl --user restart aq-node@local
```

Replace `native.json` too if the build changed its digests: copy the new
bundle's file over `~/.config/agent-q/service/PROFILE/native.json` before the
restart. Do not enroll an enrolled machine again for an upgrade; re-running
the install script for the binaries skips enrollment.

## Uninstall and re-enroll

```sh
aq-worker service uninstall --profile local            # keep configuration and state
aq-worker service uninstall --profile local --purge    # also delete them
```

`--purge` deletes the configuration directory, the `state_root` and
`runtime_root` that `service.toml` names (custom ones too), and nothing else.
It does not revoke the machine's nodes: revoke the machine on the Swarm page.

After a revoke, enroll again with a new code from "Add or update machine": run
`aq-install.sh` again with the same `--profile` and `--machine-key` and
`--reconfigure`. The service is restarted with the new credentials. After a
purge, `--reconfigure` is not needed. The key can be claimed again only by a
fresh enrollment.

## Install from Add or update machine

The hosted command targets Ubuntu 24.04 and 26.04 on x86-64, including WSL2
with systemd enabled. It installs `libutempter0` for the bundled tmux when
needed. In **Settings → Framework connection → Add or update machine** or **Agents →
Swarm**, copy the command into the new PC's WSL terminal. Paste the one-time
code when the worker asks for it. The command downloads the pinned worker
bundle, prepares the rootless sandbox and matching image, then starts one slot.
It configures boot startup, including the WSL sign-in task, and can request sudo
for missing Ubuntu packages or systemd linger. A fresh WSL distro needs curl,
Windows PowerShell interop and a running systemd user session. No separate
Windows autostart command is needed for this installer.

Enrollment establishes the AQ connection without requiring provider accounts on
that machine. The hosted installer also installs the login receiver described
below. Select the connected worker in Agents → Swarm and use **Push Claude
token** to install AQ's saved Claude subscription token. Manual sessions are
enabled automatically after the first successful delivery.

A Claude token can instead be supplied with `AQ_CLAUDE_TOKEN_FILE` (an absolute
path) when installing. AQ-managed delivery writes AQ's private profile file and
keeps a personal login file intact.

No Codex login is installed on a worker. The server's login store holds the one
copy of the owner's Codex (ChatGPT) login. Every Codex agent, queued or started
by hand, leases the newest stored version when it starts and the worker writes a
login that Codex refreshed back to the store, so no copy is left with a refresh
token that another copy has already used. A hand-started session is checked
every `login_check_secs` (default 60, `[manual.codex]` in `service.toml`) and
once more when it stops; a newer stored version is installed into the running
sandbox, where Codex picks it up. The owner puts their current login into the
store with `aq-server import-login` on the server host. How old a stored login
may be when it is leased is the owner's Setting (Settings → Providers); the
server refuses an older one and the agent shows the reason. `[manual.codex]
auth_file` no longer exists: remove the key from an older `service.toml`, or the
worker refuses the file (`unknown field `auth_file``).

Before reporting success, the hosted installer checks the daemon's rootless
cgroup-v2 setup and runs a disposable container with the agent's bridge network,
memory/CPU/PID limits and tmux. The test mounts no provider login and invokes no
model. A failure prints the container engine's diagnostic and cleans up the test
container; an enrollment/heartbeat alone does not mean the installation passed.
The remote controls are installed before this check, so a failing machine can
return its diagnostic through AQ without copying terminal output.

The command can be rerun with the same bundle after an interrupted image pull.
It resumes an unfinished enrollment or reuses the saved enrollment. Use a fresh
distro or the regular upgrade procedure if another worker runtime already owns
the installation paths.
Configuration fixes can be delivered in the pinned bootstrap while reusing
the existing runtime bundle and enrollment.

Manual Claude sessions log in with the subscription token file named by
`claude_token_file` in the `[manual]` section of `service.toml` (an absolute
path; required whenever `[manual]` is present). The installer and Push Claude
token write it. The worker runs whatever model and reasoning effort an offer names:
there is no qualification measurement and no `[measurement]` section. A
`service.toml` that still has one (a machine updated remotely keeps the file its
installer wrote) is rewritten once by the worker when it loads the file: the
section is removed, and if the profile has a `[manual]` section without
`claude_token_file`, the old `token_file` value is set there. Everything else
is kept, and the file as it was stays beside it as
`service.toml.before-measurement-removal`. If `[manual]` is present and no token
file is named anywhere, the service then stops with `missing field
`claude_token_file``: add the key by hand or use Push Claude token.

### Prepare the download on the server

Run `packaging/service/prepare-worker-install.py --help`. Give it the active
service TOML, the matching worker binary and runtime directory, and the
installed Podman distribution directory. Supply the pinned Codex helper
directory with `--codex-helpers` when the native template names a Codex
runtime bundle. On an Ubuntu build host with a
dynamically linked tmux, install `patchelf` so the builder can package tmux
with its matching terminfo library. The builder verifies the pinned host
tools and image manifest before packaging. It does not distribute enrollment
files or subscription logins.
The output contains the checksummed installer, checksummed bundle and an nginx
configuration.

Start nginx using the generated file as an unprivileged service. For example,
`nginx -p /absolute/output/ -c nginx.conf -g 'daemon off;'`. The default
configuration listens at `127.0.0.1:28443` and proxies the worker API on
`127.0.0.1:28081`. It serves only the pinned registry manifest and its blobs,
using the existing loopback registry as source. Leave the AQ admin listener
separate.

Once that gateway runs, publish each later bundle with `--gateway-url` (for
example `http://127.0.0.1:28443`, the default listener). The builder then
replaces the image routes of the output's `nginx.conf` with the manifest and
blobs of the template image the bundle's `native.json` names, checks and
reloads that nginx (`nginx -p OUTPUT/ -c nginx.conf`, or `--nginx PATH`) and
GETs each path through the gateway. If any is not served it publishes nothing
and exits non-zero, so no machine is told to update to an image it cannot pull.
`scripts/ms1-worker-deploy.py` always passes it (`gateway_url` and `nginx` in
its configuration).

A restage with `--session-host FILE` replaces the base bundle's
`aq-session-host` and pins its digest in the bundle's `native.json`
(`executor.settings.host.helper`). `scripts/ms1-worker-deploy.py` always passes
the session host of the image it took the worker from, and publishes nothing
when the image has none: a worker started with another build's session host
fails every launch with "guardian exited before identity". A machine's receiver
update writes that pin to its own profile and to the machine's other hosted
profiles, which run the same worker file.

A restage keeps the base bundle's template. To ship a newly built and
allowlisted template, supply `--template NAME@VERSION`,
`--template-allowlist ALLOWLIST`, `--template-image IMAGE@DIGEST` and
`--gateway-url URL` together. See [template-rollout.md](template-rollout.md).

A restage also keeps the base bundle's `environment_requirements`. To declare what
an environment's copy must contain (for `aq-ms1-docker-local-claude`, the Rust
toolchain and its offline crate registry; attempts get no container runtime), supply
`--environment-requirements packaging/service/environment-requirements.json`, and
add the same declaration to the host `native_template` for later full builds. See
[environment-requirements.md](environment-requirements.md#rolling-out-a-declaration-to-the-fleet).

- **Tailscale**. Run `tailscale serve --bg --https=8443 http://127.0.0.1:28443`
  on the server host. On Windows, use its PowerShell and the Windows Tailscale
  client. Complete the tailnet HTTPS approval if prompted. Copy the private
  HTTPS address reported by Serve.
- **LAN**. On a host with an address reachable from the LAN, generate the config
  with `--listen PRIVATE_IPV4:28443 --tls-cert CERT --tls-key KEY`. Set up LAN
  DNS for the hostname in the certificate. Use a certificate trusted by the
  worker binary and curl. For a WSL server, the Windows host must route the
  chosen LAN address to this worker ingress. A LAN reverse proxy with a trusted
  certificate can also use the default loopback ingress as its upstream.

Set `VITE_AQ_WORKER_INSTALL_URL` to the resulting private HTTPS origin and
`VITE_AQ_WORKER_INSTALL_SHA256` to the builder's `installer_sha256` when building
the dashboard. **Add or update machine** copies the pinned command and generates a
separate single-use code. For each new bundle, use its new installer checksum
in the dashboard build. Verify `/healthz` from the target WSL terminal before
enrolling the first machine.


### Standard supervisor deployment tool

On the deployment host, install the tool from the reviewed worker checkout:

```sh
sh scripts/install-ms1-worker-deploy.sh
~/.local/bin/ms1-worker-deploy.py --help
```

The setup replaces `~/.local/bin/ms1-worker-deploy.py` with this checkout's
implementation (an optional first argument selects another bin directory).
Point supervisor commands and any existing deployment timer at that installed
path, using the existing `~/.config/agent-q/ms1-worker-deploy.toml` configuration.
Rerun setup when updating the checkout so supervisors inherit rollout fixes.

#### Deploy the provider-records worker

1. Pause the scheduled deployer. Record `ms1-worker-deploy.py status` and retain
   the current image digest, installer digest and bundle digest for rollback.
   Save the profile's Antigravity and OpenCode opt-in settings before editing them.
2. Deploy the aq-server catalog and Definitions from the same worker revision
   first. Confirm that schema 3 control replies request Codex 0.180.0,
   Antigravity 1.5.25 and OpenCode 1.19.6 by their catalog archive digests.
   Allow the node to reach the catalog's vendor URLs and confirm the desired
   set's byte limit covers each archive and extracted executable.
   Keep the previous workers eligible for their existing Codex jobs until the
   updated node has verified capacity.
3. Check the gateway's current bundle. A worker-only rollout reuses its template
   digest, result adapter Definitions and Codex helpers. The catalog's exact
   version 1 image recipes and version 2 bundle recipes for this release are
   accepted by the new worker. The embedded Codex and the packaged helpers
   must match 0.180.0 for an image launch before a bundle becomes available.
   If the existing bundle still has the 0.177.3 Definitions, image CLI or helpers,
   prepare the matching installation using [the CLI update runbook](harness-cli-update.md).
   Select Antigravity and OpenCode where needed using [the profile opt-in steps](template-rollout.md#6-opt-in-a-hosted-profile).
4. Set `NEW_WORKER_IMAGE` to the reviewed `ghcr.io/aq-platform/aq-worker@sha256:…`
   reference. Install this checkout's deployer and apply it on the deployment
   host. The deployer drains and updates one hosted machine at
   a time. The receiver checks the candidate native configuration and tests
   the candidate worker bind and checkpoint command in the pinned sandbox
   image before installing the candidate.

   ```sh
   sh scripts/install-ms1-worker-deploy.sh
   ~/.local/bin/ms1-worker-deploy.py apply --image "$NEW_WORKER_IMAGE"
   ~/.local/bin/ms1-worker-deploy.py status
   ```

5. Verify each completed deployment has a `sandbox_checkpoint_worker` receipt
   with status `passed` and the expected template image. In the server's
   machine inventory, check fresh worker versions and schema 3 bundle reports
   with `installed: true` and matching `bundle_digest` for the three CLIs.
   Start Codex and Antigravity attempts and retain the node and attempt IDs,
   CLI startup events and template digest before resuming the deploy timer.

If a schema 3 server still requests Codex 0.177.3, the new node reports Codex
0.177.3 with `installed: false`, no `bundle_digest`, and
`harness_bundle_catalog_mismatch` naming 0.180.0 as its own version. It fetches
no Codex bundle for that request. The 0.177.3 offer also fails the new worker's
closed Codex recipe, so that node stops taking fresh 0.177.3 Codex work even if
the image contains that executable. Keep the old workers serving those offers
until the matching server catalog is live. A pre-schema-3 server sends no
desired bundle set, so the worker uses the template executable subject to the
same pinned recipe checks.

To collect a credential-free startup record on a qualification node, copy
`/usr/local/bin/aq-worker` out of the reviewed worker image. Set
`AQ_QUALIFIED_WORKER` to that executable, `AQ_DOCKER_LOCAL_SOCKET` to the
qualification node's dedicated sandbox daemon socket, `AQ_SANDBOX_PODMAN`
to its Podman client, and `AQ_DOCKER_LOCAL_IMAGE` to the already pulled sandbox
image pinned by digest. Run from the matching source checkout and retain the
output. The probe uses the node's bundle installer and verifies both hashes
before launching the CLIs in network-disabled containers. It observes Codex's
`turn.started` and Antigravity's `init` with an unused loopback endpoint.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
cargo test -p aq-worker --locked --all-features --test docker_local_backend \
  live_catalog_agents_start_on_the_sandbox_image -- --ignored --nocapture
```

To go back, keep the timer paused and restore the previous profile opt-ins.
Set `PREVIOUS_WORKER_IMAGE` to the saved image reference by digest. Reapply it
if its installer is already recorded in `status`.

```sh
~/.local/bin/ms1-worker-deploy.py apply --image "$PREVIOUS_WORKER_IMAGE"
~/.local/bin/ms1-worker-deploy.py status
```

For an individual machine, use **Update controls** with the retained prior
installer digest after draining it and waiting for its attempts and manual
sessions to finish. Verify the old worker revision, template and fresh Codex capacity
before reopening admission. Coordinate any server catalog rollback with the
workers that can serve it, and resume the deploy timer only when its configured
image points to the intended build.

Each newly published installer records `qualified_image` in `state.json`: the
Docker image ID, repository digests, and verified worker version. If a later
registry pull fails, resume that publication with an explicit immutable reference:

```sh
~/.local/bin/ms1-worker-deploy.py apply --image 'repository@sha256:<digest>'
```

Use the repository digest from that publication's `qualified_image.digests`.
The local image must still have that digest, image ID and source revision label,
and its extracted worker must report the recorded version. A matching publication
reuses its installer and the existing machine rollout receipts. Tags always pull
from the registry, including on repeat apply; a failed tag pull cannot authorize
using a cached image. Missing qualification (including older publication records)
or a missing or mismatching local image returns deferred status 75 with a reason;
restore registry access and retry the requested reference. No local evidence is
inferred from an old manifest alone.

After rollout, obtain an owner-host `status` receipt and check its published
revision and immutable image evidence, per-machine completed deployments, update
operation IDs, final admission generation and observed worker versions. Local
fake-host tests do not replace this production verification.

Rollout checks every node for active agents, manual sessions and authoritative
allocations before draining, then reads them again after the generation-fenced
machine drain. A claim acquired between those reads prevents installation until
it ends. A busy sibling node prevents updating that whole machine. The selected
receiver must still be fresh after the drain, and successful installation still
requires the expected worker revision and a fresh capability inventory from all
nodes. No journal, sandbox or quarantine cleanup is part of this tool.

Installer delivery also requires an explicit `receiver_update_v1` feature in
the diagnostics feed's receiver `features` array. A fresh local diagnosis timer
is insufficient. Machines with only that timer, or legacy receivers without
explicit installer capability, are listed as belonging to their enrolled service
operator before any drain. That operator owns the existing service update
procedure; the deployer does not replace a locally installed worker binary.

The worker receiver protocol keeps the legacy `{}` poll body and version `2`.
On job polls and receipt submissions, `X-AQ-Receiver-ID` distinguishes `local_diagnosis` from `hosted` for
the same enrolled node. `X-AQ-Receiver-Features` is a comma-separated list of
supported job kinds. Both receivers announce `held_slot_diagnosis_v1`,
`slot_recover_archive_v1` (queue a reconciliation archive for recovery),
`capabilities_refresh_v1` (`worker.capabilities.refresh`: polling slots reprobe
environment requirements and report a fresh inventory, see
[environment requirements](environment-requirements.md)) and
`slot_release_v1`, the server's order to free one held slot: the receiver writes
`server-released` into the slot's `current` and the worker's next pass archives it.
The receiver answers the order only once the worker acted on it: `ok` when that
state is archived, which frees the slot, and not `ok` with the reason when the
worker still holds the slot (`server-release-held`) or its service is not running.
A released slot's owed push is tried once; whatever it fails with, the commit is
kept as `refs/aq-kept/<attempt>` in the node repository, the slot is freed and the
server is told, which shows the commit and the reason on the task.
Hosted receivers also announce `sandbox_startup_v1`, `receiver_update_v1` and
`service_restart_v1`.

Server integration is pending in aq-server task
`c4b1d7e2-9a3f-4e6b-8d15-fb8b7dd90a01`: persist freshness and features separately
by `(node_id, receiver_id)`, expose each receiver's `features` array and
`receiver_id` in the diagnostics feed, and filter queued jobs by that receiver's
supported kind before claiming. Do not merge capabilities across receivers or
infer installer support from version, freshness or missing features. The helper's
HTTP request function is the protocol boundary; there is no Rust receiver wire
type for these polls. Older servers already claim inside the poll before returning
the kind. The earliest worker refusal is therefore immediately after delivery:
raise a local unsupported-delivery error, with no completion acknowledgement,
execution or cached receipt. There is no new wire refusal message. Preventing
the old server's claim requires the server change above.

For hosted machines that can take the same workloads, enable automatic update
reservations in the supervisor's TOML configuration. Use machine IDs from
`/api/v1/swarm`.

```toml
reservation_machines = ["desktop-machine-id", "laptop-machine-id"]
reservation_cooldown_secs = 1800
```

Use one deployment supervisor per fleet, or have all controllers for the fleet
point to the same `state_dir` on a filesystem that shares `flock` across those
hosts. Use the same fleet configuration and gateway on each controller. The
supervisor holds the fleet lock through reservation, installation and cleanup.
After a process exit, its persisted ownership record keeps the next controller
from opening another window until it reconciles the first one. The rollout journal
marks these windows with `kind = "reservation"` for the reservation supervisor.
For moving image tags, the deployment host uses `docker buildx imagetools inspect`
to check the registry manifest during the window.

After three busy deferrals for the same qualified image revision and machine
generation, `apply` can reserve that machine even while it has live allocations.
Another configured machine must report fresh eligible capacity with at least one
idle slot. It remains open to dispatch while the selected machine drains. The
supervisor can send the installer once every target node reports zero compute
claims and manual allocations observed at or after the confirmed drain, and its
agent and manual-session checks are clear. The receiver's reported version and
fresh inventory are required before normal completion.

The `drain_timeout_secs` deadline starts before the drain request and includes
registry, receipt and inventory reads. The supervisor closes the window when the
image tag moves, evidence becomes unavailable, or the deadline passes before
installation starts. A submitted receiver job is reconciled before reopening
admission. A later timer invocation of `apply` recovers interrupted cleanup before
pulling an image. `ms1-worker-deploy.py reconcile` can also handle expired windows
and interrupted cleanup directly. The supervisor uses the persisted drain and
start operation IDs to recover replies and leaves a later operator generation in
place. A canceled or expired window starts the fleet-wide reservation cooldown
when cleanup finishes. Normal idle rollouts can continue after cleanup.

For a deployed observation, use `status` to record the reservation's machine,
image revision, drain deadline and operation, receiver update operation, verified
version, and final admission generation. If runnable work exists, confirm that
the restored generation admits a fresh grant on the updated machine.

Admission requests are saved in `state.json` before sending, with explicit operation
IDs and the original expected generation. Both drain and start inspect the operation
journal, including after an uncertain CLI reply. Only a definite `rejected` receipt
with error code `busy` permits a new operation ID; each invocation sends at most
three requests per admission transition, separated by `poll_secs`. Exhaustion is
`admission_busy_exhausted` and returns recoverable exit status 75, without marking
the worker revision failed. Pending or unavailable receipts also defer; the next
run inspects the same operation rather than issuing a replacement.

`status` includes per-machine `deployments` receipts with drain/start operation IDs,
receiver update IDs, the pinned revision, original admission generation, and final
machine observation. Interrupted runs resume the pinned deployment and reconcile
existing receiver jobs before sending an update. Admission reopens only at this
rollout's confirmed drain generation. A later operator action, an initially drained
host, or a revoked host does not authorize reopening. Legacy `drained` entries
without an operation and generation fence do not prove ownership and require
operator review if admission needs reopening.

Before sending the drain, the deployer saves the machine, owner and wall-clock
deadline under `deployments.<machine>.window` in `state.json`. The deadline is
`drain_timeout_secs` from the first request and bounds the idle wait across
restarts. The deployer records the confirmed generation and drain operation ID
when it verifies the receipt.

The supervisor's scheduled `apply` reconciles expired windows and interrupted
cleanup before image resolution, including for failed revisions. Run
`ms1-worker-deploy.py reconcile` to perform the same recovery independently.
Reconciliation verifies the drain receipt, checks for deployer holds, and uses
a journaled start operation fenced to the confirmed drain generation. Running
attempts retain their IDs. The release receipt records the resulting control
and observed per-node capacity.

Inspect `window.reason` and `window.history` for `deployer_hold`,
`receiver_update_in_flight`, `drain_unconfirmed`, `admission_ownership_unknown`,
`evidence_unavailable`, and pending or busy start receipts. These defer
reconciliation with exit status 75. A newer operator generation closes the
window as `operator_generation_changed` and preserves the operator's control.
An API outage during cleanup leaves the revision eligible for a future rollout.

Each receiver update and rollback is saved in `requests` before it is sent.
A reset connection, an HTTP 5xx or an unreadable reply proves neither success nor
failure. If the server reads fail three times in a row, or the job or a fresh
inventory is still missing after `update_timeout_secs`, the run defers with
`receiver_update_unconfirmed` or `receiver_update_pending`. The window keeps its
drain, and `deployments.<machine>.pending` records the reason. Nothing is rolled back.
Later `apply` and `reconcile` runs check the same operation ID again. If the
job feed no longer lists it, they resend it under that same ID while the
machine is idle at the window's generation. Success needs all of these:

- a completed job for the selected node
- the job's `details.installer_sha256` equal to the installer sent
- the expected worker version
- a capability inventory from every node, observed after the request, that
  reports this version

An already successful installation then reopens admission at the window's
generation with one start, without a second update or a rollback. Only a receiver
that reports a failure or another worker counts as a verified failure, and so does
a fresh inventory in which every node reports another version. A verified failure
is rolled back once, and a verified rollback failure holds the machine. Under a
newer operator generation, the window is superseded and no rollback is sent.
A mismatched node or installer reports `receiver_update_identity_mismatch` and
waits for review.

The exact legacy terminal refusal `This receiver does not support the requested
check.` (`ok: false`, phase `receiver`) is handled separately when its operation,
node and update kind match, and any installer digest present matches the request.
It records `receiver_update_unsupported` durably and closes only this rollout's
own drain using the existing generation fence. It sends no rollback or repeat
update, even if the completed job later disappears from the feed. A newer
operator generation remains in control. Other machines continue updating to the same
release. If the affected receiver still advertises installer capability, the
deployer reports that machine deferred. After repairing the receiver, use
`apply --retry-failed` to retry that revision. Other errors and mismatched receipts
retain the existing uncertain-outcome handling.

In the simulated outage test, laptop's generation 6 window expired at
10:22:00 UTC. The cleanup and the first restarted run both recorded
`evidence_unavailable` for HTTP 503. After recovery at 10:22:15 UTC, the receipt
showed one confirmed start at generation 6 and running admission at generation
7. Node `n1` was online with four occupied slots and four compute claims.
Attempts `attempt-0` through `attempt-3` retained their IDs.

The linked Server prerequisite is task
`eb1267c2-267c-4188-a158-cc747d368e01` (a draft contract handoff under worker
task `733b6eff-de82-4c53-899d-b0c53e02d288`; server implementation and deployment
remain separately owned). The requested `/api/v1/swarm` contract adds
`nodes[].allocation` with `schema_version: 1`, nonnegative integer
`compute_claims` and `manual_sessions`, and UTC RFC3339 `observed_at`.
The server must count live compute claims even when no agent is visible, and
manual allocations in pending, preparing, running or stopping states, from the
same authoritative read as the machine control. Unknown or incomplete authority
must return null or omit the field. The consumer requires both counts to be zero
and the observation to be no older than `receiver_fresh_secs` relative to the
swarm's `server_time`; future, stale or malformed evidence prevents updating.
Until that Server change ships, an absent field retains the conservative
`slots.occupied == 0` check. Recovery holds are never subtracted from occupied:
a live claim can overlap a hold. A zero authoritative allocation allows recovery
fixes to install while stopped custody stays intact.

### Push saved logins to a connected worker

The hosted installer installs a user timer, `aq-login-sync-<profile>.timer`, alongside
`aq-node@<profile>.service`. In Agents → Swarm select a worker and select **Push
Claude token** under Claude token. Only the Claude token is delivered this way;
a Codex login is leased per agent (see above). Delivery is queued while
the worker is disconnected or its machine has active agents. The dashboard shows
queued, installed, or failed status. A failed installation can be retried with a
new push. An uncertain request is retried with the same operation identity.

A worker installed before this receiver was shipped needs the current hosted
install command once. It retains its enrollment, configured node count and runtime.
Subsequent login pushes require no terminal command or new enrollment code.

The receiver uses each enrolled slot's credential over the installation's pinned
HTTPS origin and refuses redirects. The server serves only the explicitly requested,
permitted Claude subscription token, using its current versioned material owner. API
keys and other credentials are excluded. Neither the dashboard nor the SQL queue
receives secret material. Worker files live in the profile's `provider-auth`
directory (0700), with individual files written atomically as 0600. This changes
AQ's configured token path without overwriting a personal Claude login file.
New provider support restarts the worker only while the machine is idle; updates
to material at existing paths are available to the next agent without a restart.

Inspect the receiver with `systemctl --user status aq-login-sync-local.timer` and
`journalctl --user -u aq-login-sync-local.service`. Diagnostics deliberately omit
HTTP response bodies and credentials. To stop future delivery on this installation,
disable its timer; revoke/remove the worker in AQ to reject future authenticated
requests. Existing provider sessions still require their normal Stop agent control.

### Remote diagnostics

The updated receiver also polls owner-requested diagnostics. Select a worker and
use **Run checks** to test its rootless daemon, cgroup settings, pinned image,
container creation/start and tmux through the same Docker API policy as an agent.
The dashboard receives the failing phase and engine diagnostic automatically;
terminal output does not need to be copied between machines. Recent-session
metadata reports whether a sandbox was created, without collecting agent output
or provider files. Tests use a unique disposable container/volume and no model.

Older receivers need the current hosted installer once. Afterwards **Update
controls** queues a receiver update using the dashboard's pinned installer hash.
The receiver downloads that script from its enrolled HTTPS origin, verifies it,
and atomically replaces its own embedded Python code. It then downloads the
worker bundle the script pins and verifies it against that checksum. It unpacks
the bundle where a full install puts it and pulls the image named by the
bundle's native template, by its digest, into AQ's sandbox daemon. Only then does
it replace `aq-worker` and the profile's native template, and restart the worker.
So a remotely updated machine launches the image its bundle names, as a freshly
installed one does. If the pull fails, the worker and template are left as they
were, and the report gives the engine's reason. The report names the image and
whether it was pulled.
It does not execute the downloaded installer shell or change enrollment, and the
bundle's other runtime programs change only with a full install.
Updates and diagnostic receipts are durable and retried by identity. No generic
remote shell command is accepted by this protocol.

Each inventory report (`POST /v1/worker/profiled/inventory-v2`) of a docker-local
worker carries the header `aq-sandbox-template: sha256:<hex>`. That is the digest of
the template image the worker launches, as its sandbox daemon resolved it when the
worker started. The header is sent only when that image is present locally under
that digest. It travels beside the pinned `InventoryV2` document, the way
`aq-node-slots` travels beside `Register`, so the server can compare it with the
image its environment's definition names.

The same inventory report also says what the node's sandbox can take, as the
worker measured it when the slot started:

- Streaming workers report `aq-sandbox-copy-bound: 18446744073709551615`, the
  existing capacity field's representable maximum. This preserves compatibility
  with routers where an absent header means no sandbox executor. Older workers
  report their fixed copy ceiling. `max_workspace_bytes` remains accepted in
  existing host and driver configuration, including zero, but no longer limits
  workspace transfers. No configuration increase or migration is needed. Restart
  upgraded workers so their inventory reflects the streaming capacity. See [workspace transfers](workspace-transfers.md).
- `aq-task-postgres: 1` means the node can run a task PostgreSQL. That needs a
  `project_environments` build and a qualified sandbox daemon whose Podman user
  namespace (libpod `/info`, `host.idMappings.uidmap`) maps the runner (10001)
  and database (10002) accounts. Otherwise the worker sends `0`, for example on
  a single-UID daemon (`AQ_SANDBOX_SINGLE_UID=1`), whatever environment images
  the node holds.

Placement must not offer such a task to a node whose report rules it out. That
check belongs to the server's router. A server that predates these headers
ignores them.

The selected-worker update command uses `--controls-only`. It replaces the
existing receiver and restarts its timer without native-template comparison,
runtime replacement, enrollment, image preparation or sandbox validation. This
keeps remote diagnosis available when those checks are what failed. Bootstrap
errors are returned to the queued AQ diagnostic when its enrollment is usable;
control polling can also recover the enrolled slot list from a malformed service
configuration. Full installations still run all sandbox checks before success.

### Rootless bridge networking dependency

Fresh hosted installs require the Ubuntu `iptables` package. A rootless
container without networking can pass while the agent's bridge network fails
with `netavark: iptables: No such file or directory`.

For connected workers, the fixed sandbox check recognizes that exact startup
error and restores checksum-pinned AQ networking tools under the existing
AQ sandbox runtime. The package includes iptables, its private shared libraries
and extensions, package versions and copyright notices. It is built reproducibly
by `prepare-network-tools.py` on Ubuntu amd64 and verified on Ubuntu 26.

Repair changes only the AQ sandbox user service's PATH through its own drop-in.
It checks `KillMode=process` before restarting the API daemon, preserving the
container supervision boundary. It does not invoke sudo, install system packages
or change global firewall configuration. The iptables wrapper uses its private
libraries/extensions and an AQ-scoped lock file. Other diagnostic failures do not
trigger this repair. The complete sandbox probe is repeated after restoration.
