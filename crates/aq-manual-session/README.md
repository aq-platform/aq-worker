# aq-manual-session

Private workspace crate for interactive Claude/Codex sessions. It depends on no
worker crate, slot, enrollment, scheduler, or Docker backend. aq-worker uses the
same provider scripts, credential validation, Codex login synchronization,
paste-buffer dispatch, and disposable PTY implementation as this library.

An embedding host prepares its own container and source checkout. Install the
provider inputs under `/aq/in` (executable, model, effort, context, agent.sh;
Codex also needs codex-config and optionally its pinned runtime bundle), deliver
private material under `/aq/private/material`, and keep `/aq/home` private.
Use `provider::supervised_script` for agent.sh and, for Codex,
`provider::supervised_codex_config` for codex-config. Claude consumes and removes
the private token file; Codex installs auth.json in its private home. Manual
worker launches continue using the original recipes with their original options.

Construct `Tmux::local` inside the container, or `Tmux::container` to use a
Podman remote socket. Use one dedicated tmux socket per container. `Session::start`
launches the prepared agent script and tags the session with its instance UUID;
`adopt` requires both its name and UUID and pins subsequent operations to tmux's
session ID. Keep the UUID and socket identity durably with the host's session
record. Do not reuse an instance UUID or concurrently replace its tmux server.

`type_line` takes an operation UUID and an existing private host record directory.
It durably records uncertainty before clearing the old idle marker and sending
literal text via stdin/load-buffer/paste-buffer, bracketed when the CLI enabled
bracketed paste, followed by a distinct Enter key. Codex treats fast unbracketed
input as a paste burst and turns an Enter right after it into a newline.
It never retries an operation whose dispatch record already exists, even after
failure. The host serializes input and stop operations for each session.
`is_idle` reads `/aq/out/stop.json` (pass that path to start/adopt), accepting
Claude Stop/StopFailure and Codex agent-turn-complete payloads. Incomplete markers
and Codex thread-title notifications are not idle. Hooks replace the marker
atomically. Open-ended sessions use a simple turn marker hook rather than the
managed task handoff hook, which requires a final Changes conclusion.

`observe` returns a read-only terminal relay with a disposable PTY. Observation
uses tmux's read-only and ignore-size flags; it exposes only asynchronous reads.
The embedding host supplies its terminal transport and any required redaction.
Dropping the observer does not stop the agent. `stop` verifies the instance,
requires tmux to accept kill-session and then report that session absent, and
returns a typed StopProof. This is evidence of tmux session termination, not
proof of container termination or escaped process cleanup; container lifetime
and backend stop proof remain the embedding host's responsibility.

For Codex, obtain the initial login from the host's login store and keep
`LoginLease::of_session` metadata. Implement `LoginStore` for the host's lease and
compare-and-swap refresh routes, and call `LoginEndpoint::sync` periodically.
At stop, call sync with install=false before stopping the container, then remove
CODEX_AUTH from the retained filesystem. The same account/later refresh wins;
a superseding store version is atomically installed under Codex's auth.lock.
Read Claude token files with provider::read_claude_token and validate material
with provider::validate_material before delivery.

Build independently of aq-worker with:

```
CARGO_TARGET_DIR=/tmp/aq-target cargo build --locked --manifest-path crates/aq-manual-session/Cargo.toml
```

## aq-server vendoring handoff

P3 must vendor the immutable aq-worker revision produced from this P3a change
(task b71ee169-34cb-434f-a546-5967f2f1e30b), including this crate and Cargo.lock,
using its existing verified archive mechanism. Do not vendor the pre-extraction
base revision. This sandbox has no .git metadata and cannot commit or open a PR;
the runner/integrator must record the resulting commit SHA and archive digest
in the PR and aq-server's pin after retaining these source changes. No numeric
revision or archive digest is claimed here.
