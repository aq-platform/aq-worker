# Managed checkpoint qualification for Worker PR 162

Run the harness from the Worker checkout containing these qualification files,
with an explicit Worker PR 162 candidate executable. The harness invokes that
binary's ordinary `check-native` and `run-native` commands. Inside the resulting
Docker-local attempt, a deterministic Claude-shaped program runs a red test,
records it over `AQ_CHANNEL`, fixes the test, records the green revision, and
calls the runner-installed Stop hook. The program also leaves one edit after
the second recording so stopped copy-back and capture have work to preserve.

## Host prerequisites

- Use a disposable Linux qualification host or VM with Bash, Python 3.11+, Git 2.29+,
  Docker CLI, a dedicated Docker-compatible sandbox daemon, and the candidate's
  compatible `aq-session-host`, tmux and aq-git programs. Use executables with the
  pins for the candidate's installed profile. The Docker-local template must be
  admitted by digest and include Bash, `/usr/bin/python3` and curl. The worker
  user needs access to the dedicated socket and the host must meet the
  profile's normal storage, cgroup and sandbox requirements.
- Provision a fresh local aq-server with its own PostgreSQL database, Graph
  workspace, central aq-git and source staging. Use the normal server
  qualification setup for a Claude Docker-local attempt with managed
  checkpoint/export/import and history-preserving publication enabled.
  Expose the worker listener only at a numeric loopback HTTP URL. The server
  and central aq-git must both be able to use the disposable paths below.
  If containerized, bind the bare repository at the **same absolute path**
  inside central aq-git, expose the dedicated central Unix socket under the
  qualification root, and give the participating services access as their
  configured UIDs. Give Compose its own project, networks and volumes with
  no external volume references. Set the Compose command below to the one
  for that qualification stack, with its full set of Compose files and
  its unique project name.
- Provision one fixture project, task and enrolled node on that server using
  the matching native qualification/profile setup. The offer must use the
  fixture repository ID, binding generation, base and retention handle shown
  below and must select Claude Docker-local with the agent channel required.
  Use the managed bundle path (omit `node_git` in the native config and
  disable direct workspace push in the server binding). Set the publication
  target to `refs/heads/main` of the generated bare remote. Publication must
  preserve commit IDs. If the qualification profile requires review, authorize
  the test result through the server's ordinary review/settlement flow while
  the harness waits for the ref to advance.
- Supply the usual pinned Claude Docker-local `native.json`, its adapter
  manifest, composite definition and inventory definition as owner-only
  files inside the qualification root. The harness writes a private
  `run-native.json` with fresh state/Git/host paths and the dedicated daemon
  socket, forces the attempt channel on, and sets the Claude executable to
  the seeded fixture program. Configure one native slot and leave build caches
  and extra host mounts out. Prepare the native profile with the candidate's
  matching server-side installation pins. Allow enough attempt time for two
  60-second channel requests and normal result capture.
- Use only credentials generated for this server and node. If the Claude
  material owner requires a lease, configure it with generated fixture
  material in the server's private credential store. The fixture program
  ignores that material and makes no provider calls. An existing fleet
  enrollment or a provider login file is unsuitable.

The normal service installation inputs are described in [Install the Worker
service](install-service.md). The existing isolated qualification flow shows
how to provision a central source binding and retain a base through aq-git's
public interface. This harness seeds its own repository and uses its own
credentials and pins. [E0 qualification setup](../implementation/E0-native-inputs.md)

## Run on the host

From the Worker checkout, create the disposable bare remote. Use a short
directory name for the attempt's Unix socket path.

```sh
umask 077
qual_root=$(mktemp -d /tmp/aq-mc.XXXXXX)
qual_worker=/absolute/path/to/candidate/aq-worker
qual_git=/absolute/path/to/compatible/aq-git
qual_harness=tools/qualification/qualify-managed-checkpoints.py
qual_compose=(docker compose -p "aq-mc-${qual_root##*.}" -f /absolute/path/to/fixture-compose.yaml)

python3 -B "$qual_harness" --root "$qual_root" prepare
```

Start the disposable central aq-git with its own state directory and the
qualification socket. Point the disposable server's source-retention config
at that socket and at the same central Git root. In the server vault's
`[source_retention]` section use `git_socket = "<qual_root>/c.sock"`,
`git_root = "<qual_root>/central"` and
`staging_root = "<qual_root>/source-staging"`, substituting the actual absolute
paths. This is the host-process invocation for aq-git. A containerized
server stack can start the equivalent service with those paths mounted in.

```sh
"$qual_git" --state-dir "$qual_root/central" --git-executable "$(command -v git)" \
  --listen "$qual_root/c.sock" serve >"$qual_root/central.log" 2>&1 &
qual_central_pid=$!
```

Once the socket is listening, register, sync and retain the base for the
project's source configuration.

```sh
python3 -B "$qual_harness" --root "$qual_root" seed-central --git-socket "$qual_root/c.sock"
```

Use the emitted `central-base.json` fields to configure the disposable
server project and the one ready task. With that server running, enroll only
against its worker listener. Use its one-time enrollment code at the prompt.
Save the matching native config at `$qual_root/native.json`. The command
below assumes the stack publishes its worker listener at `127.0.0.1:32849`.

```sh
"$qual_worker" --config "$qual_root/worker.toml" enroll \
  --server http://127.0.0.1:32849 --name managed-checkpoint-qualification
```

Use a dedicated sandbox daemon. For example, on a host that satisfies the
repository's rootless Podman prerequisites, use the existing sandbox daemon
helper with a separate prefix and runtime directory. Set `qual_template` to
the exact image reference from the native config, including its digest.

```sh
qual_podman_archive=/absolute/path/to/podman-linux-amd64.tar.gz
qual_template=registry.example/aq-template@sha256:YOUR_PIN
env AQ_SANDBOX_PREFIX="$qual_root/podman" XDG_RUNTIME_DIR="$qual_root/run" \
  scripts/sandbox-daemon/aq-sandbox-podman.sh install "$qual_podman_archive"
env AQ_SANDBOX_PREFIX="$qual_root/podman" XDG_RUNTIME_DIR="$qual_root/run" \
  scripts/sandbox-daemon/aq-sandbox-podman.sh serve >"$qual_root/sandbox.log" 2>&1 &
qual_sandbox_pid=$!
qual_socket="$qual_root/run/aq-sandbox/podman.sock"
```

Once the socket is listening, pull the template on that daemon and launch
the host check. Use a fresh root, one task and an empty sandbox daemon for each
run. The worker and aq-git binary paths are inputs from the host. Pass
`--worker-revision` (for example `$(git rev-parse HEAD)`) when qualifying a
named main revision, and run with `--publication-path managed` (the default
checkpoint/export/artifact-import path) as well as `--publication-path worktree`
(against a fresh `native.json` with `node_git` configured and direct publication
enabled on the disposable project).

```sh
docker --host "unix://$qual_socket" pull "$qual_template"
qual_evidence=$(mktemp /tmp/aq-mc-result.XXXXXX.json)
python3 -B "$qual_harness" --root "$qual_root" run \
  --worker "$qual_worker" --aq-git "$qual_git" \
  --worker-revision "$(git rev-parse HEAD)" \
  --publication-path managed \
  --worker-config "$qual_root/worker.toml" --native-config "$qual_root/native.json" \
  --sandbox-socket "$qual_socket" >"$qual_evidence"
qual_exit=$?
cat "$qual_evidence"
test "$qual_exit" -eq 0
```

## Evidence and cleanup

Each command emits one schema-versioned JSON object with an explicit
`execution_scope` (`live_host` for `run`, `central_seed` for `seed-central`,
`local_prepare` for `prepare`). A passing `run` has `status: "passed"` and
`stage: "complete"`. It includes `worker` (path, SHA-256 digest, version, and
revision), `aq_git` (path, SHA-256 digest, version), `host_prerequisites` (OS,
Python, Git, Docker server version, empty daemon check, template image ID,
socket and helper/tmux paths, `publication_path`), `node_id`, `attempt_id`,
`report_id`, both channel HTTP statuses and returned commit IDs, `unchanged_retry`,
`content_guard` (403 refusal), `reconcile_replay`, the path-specific source
receipts (`stopped_capture`, `export`, and `central_import` for `managed`;
`worktree_push` for `worktree`), `cleanup` (stopped worker/aq-git processes and
remaining sandbox containers/volumes), and `publication` (the fresh fetch,
ancestry checks, log, and red/green/tip command lines and stdout/stderr/exit
codes). Each checkpoint POST must return a 2xx status and a JSON `commit` with
the SHA-1 ID, either as hex text or as an `{"algorithm":"sha1","hex":"…"}`
object. The journal evidence ties the import receipt or worktree push to the
recorded result. The fetch uses only the published ref from the bare remote and
a newly initialized Git repository. A missing channel response, duplicate
unchanged-retry commit, missing content-guard refusal, incomplete retained
result, unchanged branch, rebased or squashed history, failed copy-back witness
or wrong test exit fails the command. A failure emits the stage reached,
cleanup status, and whatever verified evidence was available before the failure.
Worker and worker-side aq-git logs stay private inside the qualification root.

Retain the JSON result outside the disposable root. The harness stops the
worker and its aq-git process group, including on a failed qualification.
For the daemon launched above, stop it and reset only its private Podman
storage to remove any retained or interrupted attempt's containers and volumes.

```sh
kill -TERM "$qual_sandbox_pid"
wait "$qual_sandbox_pid"
env AQ_SANDBOX_PREFIX="$qual_root/podman" XDG_RUNTIME_DIR="$qual_root/run" \
  scripts/sandbox-daemon/aq-sandbox-podman.sh podman system reset --force
```

Stop the disposable server stack and remove its own volumes through the same
Compose project and files used to launch it.
Then stop the central aq-git host process if started above and delete the
qualification root and its private credentials, Git refs, state and logs.

```sh
"${qual_compose[@]}" down --volumes
kill -TERM "$qual_central_pid"
wait "$qual_central_pid"
test -f "$qual_root/fixture.json" && find "$qual_root" -depth -delete
```

## Local fixture checks

These hostless fixture checks are separate from `execution_scope: "live_host"`
host qualification. They exercise the agent with a local Unix HTTP test peer,
exercise both `managed` and `worktree` journal/publication verification with
real disposable Git repositories, and exercise unchanged-retry, content-guard,
and negative failure assertions. The optional binary adds a public `aq-git` base
setup check, and the ignored Rust test exercises internal `ManagedGit` snapshot,
interrupted-then-replayed `artifact.export`, central import, and publication.
Live Docker-local execution and `aq-server` result publication are covered only
by the host invocation above.

```sh
AQ_CHECKPOINT_TEST_GIT=/absolute/path/to/aq-git \
  python3 -B -m unittest discover -s tools/qualification/tests -p test_managed_checkpoints.py -v
```
