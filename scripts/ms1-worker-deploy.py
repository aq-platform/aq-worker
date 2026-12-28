#!/usr/bin/env python3
"""Publish the newest main-branch worker to aq-ms1's install gateway and update every hosted machine.

  ms1-worker-deploy.py [--config FILE] apply [--image REF] [--retry-failed]
  ms1-worker-deploy.py [--config FILE] status
  ms1-worker-deploy.py [--config FILE] release MACHINE
  ms1-worker-deploy.py [--config FILE] reconcile

`apply` is safe to run from a timer. It follows `image` (the `:main` tag worker-image.yml
moves). For a revision it has not published yet it copies the worker and the session host
built with it out of the image, checks that the worker reports that revision, and republishes
the gateway's current bundle with both and with that revision's installer files
(prepare-worker-install.py --base-bundle from a `git archive` of the revision): the bundle and
installer land under `<gateway>/install/<sha256>`, and the bundle's native template pins that
session host. An image without a session host is not published: a worker started with another
build's session host fails every launch ("guardian exited before identity"). Before it
publishes, the builder makes the gateway serve the manifest and every blob of the template image
the bundle's native template names (it rewrites the image routes of `<gateway>/nginx.conf` and
reloads that nginx) and checks each with a GET through `gateway_url`; if they are not served,
nothing is published and no machine is told to update.

Then, one machine at a time, every machine with a live hosted receiver that does not run the
revision is drained (`aq worker drain`, only if it was taking work), waited on until no agent
and no hand-started session runs on it, sent `receiver_update_v1` with the new installer, and
checked: the receiver must report the new worker, and every node of the machine must report
the revision in a capability inventory received after the request. A provider-records image
also requires the receiver's checkpoint worker self-check on the pinned template. Admission is
then restored (`aq worker start`). A machine that never gets idle within drain_timeout_secs is restored and
tried again on the next run. A verified failed update (the receiver's completed job reports a
failure or another worker, or every node reports another version in a fresh inventory) is rolled
back with the previous installer; if that rollback is verified to fail too, the machine stays
drained and is held until `release MACHINE`.

Every receiver request is journaled in state.json before it is sent. When the server cannot be
read (a reset connection, an HTTP 5xx, an unparsable reply) or the job or inventory is still
pending, the outcome is unconfirmed: nothing is rolled back, the window keeps its drain, and every
later `apply` or `reconcile` inspects the same operation again (replaying the same operation ID
only when the receiver's job feed no longer has it). Each run reads at most UPDATE_READ_ATTEMPTS
unanswered observations in a row and at most update_timeout_secs per wait before it defers.

Each drain this tool makes is a rollout window, saved in state.json before the drain request:
machine, owner (this tool, revision, drain operation), deadline and confirmed generation. If
the server or this process is gone when the window must close, every later `apply` (and
`reconcile`) first lifts the expired window's drain, once, with the journaled start operation.
It does so only while the machine is still draining at the window's generation, no deployer
hold is set and no receiver update is in flight; otherwise it records and logs why.

The install manifest the server reads (the dashboard's install command) moves to the new
installer once a machine runs it, or at once when no hosted machine exists. Machines without a
receiver (operator-managed profiles) are listed and left alone.

Exit status: 0 done or nothing to do; 1 failed; 2 configuration error; 75 deferred or busy.
"""
import argparse
import contextlib
import fcntl
import http.client
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.request
import uuid
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

DEFAULT_CONFIG = Path.home() / ".config/agent-q/ms1-worker-deploy.toml"
REVISION = "org.opencontainers.image.revision"
PROVIDER_RECORDS = "io.aq-platform.worker.provider-records"
WORKER_PATH = "/usr/local/bin/aq-worker"
SESSION_HOST_PATH = "/usr/local/bin/aq-session-host"
BUSY_SESSIONS = ("pending", "preparing", "running", "stopping")
DEFERRED = 75
ADMISSION_ATTEMPTS = 3
UPDATE_READ_ATTEMPTS = 3
RESERVATION_DEFERRALS = 3
WINDOW_HISTORY = 20
FINISHED = ("completed", "superseded")


class Failure(Exception):
    pass


class Deferred(Exception):
    pass


class AdmissionChanged(Deferred):
    pass


class UpdateRejected(Failure):
    """A verified terminal failure of one receiver update; its journal entry is cleared."""


class UpdateUnsupported(UpdateRejected):
    """The selected receiver did not execute the installer; no rollback is needed."""


class Unavailable(Failure):
    """The server did not answer, or not readably: evidence of nothing either way."""


class Unconfirmed(Deferred):
    """A journaled receiver operation whose outcome is pending or unreadable; it stays journaled."""


@dataclass(frozen=True)
class Config:
    origin: str
    aq: str
    image: str
    gateway: Path
    gateway_url: str
    nginx: str
    manifest: Path
    source: Path
    state_dir: Path
    max_workspace_bytes: int | None
    git_command_timeout_ms: int | None
    drain_timeout_secs: int
    update_timeout_secs: int
    receiver_fresh_secs: int
    poll_secs: int
    bundles_keep: int
    command_timeout_secs: int
    reservation_machines: tuple[str, ...] = ()
    reservation_cooldown_secs: int = 1800

    @staticmethod
    def load(path):
        raw = tomllib.loads(Path(path).read_text())
        machines = raw.get("reservation_machines", [])
        if (not isinstance(machines, list) or any(not isinstance(mid, str) or not mid for mid in machines)
                or (machines and len(set(machines)) < 2)):
            raise ValueError("reservation_machines must name at least two equivalent hosted machines")
        cfg = Config(
            origin=raw["origin"], aq=raw.get("aq", "aq"), image=raw["image"],
            gateway=Path(raw["gateway"]), gateway_url=raw.get("gateway_url", "http://127.0.0.1:28443"),
            nginx=raw.get("nginx", "nginx"), manifest=Path(raw["manifest"]), source=Path(raw["source"]),
            state_dir=Path(raw["state_dir"]), max_workspace_bytes=raw.get("max_workspace_bytes"),
            git_command_timeout_ms=raw.get("git_command_timeout_ms"),
            drain_timeout_secs=raw.get("drain_timeout_secs", 1800),
            update_timeout_secs=raw.get("update_timeout_secs", 900),
            receiver_fresh_secs=raw.get("receiver_fresh_secs", 120),
            poll_secs=raw.get("poll_secs", 10),
            bundles_keep=raw.get("bundles_keep", 5),
            command_timeout_secs=raw.get("command_timeout_secs", 600),
            reservation_machines=tuple(machines),
            reservation_cooldown_secs=raw.get("reservation_cooldown_secs", 1800),
        )
        if cfg.bundles_keep < 2:
            raise ValueError("bundles_keep must be at least 2: the previous installer is the rollback")
        if machines and any(type(seconds) is not int or seconds <= 0 for seconds in
                            (cfg.drain_timeout_secs, cfg.poll_secs, cfg.reservation_cooldown_secs)):
            raise ValueError("drain timeout, polling interval and reservation cooldown must be positive")
        return cfg


def log(message):
    print(f"{datetime.now(timezone.utc):%Y-%m-%dT%H:%M:%SZ} {message}", flush=True)


def capacity(machine):
    """What each node of a machine was running when a rollout window closed."""
    return {n["node"]["id"]: {"health": n.get("health"), "allocation": n.get("allocation"),
                              "occupied": (n.get("slots") or {}).get("occupied"),
                              "agents": [a.get("id") for a in n.get("agents") or []]}
            for n in machine.get("nodes", [])}


def bundles_to_prune(published, keep, manifest):
    """Gateway files of publications older than the newest `keep`, unless the manifest names them."""
    kept = {v for entry in published[-keep:] for v in (entry["installer_sha256"], entry["bundle_sha256"])}
    kept |= {manifest.get("installer_sha256"), manifest.get("bundle_sha256")}
    files = []
    for entry in published[:-keep]:
        files += [f"{entry['installer_sha256']}.sh"] if entry["installer_sha256"] not in kept else []
        files += [f"{entry['bundle_sha256']}.tar.gz"] if entry["bundle_sha256"] not in kept else []
    return files


class Host:
    """Every side effect: docker, git, the bundle builder, the aq CLI and the server's HTTP API."""

    def __init__(self, cfg):
        self.cfg = cfg

    deadline = None

    @contextlib.contextmanager
    def until(self, deadline):
        previous, self.deadline = self.deadline, deadline
        try:
            yield
        finally:
            self.deadline = previous

    def time_left(self, maximum):
        if self.deadline is None:
            return maximum
        remaining = self.deadline - self.wall()
        if remaining <= 0:
            raise Deferred("reservation_expired")
        return min(maximum, remaining)

    @contextlib.contextmanager
    def http_budget(self):
        if self.deadline is None:
            yield
            return

        def expire(_signum, _frame):
            raise Deferred("reservation_expired")

        # The socket timeout bounds inactivity. Bound the whole read as well.
        remaining = self.time_left(self.cfg.drain_timeout_secs)
        previous = signal.signal(signal.SIGALRM, expire)
        signal.setitimer(signal.ITIMER_REAL, remaining)
        try:
            yield
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0)
            signal.signal(signal.SIGALRM, previous)

    def run(self, argv, **kw):
        done = subprocess.run(argv, capture_output=True, text=True,
                              timeout=self.time_left(self.cfg.command_timeout_secs), **kw)
        if done.returncode:
            raise Failure(f"{' '.join(map(str, argv[:3]))} exited {done.returncode}: {done.stderr.strip()[-400:]}")
        return done.stdout

    def pull(self, ref):
        self.run(["docker", "pull", "--quiet", ref])

    def image(self, ref):
        return json.loads(self.run(["docker", "image", "inspect", ref]))[0]

    def release_digest(self, ref):
        info = self.run(["docker", "buildx", "imagetools", "inspect", ref])
        found = re.search(r"^Digest:\s+(sha256:[0-9a-f]{64})\s*$", info, re.MULTILINE)
        if found is None:
            raise Failure(f"{ref}: registry did not report a manifest digest")
        return found[1]

    def extract_worker(self, image_id, dest):
        """Copies the worker to `dest` and the session host built with it beside it."""
        container = self.run(["docker", "create", image_id]).strip()
        try:
            self.run(["docker", "cp", f"{container}:{WORKER_PATH}", str(dest)])
            try:
                self.run(["docker", "cp", f"{container}:{SESSION_HOST_PATH}", str(session_host(dest))])
            except Failure as error:
                raise Failure(f"the image has no session host at {SESSION_HOST_PATH}, so its worker is not published "
                              f"({error})") from None
        finally:
            with contextlib.suppress(Failure):
                self.run(["docker", "rm", container])
        return self.run([str(dest), "--version"]).strip()

    def restage(self, revision, base, worker, manifest):
        """prepare-worker-install.py --base-bundle, as of `revision`, into the gateway."""
        with tempfile.TemporaryDirectory(dir=self.cfg.state_dir) as src:
            self.run(["git", "-C", str(self.cfg.source), "fetch", "--quiet", "origin"])
            archive = subprocess.run(["git", "-C", str(self.cfg.source), "archive", revision, "packaging", "scripts/sandbox-daemon"],
                                     capture_output=True, timeout=self.cfg.command_timeout_secs, check=True).stdout
            subprocess.run(["tar", "-x", "-C", src], input=archive, check=True, timeout=self.cfg.command_timeout_secs)
            argv = [sys.executable, "-I", f"{src}/packaging/service/prepare-worker-install.py", "--base-bundle", str(base),
                    "--worker", str(worker), "--session-host", str(session_host(worker)),
                    "--output", str(self.cfg.gateway), "--manifest", str(manifest),
                    "--gateway-url", self.cfg.gateway_url, "--nginx", self.cfg.nginx]
            if self.cfg.max_workspace_bytes is not None:
                argv += ["--max-workspace-bytes", str(self.cfg.max_workspace_bytes)]
            if self.cfg.git_command_timeout_ms is not None:
                argv += ["--git-command-timeout-ms", str(self.cfg.git_command_timeout_ms)]
            return json.loads(self.run(argv).splitlines()[-1])

    def http(self, path, body=None):
        request = urllib.request.Request(self.cfg.origin + path, data=None if body is None else json.dumps(body).encode(),
                                         headers={"Content-Type": "application/json", "X-AQ-Request": "1"})
        for attempt in range(3):
            try:
                with self.http_budget(), urllib.request.urlopen(request, timeout=self.time_left(30)) as response:
                    reply = json.loads(response.read(), strict=False)
                    self.time_left(30)
                    return reply
            except urllib.error.HTTPError as error:
                with error:
                    if body is not None or attempt == 2 or error.code not in (502, 503, 504):
                        with self.http_budget():
                            detail = error.read(300).decode(errors="replace")
                        kind = Unavailable if error.code >= 500 else Failure
                        raise kind(f"{path}: HTTP {error.code} {detail}") from None
                self.sleep(self.time_left(attempt + 1))
            except (urllib.error.URLError, OSError, http.client.HTTPException, ValueError) as error:
                # A reset connection, a truncated body or an unparsable reply proves nothing.
                raise Unavailable(f"{path}: {error}") from None

    def swarm(self):
        reply = self.http("/api/v1/swarm")
        return {**reply["data"], "server_time": reply["server_time"]}

    def diagnostics(self):
        return self.http("/api/worker-diagnostics")

    def sessions(self):
        return self.http("/api/manual-agents")["sessions"]

    def request_update(self, node, operation, installer):
        self.http(f"/api/worker-diagnostics/{node}",
                  {"operation_id": operation, "kind": "receiver_update_v1", "installer_sha256": installer})

    def admission(self, verb, machine, generation, operation):
        self.run([self.cfg.aq, "--local", "--origin", self.cfg.origin, "--json", "worker", verb, "--machine", machine,
                  "--expected-generation", str(generation), "--operation-id", operation, "--reason", "ms1-worker-deploy receiver update"])

    def operation(self, operation):
        reply = json.loads(self.run([self.cfg.aq, "--local", "--origin", self.cfg.origin,
                                     "--json", "operations", "show", operation]))
        envelope = reply.get("data", reply)
        if envelope.get("api_version") != "dashboard-actions-1":
            return envelope
        receipt = envelope.get("data")
        if not isinstance(receipt, dict) or receipt.get("operation_id") != operation:
            raise Failure("operation journal returned a mismatched or missing receipt")
        result = {**receipt, "status": receipt.get("disposition")}
        if result["status"] == "rejected":
            result["error"] = {"code": receipt.get("reason")}
        return result

    def write_manifest(self, content):
        staged = self.cfg.manifest.with_name(self.cfg.manifest.name + ".next")
        staged.write_text(json.dumps(content, indent=2) + "\n")
        staged.chmod(0o644)  # the server container reads it through a bind mount as its own user
        staged.replace(self.cfg.manifest)

    def read_manifest(self):
        return json.loads(self.cfg.manifest.read_text())

    def remove_gateway_file(self, name):
        (self.cfg.gateway / "install" / name).unlink(missing_ok=True)

    def sleep(self, seconds):
        time.sleep(seconds)

    def clock(self):
        return time.monotonic()

    def wall(self):
        """Survives a process restart, unlike clock(): rollout window deadlines use it."""
        return time.time()


def session_host(worker):
    """Where extract_worker puts the image's session host: beside the worker it was built with."""
    return Path(worker).with_name("aq-session-host")


def eventually(host, timeout, check, what):
    deadline = host.clock() + timeout
    while True:
        value = check()
        if value:
            return value
        if host.clock() >= deadline:
            raise Failure(f"{what} not reached within {timeout}s")
        host.sleep(host.cfg.poll_secs)


class Deployer:
    def __init__(self, cfg, host):
        self.cfg, self.host = cfg, host
        self.path = cfg.state_dir / "state.json"

    def load(self):
        if self.path.exists():
            return json.loads(self.path.read_text())
        return {"published": [], "failed": {}, "requests": {}, "held": {}, "drained": []}

    def save(self, state):
        staged = self.path.with_suffix(".next")
        staged.write_text(json.dumps(state, indent=2) + "\n")
        staged.replace(self.path)

    # ------------------------------------------------------------ publish

    def publish(self, state, revision, info):
        for entry in state["published"]:
            if entry["revision"] == revision:
                return entry
        previous = self.host.read_manifest()
        base = self.cfg.gateway / "install" / f"{previous['bundle_sha256']}.tar.gz"
        with tempfile.TemporaryDirectory(dir=self.cfg.state_dir) as work:
            worker = Path(work) / "aq-worker"
            version = self.host.extract_worker(info["Id"], worker)
            if not version.endswith("+" + revision):
                raise Failure(f"the image's worker reports {version!r}, not revision {revision}")
            published = self.host.restage(revision, base, worker, Path(work) / "install-manifest.json")
        if published.get("worker_revision") != revision:
            raise Failure(f"the published bundle names worker revision {published.get('worker_revision')}")
        entry = {**published, "revision": revision, "previous": previous}
        entry["qualified_image"] = {"id": info["Id"], "digests": info.get("RepoDigests") or [],
                                    "worker_version": version}
        if (info["Config"].get("Labels") or {}).get(PROVIDER_RECORDS) == "true":
            entry["qualified_image"]["provider_records"] = True
        state["published"].append(entry)
        self.save(state)
        log(f"published installer {entry['installer_sha256'][:12]} for {revision[:12]} (base bundle {previous['bundle_sha256'][:12]})")
        return entry

    def prune(self, state):
        for name in bundles_to_prune(state["published"], self.cfg.bundles_keep, self.host.read_manifest()):
            self.host.remove_gateway_file(name)
        state["published"] = state["published"][-self.cfg.bundles_keep:]
        self.save(state)

    # ------------------------------------------------------------ machines

    def hosted_machines(self):
        """(machine, receiver node) for every machine with a live receiver; the rest are listed."""
        fresh = self.fresh_receivers(self.host.diagnostics())
        hosted = []
        for machine in self.host.swarm()["machines"]:
            nodes = [n["node"]["id"] for n in machine["nodes"]]
            receivers = [n for n in nodes if n in fresh]
            if receivers:
                hosted.append((machine, receivers[0]))
            elif machine.get("state") == "online":
                log(f"{machine['id']}: no installer-capable hosted receiver; left to its enrolled service operator")
        return hosted

    def fresh_receivers(self, diagnostics):
        return {r["node_id"] for r in diagnostics["receivers"]
                if isinstance(r.get("features"), list) and "receiver_update_v1" in r["features"]
                if 0 <= diagnostics["server_time_ms"] - r["seen_at_ms"] <= self.cfg.receiver_fresh_secs * 1000}

    def machine(self, machine_id):
        swarm = self.host.swarm()
        found = next((m for m in swarm["machines"] if m["id"] == machine_id), None)
        if found is None:
            raise Failure(f"machine {machine_id} is gone from the swarm")
        return found, swarm["server_time"]

    @staticmethod
    def runs(machine, version_suffix):
        return all((n.get("worker_version") or "").endswith(version_suffix) for n in machine["nodes"])

    @staticmethod
    def timestamp(value):
        try:
            parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
            if parsed.utcoffset() is not None:
                return parsed
        except (TypeError, ValueError, AttributeError):
            pass
        return None

    def fresh(self, observed_at, server_time):
        observed, now = self.timestamp(observed_at), self.timestamp(server_time)
        if observed is None or now is None:
            return False
        return 0 <= (now - observed).total_seconds() <= self.cfg.receiver_fresh_secs

    def allocations(self, node, server_time):
        allocation = node.get("allocation")
        if (isinstance(allocation, dict) and type(allocation.get("schema_version")) is int
                and allocation["schema_version"] == 1 and self.fresh(allocation.get("observed_at"), server_time)
                and all(type(allocation.get(k)) is int and allocation[k] >= 0
                        for k in ("compute_claims", "manual_sessions"))):
            return allocation["compute_claims"] + allocation["manual_sessions"]
        return None

    def unallocated(self, node, server_time, authoritative=False):
        """Allocation is server authority; occupied is a union, never subtract holds.

        Older servers retain the conservative occupied check. A present but
        incomplete or stale allocation object is not evidence of idleness.
        """
        if not authoritative and "allocation" not in node:
            occupied = (node.get("slots") or {}).get("occupied")
            return type(occupied) is int and occupied == 0
        return self.allocations(node, server_time) == 0

    def idle(self, machine_id, control=None):
        machine, server_time = self.machine(machine_id)
        return self.machine_idle(machine, server_time, control)

    def machine_idle(self, machine, server_time, control=None, authoritative=False, observed_after=None, sessions=None):
        if control is not None and not self.same_control(machine.get("control"), control):
            raise AdmissionChanged(f"{machine['id']}: admission_generation_changed; operator control preserved")
        nodes = {n["node"]["id"] for n in machine["nodes"]}
        if not nodes or any(n.get("health") != "online" or n.get("agents")
                            or not self.unallocated(n, server_time, authoritative) for n in machine["nodes"]):
            return False
        if observed_after is not None and any(self.timestamp(n["allocation"]["observed_at"]) < observed_after
                                              for n in machine["nodes"]):
            return False
        if sessions is None:
            sessions = self.host.sessions()
        return not any(s.get("node_id") in nodes and s.get("status") in BUSY_SESSIONS for s in sessions)

    def receiver_update(self, state, machine_id, node, installer, version_suffix, before_request=None, deadline=None):
        """Request one receiver update (once per journaled operation) and verify its outcome.

        Returns when the receiver's completed job names this node and installer and reports the
        expected worker, and every node of the machine reports that version in a capability
        inventory observed after the request. UpdateRejected is a verified terminal failure and
        clears the journal entry. Unconfirmed keeps it: the next run inspects the same operation.
        """
        key = f"{node}/{installer}"
        journaled = state["requests"].get(key)
        operation = journaled or str(uuid.uuid4())
        observations = state.setdefault("update_observations", {})
        try:
            with self.host.until(deadline):
                requested_at = observations.get(key) or self.machine(machine_id)[1]
                job = self.receiver_job(operation)
        except Failure as error:
            if journaled:
                raise Unconfirmed(f"{machine_id}: receiver_update_unconfirmed ({operation}: {error})") from None
            raise Deferred(f"{machine_id}: receiver evidence unavailable before the update request ({error})") from None
        rollout = state.get("deployments", {}).get(machine_id)
        if job is None:
            # Never sent, or the job feed lost it: send (again) under the same operation ID.
            before_request = before_request or contextlib.nullcontext
            with before_request() as observed_at:
                requested_at = observations.get(key) or observed_at or requested_at
                state["requests"][key] = operation
                observations[key] = requested_at
                if rollout is not None and operation not in rollout["updates"]:
                    rollout["updates"].append(operation)
                self.save(state)
                self.host.time_left(self.cfg.update_timeout_secs)
                try:
                    self.host.request_update(node, operation, installer)
                except Unavailable as error:
                    # Lost before or after the receiver accepted it: only a later read can tell.
                    raise Unconfirmed(f"{machine_id}: receiver_update_unconfirmed ({operation}: {error})") from None
                except Failure as error:
                    if journaled:
                        raise Unconfirmed(f"{machine_id}: receiver_update_replay_refused ({operation}: {error})") from None
                    self.forget_request(state, key)
                    raise UpdateRejected(f"receiver update on {node} refused: {error}") from None

        def completed():
            found = self.receiver_job(operation)
            return found if found is not None and found.get("status") == "completed" else None
        found = self.observe(machine_id, operation, completed, f"receiver job {operation}")
        result = found.get("result") or {}
        details = result.get("details") or {}
        worker = details.get("worker") or {}
        # Legacy diagnostic-only receivers completed these jobs without an
        # installer digest. Recognize only their exact terminal refusal, tied to
        # the requested node and job kind. Wrong-node/digest evidence stays pending.
        if (found.get("node_id") == node and found.get("kind") == "receiver_update_v1"
                and found.get("installer_sha256", installer) == installer
                and details.get("installer_sha256") in (None, installer)
                and result.get("ok") is False and result.get("phase") == "receiver"
                and result.get("error") == "This receiver does not support the requested check."):
            if rollout is not None:
                rollout["update_unsupported"] = True
                rollout["update_error"] = "receiver_update_unsupported; update belongs to the enrolled service operator"
            self.forget_request(state, key)
            raise UpdateUnsupported(f"{machine_id}: receiver_update_unsupported; update belongs to the enrolled service operator")
        if found.get("node_id") != node or details.get("installer_sha256") != installer:
            raise Unconfirmed(f"{machine_id}: receiver_update_identity_mismatch ({operation} reports node "
                              f"{found.get('node_id')} installer {details.get('installer_sha256')}; expected {node} {installer})")
        if not result.get("ok") or "error" in worker or not str(worker.get("version", "")).endswith(version_suffix):
            self.forget_request(state, key)
            raise UpdateRejected(f"receiver update on {node} reported {json.dumps(result)[:400]}")
        target = rollout is not None and installer == rollout["entry"]["installer_sha256"]
        if target and rollout["entry"].get("qualified_image", {}).get("provider_records"):
            image = worker.get("image")
            if (worker.get("sandbox_checkpoint_worker") != "passed"
                    or not isinstance(image, str) or not re.fullmatch(r"[^@]+@sha256:[0-9a-f]{64}", image)):
                self.forget_request(state, key)
                raise UpdateRejected(f"receiver update on {node} lacks a passing sandbox checkpoint worker self-check")
            rollout["sandbox_checkpoint_worker"] = {"status": "passed", "image": image}

        requested = self.timestamp(requested_at)
        seen = {}

        def fresh():
            seen.clear()
            machine, _ = self.machine(machine_id)
            seen["nodes"] = machine["nodes"]
            return requested is not None and bool(machine["nodes"]) and all(
                n.get("health") == "online" and (n.get("worker_version") or "").endswith(version_suffix)
                and self.observed_after(n, requested) for n in machine["nodes"])
        try:
            self.observe(machine_id, operation, fresh, f"fresh inventory from {machine_id}")
        except Unconfirmed:
            nodes = seen.get("nodes")
            if (requested is not None and nodes and all(n.get("health") == "online" and self.observed_after(n, requested)
                                                         for n in nodes)):
                self.forget_request(state, key)
                reported = sorted({str(n.get("worker_version")) for n in nodes})
                raise UpdateRejected(f"every node of {machine_id} reports {reported} in a fresh inventory after {operation}") from None
            raise
        if target:
            rollout["updated"] = True
        self.forget_request(state, key)

    def receiver_job(self, operation):
        return next((j for j in self.host.diagnostics()["jobs"] if j.get("id") == operation), None)

    def observed_after(self, node, requested):
        observed = self.timestamp(node.get("capability_observed_at"))
        return observed is not None and observed > requested

    def forget_request(self, state, key):
        state["requests"].pop(key, None)
        state.setdefault("update_observations", {}).pop(key, None)
        self.save(state)

    def observe(self, machine_id, operation, check, what):
        """Poll check() for up to update_timeout_secs; an unanswered read is retried at most
        UPDATE_READ_ATTEMPTS times in a row. Neither limit is evidence of failure."""
        failures = 0

        def attempt():
            nonlocal failures
            try:
                value = check()
            except (Failure, subprocess.SubprocessError, KeyError, TypeError, ValueError) as error:
                failures += 1
                if failures >= UPDATE_READ_ATTEMPTS:
                    raise Unconfirmed(f"{machine_id}: receiver_update_unconfirmed ({operation}: {what} "
                                      f"unreadable {failures} times: {error})") from None
                return None
            failures = 0
            return value
        try:
            return eventually(self.host, self.cfg.update_timeout_secs, attempt, what)
        except Unconfirmed:
            raise
        except Failure as error:
            raise Unconfirmed(f"{machine_id}: receiver_update_pending ({operation}: {error})") from None

    @staticmethod
    def same_control(left, right):
        return left is not None and all(str(left.get(k)) == str(right.get(k)) for k in ("desired", "generation"))

    def admission(self, state, mid, rollout, verb, control, before_send=None):
        """Only a journaled rejected/busy permits a new identity at the same fence."""
        attempts = rollout.setdefault(verb, [])
        limit = len(attempts) + ADMISSION_ATTEMPTS
        target = {"desired": "draining" if verb == "drain" else "running",
                  "generation": str(int(control["generation"]) + 1)}
        while True:
            if not attempts or attempts[-1].get("status") == "busy":
                current, _ = self.machine(mid)
                rollout["final_machine"] = current
                rollout["final_control"] = current["control"]
                self.save(state)
                if not self.same_control(current["control"], control):
                    raise AdmissionChanged(f"{mid}: admission_generation_changed; operator control preserved")
                if len(attempts) >= limit:
                    rollout["status"] = "admission_busy_exhausted"
                    self.save(state)
                    raise Deferred(f"{mid}: admission_busy_exhausted ({verb})")
                if before_send is not None:
                    before_send()
                attempt = {"operation_id": str(uuid.uuid4()), "expected_control": control, "status": "pending"}
                attempts.append(attempt)
                self.save(state)  # an interrupted request is inspected, never blindly replaced
                try:
                    self.host.admission(verb, mid, control["generation"], attempt["operation_id"])
                except (Failure, subprocess.SubprocessError):
                    pass  # a lost reply and operation_unconfirmed have the same recovery path
            attempt = attempts[-1]
            try:
                receipt = self.host.operation(attempt["operation_id"])
            except (Failure, subprocess.SubprocessError, ValueError):
                raise Deferred(f"{mid}: admission_receipt_unavailable ({attempt['operation_id']})") from None
            if not isinstance(receipt, dict):
                raise Deferred(f"{mid}: admission_receipt_unavailable ({attempt['operation_id']})")
            attempt["receipt"] = receipt
            status = receipt.get("status")
            if status == "rejected" and (receipt.get("error") or {}).get("code") == "busy":
                attempt["status"] = "busy"
                self.save(state)
                self.host.sleep(self.host.time_left(self.cfg.poll_secs))
                continue
            if status == "confirmed":
                current, observed_at = self.machine(mid)
                rollout["final_control"] = current["control"]
                rollout["final_machine"] = current
                rollout["final_observed_at"] = observed_at
                if not self.same_control(current["control"], target):
                    self.save(state)
                    raise AdmissionChanged(f"{mid}: admission_generation_changed; operator control preserved")
                attempt["status"] = "confirmed"
                self.save(state)
                return target
            attempt["status"] = status or "pending"
            self.save(state)
            if verb == "start" and status == "rejected":
                current, _ = self.machine(mid)
                if not self.same_control(current["control"], control):
                    rollout["final_machine"], rollout["final_control"] = current, current["control"]
                    self.save(state)
                    raise AdmissionChanged(f"{mid}: admission_generation_changed; operator control preserved")
            raise Deferred(f"{mid}: admission_{status or 'pending'} ({attempt['operation_id']})")

    @staticmethod
    def new_rollout(machine, node, entry):
        return {"revision": entry["revision"], "entry": entry, "node": node,
                "before": next(n["worker_version"] for n in machine["nodes"] if n["node"]["id"] == node),
                "initial_control": dict(machine["control"]), "status": "updating", "updates": []}

    def update_machine(self, state, machine, node, entry):
        mid = machine["id"]
        rollouts = state.setdefault("deployments", {})
        rollout = rollouts.get(mid)
        if rollout is None or rollout.get("status") in FINISHED:
            rollout = self.new_rollout(machine, node, entry)
            rollouts[mid] = rollout
            self.save(state)
        if rollout.get("phase") == "restoring":
            try:
                self.restore_admission(state, mid)
            except Failure as cleanup:
                raise Deferred(f"{mid}: window_release_pending ({cleanup})") from None
            return
        entry, node = rollout["entry"], rollout["node"]
        control = rollout["initial_control"]
        drained = control["desired"] == "running"
        if control["desired"] not in ("running", "draining"):
            raise Deferred(f"{mid}: operator admission {control['desired']}; left alone")
        wait = self.cfg.drain_timeout_secs
        if drained:
            window = self.request_window(state, mid, rollout)
            control = self.admission(state, mid, rollout, "drain", control)
            self.confirm_window(state, rollout, control)
            state["drained"] = sorted({*state.get("drained", []), mid})
            self.save(state)
            wait = max(0, window["deadline"] - self.host.wall())
        try:
            try:
                eventually(self.host, wait, lambda: self.idle(mid, control), f"{mid} idle")
            except Failure:
                raise Deferred(f"{mid}: still running work after {self.cfg.drain_timeout_secs}s; trying again next run") from None
            if node not in self.fresh_receivers(self.host.diagnostics()):
                raise Deferred(f"{mid}: receiver is no longer fresh; trying again next run")
            if drained and not rollout["updates"] and self.host.wall() >= window["deadline"]:
                raise Deferred(f"{mid}: rollout window expired before installation")
            self.install(state, mid, rollout)
            if rollout.get("update_unsupported"):
                log(f"{mid}: {rollout['update_error']}")
            elif rollout.get("update_error"):
                raise Failure(f"{mid}: {self.update_failure(rollout)}")
            else:
                log(f"{mid}: runs {entry['revision'][:12]} with a fresh inventory")
        finally:
            failing = sys.exc_info()[1]
            if drained and mid not in state["held"] and (failing is None or isinstance(failing, (Failure, Deferred))):
                rollout["phase"] = "restoring"
                rollout["status"] = "restoring"
                self.save(state)
                if isinstance(failing, Unconfirmed):
                    # Just observed: keep the drain; the next apply or reconcile settles it.
                    reason = window["reason"] = f"receiver_update_in_flight ({str(failing).removeprefix(f'{mid}: ')})"
                    self.note(window, "kept", reason)
                    self.save(state)
                    log(f"{mid}: rollout window kept: {reason}")
                else:
                    reason = self.reconcile_window(state, mid, rollout, window)
                if failing is None:
                    if reason is not None:
                        raise Deferred(f"{mid}: window_release_pending ({reason})")
                    if window["status"] == "superseded":
                        raise Deferred(f"{mid}: {window['reason']}")
        if not drained:
            rollout["status"] = "completed"
            rollout["final_machine"] = self.machine(mid)[0]
            rollout["final_control"] = rollout["final_machine"]["control"]
            self.save(state)

    @staticmethod
    def update_failure(rollout):
        if rollout.get("update_unsupported"):
            return rollout["update_error"]
        return f"update failed and was rolled back: {rollout['update_error']}"

    def install(self, state, mid, rollout, ready=None):
        """Drive this rollout's receiver operations to a verified outcome.

        The target installer first; only after its verified failure the previous installer.
        Each step resumes its journaled operation, so a restart never sends a second update or
        rollback for an outcome that is merely unknown (Unconfirmed propagates).
        """
        entry, node = rollout["entry"], rollout["node"]
        if not rollout.get("updated") and not rollout.get("update_error"):
            try:
                self.receiver_update(state, mid, node, entry["installer_sha256"], "+" + entry["revision"], ready)
            except UpdateRejected as error:
                rollout["update_error"] = str(error)
            except Unconfirmed as pending:
                rollout["pending"] = str(pending)
                self.save(state)
                raise
            else:
                rollout["updated"] = True
            rollout.pop("pending", None)
            self.save(state)
        if rollout.get("update_error") and not rollout.get("rolled_back") and not rollout.get("update_unsupported"):
            log(f"{mid}: update failed ({rollout['update_error']}); rolling back to {rollout['before']}")
            try:
                self.receiver_update(state, mid, node, entry["previous"]["installer_sha256"], rollout["before"], ready)
            except UpdateRejected as rollback:
                state["held"][mid] = (f"update to {entry['revision']} failed ({rollout['update_error']}); "
                                      f"rollback failed ({rollback})")
                self.save(state)
                raise Failure(f"{mid}: {state['held'][mid]}; left drained") from None
            except Unconfirmed as pending:
                rollout["pending"] = str(pending)
                self.save(state)
                raise
            rollout["rolled_back"] = True
            rollout.pop("pending", None)
            self.save(state)

    def restore_admission(self, state, mid):
        rollout = state.get("deployments", {}).get(mid)
        if rollout is None:
            # Old state has no operation/fence proving ownership. Never reopen on that evidence.
            raise Deferred(f"{mid}: admission_ownership_unknown; operator review required")
        initial = rollout["initial_control"]
        control = {"desired": "draining", "generation": str(int(initial["generation"]) + 1)}
        window = rollout.get("window")
        if window is not None:
            drain = (rollout.get("drain") or [{}])[-1]
            owner = {"controller": "ms1-worker-deploy", "revision": rollout["revision"],
                     "drain_operation_id": drain.get("operation_id")}
            if (window.get("status") != "open" or window.get("machine") != mid
                    or window.get("owner") != owner or not owner["drain_operation_id"]
                    or window.get("generation") != control["generation"]
                    or drain.get("expected_control") != initial
                    or (drain.get("receipt") or {}).get("status") != "confirmed"):
                raise Deferred(f"{mid}: admission_ownership_unknown (missing or mismatched window drain receipt)")
            control["generation"] = window["generation"]
        self.admission(state, mid, rollout, "start", control)
        state["drained"] = [m for m in state.get("drained", []) if m != mid]
        rollout["status"] = "completed"
        if window is not None:
            window["status"] = "released"
            window["reason"] = None
            window["released"] = {"at": self.stamp(), "control": rollout["final_control"],
                                  "capacity": capacity(rollout["final_machine"])}
            self.note(window, "released", "start confirmed at the window's generation")
        self.save(state)

    # ---------------------------------------------------------- busy reservations

    def active_reservation(self, state):
        return next(((mid, rollout) for mid, rollout in state.get("deployments", {}).items()
                     if rollout.get("window", {}).get("kind") == "reservation"
                     and rollout["status"] not in FINISHED), None)

    def reservation_candidate(self, state, entry, ref, deferred):
        if (len(self.cfg.reservation_machines) < 2 or not deferred
                or self.host.wall() < state.get("reservation_cooldown_until", 0)
                or any(r["status"] not in FINISHED for r in state.get("deployments", {}).values())
                or state.get("drained")):
            return None
        qualified = entry.get("qualified_image") or {}
        suffix = "+" + entry["revision"]
        if (not qualified.get("id") or entry.get("worker_revision") != entry["revision"]
                or not (qualified.get("worker_version") or "").endswith(suffix)):
            return None
        previous_counts = state.get("reservation_deferrals", {})
        counts = {}
        swarm = self.host.swarm()
        diagnostics = self.host.diagnostics()
        receivers = self.fresh_receivers(diagnostics)
        blocking = {j["node_id"] for j in diagnostics["jobs"] if j["status"] in ("queued", "running")}
        ready = []
        server_time = swarm["server_time"]
        spare_machines = {m["id"] for m in swarm["machines"] if m["id"] not in state["held"]
                          and self.spare_capacity(m, server_time, idle=True)}
        for machine in swarm["machines"]:
            mid = machine["id"]
            control = machine.get("control") or {}
            if mid not in deferred or mid in state["held"] or self.runs(machine, suffix) or not control.get("generation"):
                continue
            nodes = {n["node"]["id"] for n in machine["nodes"]}
            if nodes & blocking or not (nodes & receivers) or not self.busy_candidate(machine, server_time, control["generation"]):
                continue
            previous = previous_counts.get(mid, {})
            streak = {"revision": entry["revision"], "generation": control["generation"]}
            count = previous["count"] if all(previous.get(k) == v for k, v in streak.items()) else 0
            counts[mid] = {**streak, "count": min(count + 1, RESERVATION_DEFERRALS)}
            spares = spare_machines - {mid}
            if counts[mid]["count"] == RESERVATION_DEFERRALS and spares:
                ready.append((machine, min(nodes & receivers), min(spares)))
        state["reservation_deferrals"] = counts
        self.save(state)
        if not ready:
            return None
        machine, receiver, spare = min(ready, key=lambda choice: choice[0]["id"])
        digest = self.target_digest(ref)
        if digest not in {d.rpartition("@")[2] for d in qualified.get("digests") or []}:
            raise Deferred(f"{machine['id']}: release target no longer matches the qualified installer")
        return machine, receiver, spare, digest

    def busy_candidate(self, machine, server_time, generation):
        nodes = machine["nodes"]
        allocations = [self.allocations(n, server_time) for n in nodes]
        return (machine["id"] in self.cfg.reservation_machines
                and self.same_control(machine.get("control"), {"desired": "running", "generation": generation})
                and all(n.get("health") == "online" for n in nodes) and None not in allocations and any(allocations))

    def spare_capacity(self, machine, server_time, idle):
        if (machine["id"] not in self.cfg.reservation_machines or machine.get("state") != "online"
                or (machine.get("control") or {}).get("desired") != "running"):
            return False
        for node in machine["nodes"]:
            slots = node.get("slots") or {}
            capacity = slots.get("idle" if idle else "total")
            if (node.get("health") == "online" and not node.get("holding")
                    and type(capacity) is int and capacity > 0
                    and (slots.get("availability") or {}).get("state") == "fresh"
                    and self.fresh(node.get("capability_observed_at"), server_time)
                    and self.allocations(node, server_time) is not None):
                return True
        return False

    def target_digest(self, ref):
        if re.fullmatch(r"[^@]+@sha256:[0-9a-f]{64}", ref):
            return ref.rpartition("@")[2]
        return self.host.release_digest(ref)

    def open_reservation(self, state, candidate, entry, ref):
        machine, node, spare, digest = candidate
        mid = machine["id"]
        opened_at = self.host.wall()
        rollout = self.new_rollout(machine, node, entry)
        rollout["window"] = {
            "kind": "reservation", "machine": mid, "status": "requested", "spare": spare,
            "ref": ref, "digest": digest, "deadline": opened_at + self.cfg.drain_timeout_secs,
            "opened_at": datetime.fromtimestamp(opened_at, timezone.utc).isoformat(),
            "generation": str(int(machine["control"]["generation"]) + 1),
            "owner": {"controller": "ms1-worker-deploy", "revision": entry["revision"], "drain_operation_id": None},
        }
        state.setdefault("deployments", {})[mid] = rollout
        state["reservation_deferrals"].pop(mid, None)
        self.save(state)
        return mid, rollout

    def reservation_snapshot(self, mid, rollout, ref, acquiring=False):
        window = rollout["window"]
        self.host.time_left(self.cfg.drain_timeout_secs)
        if ref != window["ref"] or self.target_digest(ref) != window["digest"]:
            raise Deferred(f"{mid}: reservation release superseded")
        diagnostics = self.host.diagnostics()
        if rollout["node"] not in self.fresh_receivers(diagnostics):
            raise Deferred(f"{mid}: reservation receiver no longer fresh")
        swarm = self.host.swarm()
        machines = {m["id"]: m for m in swarm["machines"]}
        server_time = swarm["server_time"]
        self.host.time_left(self.cfg.drain_timeout_secs)
        mid_machine, spare = machines.get(mid), machines.get(window["spare"])
        if mid_machine is None or spare is None or not self.spare_capacity(spare, server_time, idle=acquiring):
            raise Deferred(f"{mid}: reservation spare capacity unavailable")
        nodes = {n["node"]["id"] for n in mid_machine["nodes"]}
        if rollout["node"] not in nodes or any(j["node_id"] in nodes and j["status"] in ("queued", "running")
                                              for j in diagnostics["jobs"]):
            raise Deferred(f"{mid}: reservation receiver has conflicting work")
        return mid_machine, server_time

    def reserved_install(self, state, mid, rollout, ref, job):
        window = rollout["window"]
        initial = rollout["initial_control"]
        owned = {"desired": "draining", "generation": window["generation"]}

        def acquire():
            machine, now = self.reservation_snapshot(mid, rollout, ref, acquiring=True)
            if not self.busy_candidate(machine, now, initial["generation"]):
                raise Deferred(f"{mid}: reservation preflight changed")

        @contextlib.contextmanager
        def ready():
            with self.host.until(window["deadline"]):
                confirmed_at = self.timestamp(window.get("confirmed_at"))
                if confirmed_at is None:
                    raise Deferred(f"{mid}: reservation drain observation unavailable")
                while True:
                    sessions = self.host.sessions()
                    machine, now = self.reservation_snapshot(mid, rollout, ref)
                    if self.machine_idle(machine, now, owned, authoritative=True, observed_after=confirmed_at,
                                         sessions=sessions):
                        self.host.time_left(self.cfg.drain_timeout_secs)
                        yield now
                        return
                    self.host.sleep(self.host.time_left(self.cfg.poll_secs))

        if window["status"] == "requested":
            with self.host.until(window["deadline"]):
                self.admission(state, mid, rollout, "drain", initial, before_send=acquire)
            window["status"] = "open"
            window["owner"]["drain_operation_id"] = rollout["drain"][-1]["operation_id"]
            window["confirmed_at"] = rollout["final_observed_at"]
            state["drained"] = sorted({*state.get("drained", []), mid})
            self.save(state)
            log(f"{mid}: reserved worker update window at generation {window['generation']}; {window['spare']} stays online")
        entry, node = rollout["entry"], rollout["node"]
        if not rollout.get("updated"):
            self.receiver_update(state, mid, node, entry["installer_sha256"], "+" + rollout["revision"],
                                 ready, deadline=None if job else window["deadline"])
        log(f"{mid}: runs {rollout['revision'][:12]} with a fresh inventory")

    def close_reservation(self, state, mid, rollout, reason):
        window = rollout["window"]
        if rollout.get("phase") != "restoring":
            rollout["phase"] = "restoring"
            window["reason"] = reason
            self.save(state)
        if mid in state["held"]:
            raise Deferred(f"{mid}: reservation cleanup waiting for deployer hold release")
        attempt = (rollout.get("drain") or [None])[-1]
        current, _ = self.machine(mid)
        control = current.get("control")
        owned = {"desired": "draining", "generation": window["generation"]}
        released = False
        receipt = (attempt or {}).get("receipt") or {}
        if attempt is not None and receipt.get("status") not in ("confirmed", "rejected"):
            if self.same_control(control, owned) or self.same_control(control, rollout["initial_control"]):
                observed = self.host.operation(attempt["operation_id"])
                if not isinstance(observed, dict) or observed.get("status") not in ("confirmed", "rejected"):
                    raise Deferred(f"{mid}: reservation drain receipt unresolved ({attempt['operation_id']})")
                receipt = attempt["receipt"] = observed
                self.save(state)
        if receipt.get("status") == "confirmed":
            window["owner"]["drain_operation_id"] = attempt["operation_id"]
            expected_start = {"desired": "running", "generation": str(int(owned["generation"]) + 1)}
            if self.same_control(control, owned) or (rollout.get("start") and self.same_control(control, expected_start)):
                try:
                    self.admission(state, mid, rollout, "start", owned)
                    current, control = rollout["final_machine"], rollout["final_control"]
                    released = True
                except AdmissionChanged:
                    current, control = rollout["final_machine"], rollout["final_control"]
        for key, operation in list(state["requests"].items()):
            if operation in rollout["updates"]:
                state["requests"].pop(key)
                state.get("update_observations", {}).pop(key, None)
        state["drained"] = [m for m in state.get("drained", []) if m != mid]
        rollout["final_machine"], rollout["final_control"] = current, control
        rollout["status"] = "completed"
        window["status"] = "released" if released else "closed"
        window["closed_at"] = datetime.fromtimestamp(self.host.wall(), timezone.utc).isoformat()
        if not rollout.get("updated"):
            state["reservation_cooldown_until"] = self.host.wall() + self.cfg.reservation_cooldown_secs
            state["reservation_deferrals"] = {}
        self.save(state)
        generation = (control or {}).get("generation")
        log(f"{mid}: reservation {window['status']} at generation {generation} ({window['reason']})")

    @staticmethod
    def reservation_requests(state, rollout):
        return set(rollout["updates"]) & set(state["requests"].values())

    def reservation_job(self, state, rollout):
        # This feed retains the latest job per node, including any active job.
        pending = self.reservation_requests(state, rollout)
        if pending:
            return next((j for j in self.host.diagnostics()["jobs"] if j["id"] in pending), None)
        return None

    def reserved_rollback(self, state, mid, rollout):
        error = rollout["update_error"]
        if rollout.get("update_unsupported"):
            return error
        entry, node = rollout["entry"], rollout["node"]
        owned = {"desired": "draining", "generation": rollout["window"]["generation"]}

        @contextlib.contextmanager
        def ready():
            sessions = self.host.sessions()
            machine, now = self.machine(mid)
            if not self.machine_idle(machine, now, owned, authoritative=True, sessions=sessions):
                raise Deferred(f"{mid}: allocations prevent rollback")
            yield now

        try:
            self.receiver_update(state, mid, node, entry["previous"]["installer_sha256"], rollout["before"], ready)
        except AdmissionChanged as changed:
            return str(changed)
        except UpdateRejected as rollback:
            state["held"][mid] = f"reservation update failed ({error}); rollback unverified ({rollback})"
            self.save(state)
            raise Failure(f"{mid}: {state['held'][mid]}") from None
        return f"reservation update failed and was rolled back: {error}"

    def supervise_reservation(self, state, mid, rollout, ref, cleanup_only=False):
        window = rollout["window"]
        try:
            restoring = rollout.get("phase") == "restoring"
            expired = self.host.wall() >= window["deadline"]
            if cleanup_only and not restoring and not expired:
                return
            job = self.reservation_job(state, rollout)
            if (expired or restoring) and job is None and self.reservation_requests(state, rollout):
                raise Deferred(f"{mid}: reservation receiver receipt unavailable; update outcome pending")
            if job is not None and (cleanup_only or restoring) and job["status"] in ("queued", "running"):
                raise Deferred(f"{mid}: reservation update still in flight ({job['id']})")
            reason = "worker verified" if rollout.get("updated") else "reservation_expired"
            if mid in state["held"]:
                raise Deferred(f"{mid}: reservation cleanup waiting for deployer hold release")
            if not restoring and not rollout.get("update_error") and (job is not None or not expired):
                try:
                    self.reserved_install(state, mid, rollout, ref, job)
                    reason = "worker verified"
                except UpdateRejected as error:
                    rollout["update_error"] = str(error)
                    self.save(state)
                except (Deferred, Failure, subprocess.SubprocessError) as error:
                    reason = "reservation_expired" if self.host.wall() >= window["deadline"] else str(error)
                    if self.reservation_requests(state, rollout):
                        raise Deferred(f"{mid}: reservation update outcome pending ({reason})") from None
            if not restoring and rollout.get("update_error"):
                reason = self.reserved_rollback(state, mid, rollout)
                if not rollout.get("update_unsupported"):
                    state["failed"][rollout["revision"]] = reason
            self.close_reservation(state, mid, rollout, reason)
        except (Failure, subprocess.SubprocessError, ValueError) as error:
            if mid in state["held"]:
                raise
            raise Deferred(f"{mid}: reservation cleanup pending ({error})") from None
        if rollout.get("update_error") and not rollout.get("update_unsupported"):
            raise Failure(f"{mid}: {rollout['window']['reason']}")

    # ------------------------------------------------------------ rollout windows

    def stamp(self):
        return datetime.fromtimestamp(self.host.wall(), timezone.utc).isoformat()

    def note(self, window, result, reason):
        window["history"] = [*window.get("history", []), {"at": self.stamp(), "result": result, "reason": reason}][-WINDOW_HISTORY:]

    def request_window(self, state, mid, rollout):
        """Saved before the drain request, so cleanup never depends on this process surviving."""
        window = rollout.get("window")
        if window is None:
            now = self.host.wall()
            window = rollout["window"] = {
                "machine": mid, "status": "requested",
                "owner": {"controller": "ms1-worker-deploy", "revision": rollout["revision"], "drain_operation_id": None},
                "generation": str(int(rollout["initial_control"]["generation"]) + 1),
                "opened_at": self.stamp(), "deadline": now + self.cfg.drain_timeout_secs, "reason": None, "history": []}
            self.save(state)
        return window

    def confirm_window(self, state, rollout, control):
        """Record the confirmed drain without extending the saved deadline."""
        window = rollout["window"]
        if window["status"] != "requested":
            return
        window["status"] = "open"
        window["generation"] = str(control["generation"])
        window["owner"]["drain_operation_id"] = rollout["drain"][-1]["operation_id"]
        self.note(window, "open", f"drain confirmed at generation {window['generation']}")
        self.save(state)

    def reconcile_windows(self, state):
        """Close every rollout window whose deadline passed or whose cleanup was interrupted.

        Returns the reasons that keep a window's drain in place (empty when none).
        """
        pending = []
        for mid, rollout in sorted(state.get("deployments", {}).items()):
            window = rollout.get("window")
            if window is None or window.get("kind") == "reservation" or window.get("status") not in ("requested", "open"):
                continue
            if rollout.get("phase") != "restoring" and self.host.wall() < window["deadline"]:
                continue
            reason = self.reconcile_window(state, mid, rollout, window)
            if reason is not None:
                pending.append(f"{mid}: {reason}")
        return pending

    def reconcile_window(self, state, mid, rollout, window):
        reason = self.release_window(state, mid, rollout, window)
        if reason is not None:
            window["reason"] = reason
            self.note(window, "kept", reason)
            self.save(state)
            log(f"{mid}: rollout window kept: {reason}")
        return reason

    def release_window(self, state, mid, rollout, window):
        """None once the window is closed; otherwise the precise reason it stays."""
        if mid in state["held"]:
            return f"deployer_hold ({state['held'][mid]}); run `release {mid}` after review"
        in_flight = [op for op in rollout.get("updates", []) if op in state["requests"].values()]
        if in_flight:
            if window["status"] != "open":
                return f"receiver_update_in_flight ({in_flight[-1]})"
            reason = self.settle(state, mid, rollout, window, in_flight[-1])
            if reason is not None or window["status"] == "superseded":
                return reason
        if window["status"] == "requested":
            attempt = (rollout.get("drain") or [None])[-1]
            if attempt is None:
                return "drain_unconfirmed (no drain operation journaled)"
            try:
                receipt = self.host.operation(attempt["operation_id"])
            except (Failure, subprocess.SubprocessError, ValueError) as error:
                return f"evidence_unavailable (drain receipt {attempt['operation_id']}: {error})"
            status = receipt.get("status") if isinstance(receipt, dict) else None
            if status != "confirmed":
                return f"drain_unconfirmed ({status or 'unknown'} {attempt['operation_id']})"
            attempt["receipt"] = receipt
            attempt["status"] = "confirmed"
            self.confirm_window(state, rollout, {"generation": window["generation"]})
        try:
            self.restore_admission(state, mid)
        except Failure as error:
            return f"evidence_unavailable ({error})"
        except AdmissionChanged:
            return self.supersede(state, mid, rollout, window, rollout["final_machine"])
        except Deferred as error:
            return str(error).removeprefix(f"{mid}: ")
        log(f"{mid}: rollout window released at generation {rollout['final_control']['generation']}")
        return None

    def settle(self, state, mid, rollout, window, operation):
        """Resolve the window's journaled receiver operations before admission may reopen.

        Each operation is inspected again by its ID. A job the receiver feed no longer lists is
        replayed under the same ID, and a verified failure is rolled back, only while the machine
        is idle at this window's drain generation. None once resolved, else why the drain stays.
        """
        owned = {"desired": "draining", "generation": window["generation"]}

        @contextlib.contextmanager
        def ready():
            machine, now = self.machine(mid)
            if not self.machine_idle(machine, now, owned):
                raise Deferred(f"{mid}: allocations prevent sending receiver operation")
            yield now

        try:
            self.install(state, mid, rollout, ready)
        except AdmissionChanged:
            if rollout.get("update_error") and not rollout.get("update_unsupported"):
                state["failed"][rollout["revision"]] = (f"{mid}: update failed ({rollout['update_error']}); "
                                                        "rollback not sent under a newer operator generation")[:400]
            try:
                current, _ = self.machine(mid)
            except Failure as error:
                return f"evidence_unavailable ({error})"
            return self.supersede(state, mid, rollout, window, current)
        except Deferred as pending:
            return f"receiver_update_in_flight ({operation}: {str(pending).removeprefix(f'{mid}: ')})"
        except Failure as error:
            if mid in state["held"]:
                return f"deployer_hold ({state['held'][mid]}); run `release {mid}` after review"
            return f"evidence_unavailable ({error})"
        if rollout.get("update_error"):
            if not rollout.get("update_unsupported"):
                state["failed"][rollout["revision"]] = f"{mid}: {self.update_failure(rollout)}"[:400]
            self.save(state)
            log(f"{mid}: {self.update_failure(rollout)}")
        else:
            log(f"{mid}: runs {rollout['revision'][:12]} with a fresh inventory (recovered {operation})")
        return None

    def supersede(self, state, mid, rollout, window, current):
        control = current["control"]
        reason = (f"operator_generation_changed (window drained at generation {window['generation']}; "
                  f"now {control.get('desired')} at generation {control.get('generation')}); operator control preserved")
        window["status"] = "superseded"
        window["reason"] = reason
        self.note(window, "superseded", reason)
        rollout["status"] = "superseded"
        rollout["final_machine"], rollout["final_control"] = current, control
        state["drained"] = [m for m in state.get("drained", []) if m != mid]
        self.save(state)
        log(f"{mid}: rollout window closed ({reason})")
        return None

    # -------------------------------------------------------------- apply

    def resolve(self, state, ref):
        immutable = re.fullmatch(r"[^@]+@sha256:[0-9a-f]{64}", ref) is not None
        try:
            self.host.pull(ref)
        except (Failure, subprocess.SubprocessError) as error:
            reason = "use --image repository@sha256:<digest> for a previously qualified publication"
            if immutable:
                for entry in reversed(state["published"]):
                    evidence = entry.get("qualified_image") or {}
                    if ref not in (evidence.get("digests") or []):
                        continue
                    try:
                        info = self.host.image(ref)
                        revision = (info.get("Config", {}).get("Labels") or {}).get(REVISION)
                        if (not evidence.get("id") or info.get("Id") != evidence["id"]
                                or ref not in (info.get("RepoDigests") or [])
                                or revision != entry["revision"] or entry.get("worker_revision") != revision
                                or not re.fullmatch(r"[0-9a-f]{40}", revision or "")
                                or not (evidence.get("worker_version") or "").endswith("+" + revision)):
                            raise Failure("local image identity or qualified revision does not match")
                        with tempfile.TemporaryDirectory(dir=self.cfg.state_dir) as work:
                            version = self.host.extract_worker(info["Id"], Path(work) / "aq-worker")
                        if version != evidence["worker_version"]:
                            raise Failure("local worker does not match the qualified binary version")
                        log(f"registry unavailable; resuming qualified {ref} ({revision})")
                        return info
                    except (Failure, subprocess.SubprocessError) as local:
                        reason = f"{local}; restore the qualified local image or registry access and retry {ref}"
                        break
                else:
                    reason = f"no qualified publication for {ref}; restore registry access and retry"
            raise Deferred(f"registry resolution failed ({error}); {reason}") from None
        info = self.host.image(ref)
        if immutable and ref not in (info.get("RepoDigests") or []):
            raise Failure(f"{ref}: resolved image does not carry the requested digest")
        return info

    def apply(self, ref=None, retry_failed=False):
        state = self.load()
        windows = self.reconcile_windows(state)  # before anything that can fail or skip the run
        ref = ref or self.cfg.image
        active = self.active_reservation(state)
        if active is not None:
            mid, rollout = active
            self.supervise_reservation(state, mid, rollout, ref)
            if rollout.get("updated"):
                self.publish_manifest(rollout["entry"])
            raise Deferred(f"{mid}: reservation reconciled ({rollout['window']['reason']})")
        info = self.resolve(state, ref)
        revision = (info["Config"]["Labels"] or {}).get(REVISION, "")
        if not re.fullmatch(r"[0-9a-f]{40}", revision):
            raise Failure(f"{ref} has no source revision label")
        # Older deployers recorded a verified refusal from one receiver against
        # the image. Only undo that exact failure when its rollout still proves it.
        for mid, rollout in state.get("deployments", {}).items():
            error = rollout.get("update_error")
            if (rollout.get("revision") == revision and rollout.get("update_unsupported") and error
                    and state["failed"].get(revision) in (error, f"{mid}: {error}"[:400])):
                del state["failed"][revision]
                self.save(state)
        if revision in state["failed"] and not retry_failed:
            log(f"skipping {revision[:12]}: it failed here before ({state['failed'][revision]})")
            if windows:
                raise Deferred(f"rollout windows kept: {'; '.join(windows)}")
            return
        entry = self.publish(state, revision, info)
        hosted = self.hosted_machines()
        deferred = []
        busy = []
        for machine, node in hosted:
            mid = machine["id"]
            rollout = state.get("deployments", {}).get(mid, {})
            if (rollout.get("phase") == "restoring"
                    and (rollout.get("window") or {}).get("status") in ("requested", "open")):
                continue  # reconciliation already tried this window before image resolution
            resuming = rollout and rollout.get("status") not in FINISHED
            if self.runs(machine, "+" + revision) and not resuming:
                continue
            if (not resuming and not retry_failed and rollout.get("update_unsupported")
                    and rollout.get("revision") == revision and rollout.get("node") == node):
                log(f"{mid}: {rollout['update_error']}")
                deferred.append(mid)
                continue
            if (machine.get("control") or {}).get("desired") not in ("running", "draining"):
                continue
            ours = set(state["requests"].values())
            blocking = [j["id"] for j in self.host.diagnostics()["jobs"]
                        if j["node_id"] == node and j["status"] in ("queued", "running") and j["id"] not in ours]
            if blocking:
                log(f"{machine['id']}: worker check {blocking[0]} is still queued on {node}; trying again next run")
                deferred.append(machine["id"])
                continue
            if mid in state["held"]:
                log(f"{mid}: held ({state['held'][mid]}); run `release {mid}`")
                continue
            if not self.idle(mid):
                log(f"{mid}: allocated work or no fresh idle evidence; trying again next run")
                deferred.append(mid)
                busy.append(mid)
                continue
            try:
                self.update_machine(state, machine, node, entry)
                if state["deployments"][mid].get("update_unsupported"):
                    deferred.append(mid)
            except Deferred as error:
                log(str(error))
                deferred.append(machine["id"])
            except Unavailable as error:
                # No evidence about the revision: the journal and window carry the next run.
                log(f"{mid}: server evidence unavailable ({error}); trying again next run")
                deferred.append(mid)
            except Failure as error:
                state["failed"][revision] = str(error)[:400]
                self.save(state)
                raise
        candidate = self.reservation_candidate(state, entry, ref, busy)
        if candidate is not None:
            mid, rollout = self.open_reservation(state, candidate, entry, ref)
            self.supervise_reservation(state, mid, rollout, ref)
            if rollout.get("updated"):
                deferred.remove(mid)
        elif not busy and state.get("reservation_deferrals"):
            state["reservation_deferrals"] = {}
            self.save(state)
        # The dashboard's install command names an installer only once a machine runs it.
        if not hosted or any(self.runs(self.machine(m["id"])[0], "+" + revision) for m, _ in hosted):
            self.publish_manifest(entry)
        self.prune(state)
        if deferred or windows:
            raise Deferred("; ".join(([f"deferred: {', '.join(deferred)}"] if deferred else [])
                                     + ([f"rollout windows kept: {'; '.join(windows)}"] if windows else [])))

    def reconcile(self):
        state = self.load()
        windows = self.reconcile_windows(state)
        active = self.active_reservation(state)
        if active is not None:
            mid, rollout = active
            self.supervise_reservation(state, mid, rollout, rollout["window"]["ref"], cleanup_only=True)
        if windows:
            raise Deferred(f"rollout windows kept: {'; '.join(windows)}")

    def publish_manifest(self, entry):
        manifest = {k: entry[k] for k in ("installer_sha256", "bundle_sha256", "worker_revision")}
        if self.host.read_manifest() != manifest:
            self.host.write_manifest(manifest)
            log(f"install manifest now names {entry['revision'][:12]}")

    def status(self):
        state = self.load()
        machines = {m["id"]: sorted({n.get("worker_version") for n in m["nodes"]}) for m in self.host.swarm()["machines"]}
        return {**state, "manifest": self.host.read_manifest(), "machines": machines}

    def release(self, machine_id):
        state = self.load()
        if state["held"].pop(machine_id, None) is not None:
            active = self.active_reservation(state)
            if active is not None and active[0] == machine_id:
                active[1]["phase"] = "restoring"
                active[1]["window"]["reason"] = "deployer hold released by operator"
        self.save(state)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--config", type=Path, default=DEFAULT_CONFIG)
    sub = parser.add_subparsers(dest="command", required=True)
    apply = sub.add_parser("apply")
    apply.add_argument("--image", help="deploy this reference instead of the configured image")
    apply.add_argument("--retry-failed", action="store_true")
    sub.add_parser("status")
    release = sub.add_parser("release")
    release.add_argument("machine")
    sub.add_parser("reconcile")
    args = parser.parse_args(argv)
    os.umask(0o077)  # bundle contents stay private to this user, like the operator's hand builds
    try:
        cfg = Config.load(args.config)
        cfg.state_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    except (OSError, KeyError, ValueError, tomllib.TOMLDecodeError) as error:
        print(f"ms1-worker-deploy: configuration error: {error}", file=sys.stderr)
        return 2
    deployer = Deployer(cfg, Host(cfg))
    # Every supervisor for this fleet uses this same lock and rollout journal.
    with open(cfg.state_dir / "lock", "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            log("another ms1-worker-deploy holds the lock")
            return DEFERRED
        try:
            if args.command == "apply":
                deployer.apply(args.image, args.retry_failed)
            elif args.command == "status":
                print(json.dumps(deployer.status(), indent=2))
            elif args.command == "reconcile":
                deployer.reconcile()
            else:
                deployer.release(args.machine)
        except Deferred as error:
            log(str(error))
            return DEFERRED
        except (Failure, subprocess.SubprocessError) as error:
            log(f"failed: {error}")
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
