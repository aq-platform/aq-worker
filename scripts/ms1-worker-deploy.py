#!/usr/bin/env python3
"""Publish the newest main-branch worker to aq-ms1's install gateway and update every hosted machine.

  ms1-worker-deploy.py [--config FILE] apply [--image REF] [--retry-failed]
  ms1-worker-deploy.py [--config FILE] status
  ms1-worker-deploy.py [--config FILE] release MACHINE
  ms1-worker-deploy.py [--config FILE] reconcile

`apply` is safe to run from a timer. It follows `image` (the `:main` tag worker-image.yml
moves). For a revision it has not published yet it copies the worker out of the image, checks
that it reports that revision, and republishes the gateway's current bundle with it and with
that revision's installer files (prepare-worker-install.py --base-bundle from a `git archive`
of the revision): the bundle and installer land under `<gateway>/install/<sha256>`. Before it
publishes, the builder makes the gateway serve the manifest and every blob of the template image
the bundle's native template names (it rewrites the image routes of `<gateway>/nginx.conf` and
reloads that nginx) and checks each with a GET through `gateway_url`; if they are not served,
nothing is published and no machine is told to update.

Then, one machine at a time, every machine with a live hosted receiver that does not run the
revision is drained (`aq worker drain`, only if it was taking work), waited on until no agent
and no hand-started session runs on it, sent `receiver_update_v1` with the new installer, and
checked: the receiver must report the new worker, and every node of the machine must report
the revision in a capability inventory received after the request. Admission is then restored
(`aq worker start`). A machine that never gets idle within drain_timeout_secs is restored and
tried again on the next run. A failed update is rolled back with the previous installer; if
that fails too, the machine stays drained and is held until `release MACHINE`.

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
import json
import os
import re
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
WORKER_PATH = "/usr/local/bin/aq-worker"
BUSY_SESSIONS = ("pending", "preparing", "running", "stopping")
DEFERRED = 75
ADMISSION_ATTEMPTS = 3
WINDOW_HISTORY = 20
FINISHED = ("completed", "superseded")


class Failure(Exception):
    pass


class Deferred(Exception):
    pass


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

    @staticmethod
    def load(path):
        raw = tomllib.loads(Path(path).read_text())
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
        )
        if cfg.bundles_keep < 2:
            raise ValueError("bundles_keep must be at least 2: the previous installer is the rollback")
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

    def run(self, argv, **kw):
        done = subprocess.run(argv, capture_output=True, text=True, timeout=self.cfg.command_timeout_secs, **kw)
        if done.returncode:
            raise Failure(f"{' '.join(map(str, argv[:3]))} exited {done.returncode}: {done.stderr.strip()[-400:]}")
        return done.stdout

    def pull(self, ref):
        self.run(["docker", "pull", "--quiet", ref])

    def image(self, ref):
        return json.loads(self.run(["docker", "image", "inspect", ref]))[0]

    def extract_worker(self, image_id, dest):
        container = self.run(["docker", "create", image_id]).strip()
        try:
            self.run(["docker", "cp", f"{container}:{WORKER_PATH}", str(dest)])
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
                    "--worker", str(worker), "--output", str(self.cfg.gateway), "--manifest", str(manifest),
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
                with urllib.request.urlopen(request, timeout=30) as response:
                    return json.loads(response.read(), strict=False)
            except urllib.error.HTTPError as error:
                with error:
                    if body is not None or attempt == 2 or error.code not in (502, 503, 504):
                        raise Failure(f"{path}: HTTP {error.code} {error.read()[:300].decode(errors='replace')}") from None
                self.sleep(attempt + 1)
            except (urllib.error.URLError, OSError) as error:
                raise Failure(f"{path}: {error}") from None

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
        return reply.get("data", reply)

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
        diagnostics = self.host.diagnostics()
        fresh = {r["node_id"] for r in diagnostics["receivers"]
                 if 0 <= diagnostics["server_time_ms"] - r["seen_at_ms"] <= self.cfg.receiver_fresh_secs * 1000}
        hosted = []
        for machine in self.host.swarm()["machines"]:
            nodes = [n["node"]["id"] for n in machine["nodes"]]
            receivers = [n for n in nodes if n in fresh]
            if receivers:
                hosted.append((machine, receivers[0]))
            elif machine.get("state") == "online":
                log(f"{machine['id']}: no hosted receiver; left to its operator")
        return hosted

    def machine(self, machine_id):
        swarm = self.host.swarm()
        found = next((m for m in swarm["machines"] if m["id"] == machine_id), None)
        if found is None:
            raise Failure(f"machine {machine_id} is gone from the swarm")
        return found, swarm["server_time"]

    @staticmethod
    def runs(machine, version_suffix):
        return all((n.get("worker_version") or "").endswith(version_suffix) for n in machine["nodes"])

    def unallocated(self, node, server_time):
        """Allocation is server authority; occupied is a union, never subtract holds.

        Older servers retain the conservative occupied check. A present but
        incomplete or stale allocation object is not evidence of idleness.
        """
        if "allocation" not in node:
            occupied = (node.get("slots") or {}).get("occupied")
            return type(occupied) is int and occupied == 0
        allocation = node["allocation"]
        if not isinstance(allocation, dict) or type(allocation.get("schema_version")) is not int or allocation["schema_version"] != 1:
            return False
        if any(type(allocation.get(k)) is not int or allocation[k] != 0
               for k in ("compute_claims", "manual_sessions")):
            return False
        try:
            observed = datetime.fromisoformat(allocation["observed_at"].replace("Z", "+00:00"))
            now = datetime.fromisoformat(server_time.replace("Z", "+00:00"))
            if observed.utcoffset() is None or now.utcoffset() is None:
                return False
            return 0 <= (now - observed).total_seconds() <= self.cfg.receiver_fresh_secs
        except (KeyError, TypeError, ValueError, AttributeError):
            return False

    def idle(self, machine_id, control=None):
        machine, server_time = self.machine(machine_id)
        if control is not None and any(str(machine["control"].get(k)) != str(control[k])
                                       for k in ("desired", "generation")):
            raise Failure(f"{machine_id}: admission changed during drain")
        nodes = {n["node"]["id"] for n in machine["nodes"]}
        if not nodes or any(n.get("health") != "online" or n.get("agents")
                            or not self.unallocated(n, server_time) for n in machine["nodes"]):
            return False
        return not any(s.get("node_id") in nodes and s.get("status") in BUSY_SESSIONS for s in self.host.sessions())

    def receiver_update(self, state, machine_id, node, installer, version_suffix):
        key = f"{node}/{installer}"
        operation = state["requests"].setdefault(key, str(uuid.uuid4()))
        self.save(state)
        observations = state.setdefault("update_observations", {})
        if key not in observations:
            observations[key] = self.machine(machine_id)[1]
        requested_at = observations[key]
        rollout = state.get("deployments", {}).get(machine_id)
        if rollout is not None and operation not in rollout["updates"]:
            rollout["updates"].append(operation)
        self.save(state)
        if not any(j["id"] == operation for j in self.host.diagnostics()["jobs"]):
            self.host.request_update(node, operation, installer)

        def job():
            found = next((j for j in self.host.diagnostics()["jobs"] if j["id"] == operation), None)
            if found is None or found["status"] != "completed":
                return None
            return found["result"] or {}
        result = eventually(self.host, self.cfg.update_timeout_secs, job, f"receiver update {operation}")
        worker = (result.get("details") or {}).get("worker") or {}
        if not result.get("ok") or "error" in worker or not str(worker.get("version", "")).endswith(version_suffix):
            state["requests"].pop(key, None)
            observations.pop(key, None)
            self.save(state)
            raise Failure(f"receiver update on {node} reported {json.dumps(result)[:400]}")

        def fresh():
            machine, _ = self.machine(machine_id)
            return all(n.get("health") == "online" and (n.get("worker_version") or "").endswith(version_suffix)
                       and (n.get("capability_observed_at") or "") > requested_at for n in machine["nodes"])
        eventually(self.host, self.cfg.update_timeout_secs, fresh, f"fresh inventory from {machine_id}")
        if rollout is not None and installer == rollout["entry"]["installer_sha256"]:
            rollout["updated"] = True
        state["requests"].pop(key, None)
        observations.pop(key, None)
        self.save(state)

    @staticmethod
    def same_control(left, right):
        return all(str(left.get(k)) == str(right.get(k)) for k in ("desired", "generation"))

    def admission(self, state, mid, rollout, verb, control):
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
                    raise Deferred(f"{mid}: admission_generation_changed; operator control preserved")
                if len(attempts) >= limit:
                    rollout["status"] = "admission_busy_exhausted"
                    self.save(state)
                    raise Deferred(f"{mid}: admission_busy_exhausted ({verb})")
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
                self.host.sleep(self.cfg.poll_secs)
                continue
            if status == "confirmed":
                current, _ = self.machine(mid)
                rollout["final_control"] = current["control"]
                rollout["final_machine"] = current
                if not self.same_control(current["control"], target):
                    self.save(state)
                    raise Deferred(f"{mid}: admission_generation_changed; operator control preserved")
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
                    raise Deferred(f"{mid}: admission_generation_changed; operator control preserved")
            raise Deferred(f"{mid}: admission_{status or 'pending'} ({attempt['operation_id']})")

    def update_machine(self, state, machine, node, entry):
        mid = machine["id"]
        rollouts = state.setdefault("deployments", {})
        rollout = rollouts.get(mid)
        if rollout is None or rollout.get("status") in FINISHED:
            rollout = {"revision": entry["revision"], "entry": entry, "node": node,
                       "before": next(n["worker_version"] for n in machine["nodes"] if n["node"]["id"] == node),
                       "initial_control": dict(machine["control"]), "status": "updating", "updates": []}
            rollouts[mid] = rollout
            self.save(state)
        if rollout.get("phase") == "restoring":
            try:
                self.restore_admission(state, mid)
            except Failure as cleanup:
                raise Deferred(f"{mid}: window_release_pending ({cleanup})") from None
            return
        entry, node = rollout["entry"], rollout["node"]
        before = rollout["before"]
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
        held = False
        try:
            try:
                eventually(self.host, wait, lambda: self.idle(mid, control), f"{mid} idle")
            except Failure:
                raise Deferred(f"{mid}: still running work after {self.cfg.drain_timeout_secs}s; trying again next run") from None
            diagnostics = self.host.diagnostics()
            if not any(r["node_id"] == node and 0 <= diagnostics["server_time_ms"] - r["seen_at_ms"]
                       <= self.cfg.receiver_fresh_secs * 1000 for r in diagnostics["receivers"]):
                raise Deferred(f"{mid}: receiver is no longer fresh; trying again next run")
            if drained and not rollout["updates"] and self.host.wall() >= window["deadline"]:
                raise Deferred(f"{mid}: rollout window expired before installation")
            try:
                if not rollout.get("updated"):
                    self.receiver_update(state, mid, node, entry["installer_sha256"], "+" + entry["revision"])
                    rollout["updated"] = True
                    self.save(state)
                log(f"{mid}: runs {entry['revision'][:12]} with a fresh inventory")
            except Failure as error:
                log(f"{mid}: update failed ({error}); rolling back to {before}")
                try:
                    self.receiver_update(state, mid, node, entry["previous"]["installer_sha256"], before)
                except Failure as rollback:
                    held = True
                    state["held"][mid] = f"update to {entry['revision']} failed ({error}); rollback failed ({rollback})"
                    self.save(state)
                    raise Failure(f"{mid}: {state['held'][mid]}; left drained") from None
                raise Failure(f"{mid}: update failed and was rolled back: {error}") from None
        finally:
            failing = sys.exc_info()[1]
            if drained and not held and (failing is None or isinstance(failing, (Failure, Deferred))):
                rollout["phase"] = "restoring"
                rollout["status"] = "restoring"
                self.save(state)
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
            if window is None or window.get("status") not in ("requested", "open"):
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
            return f"receiver_update_in_flight ({in_flight[-1]})"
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
        except Deferred as error:
            if "admission_generation_changed" in str(error):
                return self.supersede(state, mid, rollout, window, rollout["final_machine"])
            return str(error).removeprefix(f"{mid}: ")
        log(f"{mid}: rollout window released at generation {rollout['final_control']['generation']}")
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
        info = self.resolve(state, ref)
        revision = (info["Config"]["Labels"] or {}).get(REVISION, "")
        if not re.fullmatch(r"[0-9a-f]{40}", revision):
            raise Failure(f"{ref} has no source revision label")
        if revision in state["failed"] and not retry_failed:
            log(f"skipping {revision[:12]}: it failed here before ({state['failed'][revision]})")
            if windows:
                raise Deferred(f"rollout windows kept: {'; '.join(windows)}")
            return
        entry = self.publish(state, revision, info)
        hosted = self.hosted_machines()
        deferred = []
        for machine, node in hosted:
            rollout = state.get("deployments", {}).get(machine["id"], {})
            if (rollout.get("phase") == "restoring"
                    and (rollout.get("window") or {}).get("status") in ("requested", "open")):
                continue  # reconciliation already tried this window before image resolution
            resuming = rollout and rollout.get("status") not in FINISHED
            if self.runs(machine, "+" + revision) and not resuming:
                continue
            if machine["control"]["desired"] not in ("running", "draining"):
                continue
            ours = set(state["requests"].values())
            blocking = [j["id"] for j in self.host.diagnostics()["jobs"]
                        if j["node_id"] == node and j["status"] in ("queued", "running") and j["id"] not in ours]
            if blocking:
                log(f"{machine['id']}: worker check {blocking[0]} is still queued on {node}; trying again next run")
                deferred.append(machine["id"])
                continue
            if machine["id"] in state["held"]:
                log(f"{machine['id']}: held ({state['held'][machine['id']]}); run `release {machine['id']}`")
                continue
            if not self.idle(machine["id"]):
                log(f"{machine['id']}: allocated work or no fresh idle evidence; trying again next run")
                deferred.append(machine["id"])
                continue
            try:
                self.update_machine(state, machine, node, entry)
            except Deferred as error:
                log(str(error))
                deferred.append(machine["id"])
            except Failure as error:
                state["failed"][revision] = str(error)[:400]
                self.save(state)
                raise
        # The dashboard's install command names an installer only once a machine runs it.
        if not hosted or any(self.runs(self.machine(m["id"])[0], "+" + revision) for m, _ in hosted):
            manifest = {k: entry[k] for k in ("installer_sha256", "bundle_sha256", "worker_revision")}
            if self.host.read_manifest() != manifest:
                self.host.write_manifest(manifest)
                log(f"install manifest now names {revision[:12]}")
        self.prune(state)
        if deferred or windows:
            raise Deferred("; ".join(([f"deferred: {', '.join(deferred)}"] if deferred else [])
                                     + ([f"rollout windows kept: {'; '.join(windows)}"] if windows else [])))

    def reconcile(self):
        windows = self.reconcile_windows(self.load())
        if windows:
            raise Deferred(f"rollout windows kept: {'; '.join(windows)}")

    def status(self):
        state = self.load()
        machines = {m["id"]: sorted({n.get("worker_version") for n in m["nodes"]}) for m in self.host.swarm()["machines"]}
        return {**state, "manifest": self.host.read_manifest(), "machines": machines}

    def release(self, machine_id):
        state = self.load()
        state["held"].pop(machine_id, None)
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
