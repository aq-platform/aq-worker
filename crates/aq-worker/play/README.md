# Live Godot pilot

Status is experimental. Keep admission disabled until Windows custody, desktop
behavior, model vision and result delivery have been qualified on the exact node.
Project scripts execute with the Windows application's account privileges. The
container protects the coding harness. The game has access to the workstation.
Use only an approved project, a non-admin account and one dedicated slot.

## Agent commands

Inside the admitted sandbox, start at the game root in /aq/work. The installed
worker binary is supplied through the existing read-only checkpoint mount.

```sh
/opt/aq/bin/aq-worker play try
/opt/aq/bin/aq-worker play input '{"action":"ui_accept","ticks":3}'
/opt/aq/bin/aq-worker play events '{"since":0}'
/opt/aq/bin/aq-worker play logs '{"since":0}'
/opt/aq/bin/aq-worker play state
/opt/aq/bin/aq-worker play shot
/opt/aq/bin/aq-worker play clip '{"seconds":2,"fps":6,"action":"ui_right"}'
/opt/aq/bin/aq-worker play perf '{"frames":120}'
/opt/aq/bin/aq-worker play stop
```

Open the returned media paths with Codex view_image or Claude Read. The files
contain decoded PNG payloads received over the Unix socket. The sheet comes
first for a clip, followed by its ordered frames. The JSON contains tick and
elapsed millisecond metadata. No external URL, encoder or desktop capture is
involved. The clip is a short sequence of frames. At most 24 frames are
accepted. Optional action injection begins after the first frame.

An assertion failure prints the report and returns nonzero. Inspect it, change
source, then repeat play try. It syncs, restarts, and runs the fixed steps.
Override the steps for live debugging with a JSON object like this one.

```json
{"steps":[
  {"op":"input","action":"ui_accept"},
  {"op":"wait","ticks":10},
  {"op":"state"},
  {"op":"shot"}
]}
```

Use play scenario with a steps object to operate on the current run. Use
play verify to try the operator's steps early. Only the private driver can
request final validation. Separate sync, run, restart and status commands are
also available. Send the previous run and snapshot in the parameters to
reject stale targets. Avoid polling every frame. Read logs by byte cursor
and events by sequence. The probe retains 1024 events and returns at most
500 at once. Advance using the last returned sequence.

The staged autoload is named AQPlay. A participating game's root scene
implements aq_state() returning a small JSON dictionary and may call
get_node_or_null("/root/AQPlay").event(name, data) when that node exists.
See fixture/gate.gd for a runnable example. No source autoload is required.
Use a simple project rooted at the top level of its repository. Reserve
override.cfg and aq_play.gd for the supervisor. Only action input is
implemented. No shell, desktop keystrokes or arbitrary evaluation are exposed.

## Local qualification

Run from the worker worktree. Use a private Xvfb display. The Linux smoke
uses the installed Godot 4 binary, dummy audio, a private home and GL
compatibility rendering. The fixture is asset-free and skips the editor
import pass on Linux. This fixture switch cannot be selected by the AQ
agent protocol or by a workstation policy.

```sh
cargo build --locked -p aq-worker --bin aq-worker
python3 -B crates/aq-worker/play/test_broker.py
xvfb-run -a -s '-screen 0 800x600x24 -nolisten tcp' sh -ec '
  export AQ_PRIVATE_XVFB="$DISPLAY" LIBGL_ALWAYS_SOFTWARE=1 GALLIUM_DRIVER=llvmpipe
  python3 crates/aq-worker/play/smoke.py target/debug/aq-worker
'
```

Set PLAY_CONTAINER to an existing local image with /bin/sleep, cp, sed,
cat and a compatible glibc to run the client in a disposable network-disabled,
capability-dropped container as UID 65534. It uses a tmpfs workspace, a
read-only channel directory, a read-only binary and a read-only fixture.
It never pulls images. This test models copy-back explicitly and uses no
real AQ session. PLAY_NEGATIVE=1 corrupts the returned source and requires
the independent validator to refuse it. PLAY_CANCEL=1 cancels a running game
and checks for a matching stop receipt. PLAY_REPEAT=20 repeats the warm pass.
Smoke prints scratch paths. Review those artifacts before disposing of them.

Build the Windows helper locally with MinGW.

```sh
x86_64-w64-mingw32-gcc -Wall -Werror -municode -O2 crates/aq-worker/play/job.c -o target/aq-game-job.exe
```

For a supervised Windows smoke only, PLAY_WINDOWS_CONFIG points at a private
JSON file with stage, helper, helper_sha256, godot, godot_sha256 and godot_version.
Use absolute /mnt/c paths, lowercase SHA-256 hex and the exact engine
Engine.get_version_info().string. The stage is a dedicated existing directory.
Use a console-capable Godot executable. Invoke smoke.py with the built worker
as its first argument. This mode starts the real Windows editor import and game.
Run only in a session where focus and pointer behavior can be tested safely.

## Admission and delivery

The matching server change requires the execution profile to pin
aq-workstation-godot-live-v1@VERSION, one allowed node, no additional groups
and allow_enrolled_nodes false. Use a separate trusted project binding. Keep
the existing docker-local adapter, supported CLI and agent channel. The worker
checks the offered manifest before accepting and again when preparing launch.
The private 0600 file workstation.json in the slot's ClaudeDockerHostConfig.root
is supplied by the operator. It must contain the Windows smoke fields plus

- protocol equal to 1, node, boot and project UUID strings
- template exactly matching the offered Docker template digest
- environment equal to the full admitted artifact reference with id, version and digest
- profiles containing objects with harness, cli, adapter and model matching the
  selected harness name, CLI version, full adapter artifact reference and model ID
- qualified_until_ms as a Unix millisecond timestamp within the next 24 hours
- vision, desktop_safe and job_cleanup set true only after independent testing
- steps as a bounded array containing at least one state assertion and ending
  with a shot, for example the scenario in smoke.py
- optionally image_requirement matching a configured result.present requirement

These are operator attestations. The code does not independently observe
model vision, input focus or desktop ownership. Never copy a successful
qualification to a new boot or silently add another model. Require a
blind image challenge through both real harnesses. Verify Windows startup,
mouse capture, modal errors, child termination, loss of WSL and unrelated
owner apps in a supervised trial. Test auth, renewals and withdrawal of
workstation capability with the actual service. The service needs WSL
interop, /usr/bin/python3 with pidfd_open and /usr/bin/wslpath. The broker
and stage probe are embedded in the pinned worker. The Windows helper uses
a Job Object at process creation with no breakaway, private control input,
a six-second heartbeat deadline and an empty-job acknowledgement.

The application socket is play.sock beside aq.sock. It has no credentials.
One supervisor holds an exclusive file lock for the attempt. Files are
selected by a fixed denylist, not gitignore. This pilot supports at most
50,000 ordinary files and 512 MiB of project content, including untracked
inputs. Keep secrets out of the workspace. No symlinks or unresolved LFS
pointers. The client caches checksums by file metadata. Live results are
advisory. Clean validation independently rehashes the returned workspace
before and after running the fixed recipe. The private grant, run, source
snapshot, stop and media digests bind the verdict. When configured, the
last PNG must be accepted via the scoped AQ channel before success.
The normal AQ result claim, checkpoint and server publication still apply.

An active marker after a crash means stop proof is missing. Hold the
attempt for recovery. Do not reuse its test stage, delete evidence or kill
applications by name. The pilot revokes a lost worker's game and requires
a fresh attempt for further live testing. It has no orphan adoption or
automatic cleanup of retained Windows stages. Review disk use and handle
retention separately. GPU arbitration covers one slot and one shared stage
root. Do not enable parallel GPU slots or untrusted projects.

## Isolated qualification and limits

Separate Windows Godot trials used Codex and Claude Code. Both harnesses
read randomized visual markers from actual screenshots before and after
editing the gate fixture. Both inspected a contact sheet. State and events
also exposed the gameplay defect.

A separate scheduler-issued Claude Opus trial exercised one attempt from
offer and grant through the edit, rerun, independent validation, authenticated
image retrieval, retention and fresh checkout replay. See the matching
server change in `scripts/live-game-trial/README.md`. The pinned aq-git
left automatic PR delivery held. Explicit server commands published the
task branch and opened a PR on a disposable local forge for the same result.
The trial used a fixture task peer and a loopback test slot. Continuous Codex
delivery, production enrollment and external publication remain unverified.

Repeat qualification on each intended node. Measure large asset throughput,
renderer behavior and import cache invalidation with representative projects.
Rebuild and pin the helper for this protocol. Multiplayer, Blender and
ComfyUI have no live tool routes in this pilot.
