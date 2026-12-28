"""ms1-worker-deploy.py's publish, drain, update and rollback decisions against a fake host."""
import importlib.util
import io
import json
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location("ms1_worker_deploy", Path(__file__).parents[1] / "ms1-worker-deploy.py")
wd = importlib.util.module_from_spec(spec)
spec.loader.exec_module(wd)

OLD, NEW = "a" * 40, "b" * 40
OLD_INSTALLER, NEW_INSTALLER = "1" * 64, "2" * 64
PINNED = "ghcr.io/electricjack/aq-worker@sha256:" + "d" * 64


class FakeHost(wd.Host):
    def __init__(self, cfg):
        self.cfg = cfg
        self.manifest = {"installer_sha256": OLD_INSTALLER, "bundle_sha256": "9" * 64, "worker_revision": OLD}
        self.installers = {OLD_INSTALLER: OLD, NEW_INSTALLER: NEW}
        self.time = 1000
        self.now = 0.0
        self.machines = {
            "laptop": self.machine("laptop", ["n1"]),
            "desktop": self.machine("desktop", ["n2", "n3"]),
            "operator": self.machine("operator", ["n4"]),
        }
        self.receivers = {"n1": 0, "n2": 0, "n3": 0}  # node -> age in seconds
        self.jobs = []
        self.sessions_list = []
        self.busy_until = {}          # machine -> clock time its last agent finishes
        self.holds = {}               # stopped custody is independent of compute claims
        self.broken = set()           # installers whose worker never reports in
        self.calls = []
        self.removed = []
        self.operations = {}
        self.admission_requests = []
        self.ledger = {}              # every receiver job by operation ID; the feed may drop some
        self.installs = []            # installers a receiver actually ran
        self.down = set()             # endpoints whose connection the server resets
        self.unavailable = wd.Unavailable

    def reset(self, endpoint):
        if endpoint in self.down:
            raise self.unavailable(f"{endpoint}: <urlopen error [Errno 104] Connection reset by peer>")

    @staticmethod
    def machine(mid, nodes):
        return {"id": mid, "state": "online", "control": {"desired": "running", "generation": "5"},
                "nodes": [{"node": {"id": n}, "health": "online", "worker_version": "0.5.1+" + OLD,
                           "capability_observed_at": "T0000", "agents": [], "slots": {"occupied": 0}} for n in nodes]}

    def pull(self, ref):
        self.calls.append(("pull", ref))

    def image(self, ref):
        return {"Id": "sha256:img", "RepoDigests": [PINNED], "Config": {"Labels": {wd.REVISION: NEW}}}

    def extract_worker(self, image_id, dest):
        self.calls.append(("extract",))
        return "aq-worker 0.5.1+" + NEW

    def restage(self, revision, base, worker, manifest):
        self.calls.append(("restage", base.name))
        return {"installer_sha256": NEW_INSTALLER, "bundle_sha256": "8" * 64, "worker_revision": revision}

    def swarm(self):
        self.reset("/api/v1/swarm")
        self.time += 1
        for mid, machine in self.machines.items():
            busy = self.now < self.busy_until.get(mid, -1)
            for n in machine["nodes"]:
                n["slots"]["occupied"] = max(1 if busy else 0, self.holds.get(n["node"]["id"], 0))
                n["allocation"] = {"schema_version": 1, "compute_claims": int(busy), "manual_sessions": 0,
                                   "observed_at": self.timestamp()}
        return {"machines": json.loads(json.dumps(list(self.machines.values()))), "server_time": self.timestamp()}

    def timestamp(self):
        return datetime.fromtimestamp(self.time, timezone.utc).isoformat()

    def diagnostics(self):
        self.reset("/api/worker-diagnostics")
        return {"server_time_ms": 10 ** 6, "jobs": self.jobs,
                "receivers": [{"node_id": n, "features": ["receiver_update_v1"], "seen_at_ms": 10 ** 6 - age * 1000} for n, age in self.receivers.items()]}

    def sessions(self):
        return self.sessions_list

    def request_update(self, node, operation, installer):
        self.calls.append(("update", node, installer))
        if operation in self.ledger:  # The server answers a replayed operation ID with its job.
            if not any(j["id"] == operation for j in self.jobs):
                self.jobs.append(self.ledger[operation])
            return
        machine = next(m for m in self.machines.values() if any(n["node"]["id"] == node for n in m["nodes"]))
        revision = self.installers[installer]
        ok = installer not in self.broken
        self.installs.append((node, operation, installer))
        self.ledger[operation] = {"id": operation, "node_id": node, "kind": "receiver_update_v1", "status": "completed", "result": {
            "ok": True, "details": {"installer_sha256": installer,
                                    "worker": {"version": "aq-worker 0.5.1+" + (revision if ok else "x")}}}}
        self.jobs.append(self.ledger[operation])
        if ok:
            self.time += 1
            for n in machine["nodes"]:
                n["worker_version"], n["capability_observed_at"] = "0.5.1+" + revision, self.timestamp()

    def admission(self, verb, machine, generation, operation):
        self.admission_requests.append((verb, machine, str(generation), operation))
        self.operations[operation] = {"status": "confirmed"}
        assert str(generation) == self.machines[machine]["control"]["generation"]
        control = self.machines[machine]["control"]
        control["desired"] = "draining" if verb == "drain" else "running"
        control["generation"] = str(int(generation) + 1)
        self.calls.append((verb, machine))

    def operation(self, operation):
        return self.operations[operation]

    def read_manifest(self):
        return dict(self.manifest)

    def write_manifest(self, content):
        self.manifest = dict(content)
        self.calls.append(("manifest", content["worker_revision"]))

    def remove_gateway_file(self, name):
        self.removed.append(name)

    def sleep(self, seconds):
        self.now += seconds

    def clock(self):
        return self.now

    def wall(self):
        return 1_796_638_820 + self.now  # 2026-12-07T10:20:20Z plus fake time


@pytest.fixture
def cfg(tmp_path):
    path = tmp_path / "cfg.toml"
    path.write_text(f"""
origin = "http://127.0.0.1:28080"
image = "ghcr.io/electricjack/aq-worker:main"
gateway = "{tmp_path / 'gateway'}"
manifest = "{tmp_path / 'gateway/manifest/install-manifest.json'}"
source = "{tmp_path / 'aq-worker'}"
state_dir = "{tmp_path / 'state'}"
drain_timeout_secs = 100
update_timeout_secs = 50
bundles_keep = 2
""")
    config = wd.Config.load(path)
    config.state_dir.mkdir()
    return config


def deployer(cfg):
    host = FakeHost(cfg)
    return wd.Deployer(cfg, host), host


def versions(host, mid):
    return {n["worker_version"] for n in host.machines[mid]["nodes"]}


def test_publishes_then_updates_each_hosted_machine_once(cfg):
    d, host = deployer(cfg)
    d.apply()
    assert ("restage", "9" * 64 + ".tar.gz") in host.calls  # the gateway's current bundle is the base
    updates = [c for c in host.calls if c[0] == "update"]
    assert updates == [("update", "n1", NEW_INSTALLER), ("update", "n2", NEW_INSTALLER)]  # one per machine
    assert versions(host, "laptop") == versions(host, "desktop") == {"0.5.1+" + NEW}
    assert versions(host, "operator") == {"0.5.1+" + OLD}  # no receiver: left alone
    for mid in ("laptop", "desktop"):
        assert host.calls.index(("drain", mid)) < host.calls.index(("start", mid))
        assert host.machines[mid]["control"]["desired"] == "running"
    assert host.manifest["worker_revision"] == NEW


@pytest.mark.parametrize("passed", [False, True])
def test_provider_records_rollout_requires_checkpoint_probe_receipt(cfg, monkeypatch, passed):
    d, host = deployer(cfg)
    info = host.image(PINNED)
    info["Config"]["Labels"][wd.PROVIDER_RECORDS] = "true"
    monkeypatch.setattr(host, "image", lambda _ref: info)
    request = host.request_update
    image = "worker.example/owner/template@sha256:" + "3" * 64

    def update(node, operation, installer):
        request(node, operation, installer)
        if installer == NEW_INSTALLER and passed:
            worker = host.ledger[operation]["result"]["details"]["worker"]
            worker.update(sandbox_checkpoint_worker="passed", image=image)

    monkeypatch.setattr(host, "request_update", update)
    if passed:
        d.apply()
        assert host.manifest["worker_revision"] == NEW
        for rollout in d.load()["deployments"].values():
            assert rollout["sandbox_checkpoint_worker"] == {"status": "passed", "image": image}
    else:
        with pytest.raises(wd.Failure, match="lacks a passing sandbox checkpoint worker self-check"):
            d.apply()
        assert host.manifest["worker_revision"] == OLD
        assert versions(host, "laptop") == {"0.5.1+" + OLD}
        assert host.machines["laptop"]["control"]["desired"] == "running"


def test_rerun_is_a_no_op(cfg):
    d, host = deployer(cfg)
    d.apply()
    host.calls.clear()
    d.apply()
    assert [c[0] for c in host.calls] == ["pull"]


def registry_unavailable(host, failure=wd.Failure):
    def fail(ref):
        host.calls.append(("pull", ref))
        raise failure("Docker credential helper timed out")
    host.pull = fail


@pytest.mark.parametrize("partial", [False, True])
def test_deferred_publication_resumes_locally_by_digest_exactly_once(cfg, partial):
    d, host = deployer(cfg)
    host.busy_until["laptop"] = 10 ** 6
    if not partial:
        host.busy_until["desktop"] = 10 ** 6
    with pytest.raises(wd.Deferred, match="laptop"):
        d.apply()  # Publish from the moving tag, qualify its immutable identity.
    assert versions(host, "laptop") == {"0.5.1+" + OLD}
    assert bool([c for c in host.calls if c[0] == "update"]) == partial
    qualified = d.load()["published"][0]["qualified_image"]
    assert qualified == {"id": "sha256:img", "digests": [PINNED],
                         "worker_version": "aq-worker 0.5.1+" + NEW}
    registry_unavailable(host)
    host.busy_until.clear()
    wd.Deployer(cfg, host).apply(PINNED)
    wd.Deployer(cfg, host).apply(PINNED)
    assert sorted(c for c in host.calls if c[0] == "update") == [
        ("update", "n1", NEW_INSTALLER), ("update", "n2", NEW_INSTALLER)]
    assert len([c for c in host.calls if c[0] == "restage"]) == 1
    for mid in ("laptop", "desktop"):
        assert versions(host, mid) == {"0.5.1+" + NEW}
        receipt = d.load()["deployments"][mid]
        assert receipt["status"] == "completed"
        assert len(receipt["updates"]) == 1
        assert receipt["final_control"] == {"desired": "running", "generation": "7"}


@pytest.mark.parametrize("invalid", ["id", "digest", "label", "worker", "missing",
                                   "evidence", "version", "null_digests", "null_version", "empty_id",
                                   "publication", "other_digest", "tag", "new_tag"])
def test_registry_failure_never_uses_unqualified_or_changed_identity(cfg, invalid):
    d, host = deployer(cfg)
    host.busy_until = {"laptop": 10 ** 6, "desktop": 10 ** 6}
    with pytest.raises(wd.Deferred):
        d.apply()
    state = d.load()
    info = host.image(PINNED)
    ref = PINNED
    if invalid == "id":
        info["Id"] = "sha256:other"
    elif invalid == "digest":
        info["RepoDigests"] = []
    elif invalid == "label":
        info["Config"]["Labels"][wd.REVISION] = OLD
    elif invalid == "worker":
        host.extract_worker = lambda *_: "aq-worker 0.5.1+" + OLD
    elif invalid == "evidence":
        state["published"][0].pop("qualified_image")
    elif invalid == "version":
        state["published"][0]["qualified_image"].pop("worker_version")
    elif invalid == "null_digests":
        state["published"][0]["qualified_image"]["digests"] = None
    elif invalid == "null_version":
        state["published"][0]["qualified_image"]["worker_version"] = None
    elif invalid == "empty_id":
        state["published"][0]["qualified_image"]["id"] = ""
    elif invalid == "publication":
        state["published"][0]["worker_revision"] = OLD
    elif invalid == "other_digest":
        ref = PINNED[:-64] + "e" * 64
    elif invalid == "tag":
        ref = cfg.image
    elif invalid == "new_tag":
        ref = cfg.image.replace(":main", ":other")
    d.save(state)
    def inspect(_):
        if invalid == "missing":
            raise wd.Failure("No such image")
        return info
    host.image = inspect
    registry_unavailable(host)
    host.busy_until.clear()
    with pytest.raises(wd.Deferred, match="registry resolution failed"):
        d.apply(ref)
    assert not any(c[0] in ("drain", "update", "start") for c in host.calls)
    assert not d.load()["failed"]


def test_missing_local_image_recovers_through_registry(cfg):
    d, host = deployer(cfg)
    image, pull = host.image, host.pull
    local = {}
    def inspect(ref):
        if ref not in local:
            raise wd.Failure("No such image")
        return local[ref]
    def fetch(ref):
        pull(ref)
        local[ref] = image(ref)
    host.image, host.pull = inspect, fetch
    with pytest.raises(wd.Failure, match="No such image"):
        host.image(PINNED)
    d.apply(PINNED)
    assert host.calls[0] == ("pull", PINNED)
    assert versions(host, "laptop") == {"0.5.1+" + NEW}


def test_registry_resolution_rejects_wrong_requested_digest(cfg):
    d, host = deployer(cfg)
    with pytest.raises(wd.Failure, match="requested digest"):
        d.apply(PINNED[:-64] + "e" * 64)
    assert not any(c[0] in ("restage", "drain", "update") for c in host.calls)


def test_installed_entry_point_resumes_qualified_digest(cfg, tmp_path, monkeypatch):
    source = Path(__file__).parents[1]
    installed = tmp_path / "bin" / "ms1-worker-deploy.py"
    subprocess.run(["sh", str(source / "install-ms1-worker-deploy.sh"), str(installed.parent)], check=True)
    installed_spec = importlib.util.spec_from_file_location("installed_digest_deployer", installed)
    module = importlib.util.module_from_spec(installed_spec)
    installed_spec.loader.exec_module(module)
    host = FakeHost(cfg)
    monkeypatch.setattr(module, "Host", lambda config: host)
    args = ["--config", str(cfg.state_dir.parent / "cfg.toml"), "apply"]
    host.busy_until["laptop"] = 10 ** 6
    assert module.main(args) == 75
    registry_unavailable(host, module.Failure)
    assert module.main(args) == 75  # A cached moving tag cannot bypass resolution.
    host.busy_until.clear()
    assert module.main(args + ["--image", PINNED]) == 0
    assert module.main(args + ["--image", PINNED]) == 0
    assert len([c for c in host.calls if c[:2] == ("update", "n1")]) == 1


def test_waits_for_running_agents_before_updating(cfg):
    d, host = deployer(cfg)
    admission = host.admission
    def claim_before_drain(verb, machine, generation, operation):
        if verb == "drain" and machine == "laptop":
            host.busy_until[machine] = 30
        admission(verb, machine, generation, operation)
    host.admission = claim_before_drain
    d.apply()
    assert host.now >= 30 and versions(host, "laptop") == {"0.5.1+" + NEW}


def test_a_machine_that_stays_busy_is_restored_and_deferred(cfg):
    d, host = deployer(cfg)
    host.busy_until["laptop"] = 10 ** 6
    with pytest.raises(wd.Deferred, match="laptop"):
        d.apply()
    assert not any(c[:2] == ("update", "n1") for c in host.calls)
    assert ("drain", "laptop") not in host.calls
    assert host.machines["laptop"]["control"]["desired"] == "running"
    assert versions(host, "desktop") == {"0.5.1+" + NEW}


@pytest.mark.parametrize("status", wd.BUSY_SESSIONS)
def test_a_hand_started_session_keeps_the_machine_busy(cfg, status):
    d, host = deployer(cfg)
    host.sessions_list = [{"node_id": "n1", "status": status}, {"node_id": "n2", "status": "stopped"}]
    with pytest.raises(wd.Deferred, match="laptop"):
        d.apply()
    assert versions(host, "desktop") == {"0.5.1+" + NEW}


def test_does_not_touch_admission_the_owner_already_stopped(cfg):
    d, host = deployer(cfg)
    host.machines["laptop"]["control"]["desired"] = "draining"
    d.apply()
    assert ("drain", "laptop") not in host.calls and ("start", "laptop") not in host.calls
    assert host.machines["laptop"]["control"]["desired"] == "draining"


def test_failed_update_rolls_back_and_is_not_retried(cfg):
    d, host = deployer(cfg)
    host.broken.add(NEW_INSTALLER)
    with pytest.raises(wd.Failure, match="rolled back"):
        d.apply()
    assert ("update", "n1", OLD_INSTALLER) in host.calls
    assert versions(host, "laptop") == {"0.5.1+" + OLD}
    assert host.machines["laptop"]["control"]["desired"] == "running"
    assert not any(c[:2] == ("update", "n2") for c in host.calls)  # the roll stops at the first failure
    assert host.manifest["worker_revision"] == OLD  # dashboard installs keep the working installer
    host.calls.clear()
    d.apply()
    assert [c[0] for c in host.calls] == ["pull"]


def test_failed_rollback_holds_the_machine_drained(cfg):
    d, host = deployer(cfg)
    host.broken.update({NEW_INSTALLER, OLD_INSTALLER})
    with pytest.raises(wd.Failure, match="left drained"):
        d.apply()
    assert host.machines["laptop"]["control"]["desired"] == "draining"
    state = json.loads((cfg.state_dir / "state.json").read_text())
    assert "laptop" in state["held"]
    d.release("laptop")
    assert "laptop" not in json.loads((cfg.state_dir / "state.json").read_text())["held"]


def test_stale_receiver_or_queued_check_skips_a_machine(cfg):
    d, host = deployer(cfg)
    host.receivers = {"n1": 10 ** 4, "n2": 0}
    host.jobs.append({"id": "other", "node_id": "n2", "status": "queued", "result": None})
    with pytest.raises(wd.Deferred, match="desktop"):
        d.apply()
    assert not any(c[0] == "update" for c in host.calls)


def test_no_hosted_machine_still_publishes_the_manifest(cfg):
    d, host = deployer(cfg)
    host.receivers = {}
    d.apply()
    assert host.manifest["worker_revision"] == NEW and not any(c[0] == "update" for c in host.calls)


def test_refuses_an_image_whose_worker_reports_another_revision(cfg):
    d, host = deployer(cfg)
    host.extract_worker = lambda *_: "aq-worker 0.5.1+" + OLD
    with pytest.raises(wd.Failure, match="reports"):
        d.apply()
    assert not any(c[0] == "restage" for c in host.calls)


@pytest.mark.parametrize("image_has_session_host", [True, False])
def test_publishes_the_session_host_built_with_the_worker(cfg, image_has_session_host):
    """R3 (2026-12-20): a worker rolled without its session host failed every launch with
    "guardian exited before identity". Both come from one image, or nothing is published."""
    d, host = deployer(cfg)
    builder = []

    class Docker(wd.Host):
        def run(self, argv, **_kw):
            argv = [str(a) for a in argv]
            if argv[:2] == ["docker", "create"]:
                return "container\n"
            if argv[:2] == ["docker", "cp"]:
                name = argv[2].removeprefix("container:/usr/local/bin/")
                if name == "aq-session-host" and not image_has_session_host:
                    raise wd.Failure("docker cp container:/usr/local/bin/aq-session-host exited 1: no such file")
                Path(argv[3]).write_text(name + " of " + NEW)
                return ""
            if argv[-1] == "--version":
                return "aq-worker 0.5.1+" + NEW + "\n"
            if any(a.endswith("prepare-worker-install.py") for a in argv):
                builder.append({flag: Path(argv[argv.index(flag) + 1]).read_text() for flag in ("--worker", "--session-host")})
                return json.dumps({"installer_sha256": NEW_INSTALLER, "bundle_sha256": "8" * 64, "worker_revision": NEW}) + "\n"
            return ""
    docker = Docker(cfg)
    host.extract_worker, real_restage = docker.extract_worker, docker.restage

    def restage(*args):
        host.calls.append(("restage",))
        return real_restage(*args)
    host.restage = restage
    cfg.gateway.mkdir()
    import unittest.mock
    with unittest.mock.patch.object(wd.subprocess, "run", lambda *a, **_kw: subprocess.CompletedProcess(a, 0, b"", b"")):
        if image_has_session_host:
            d.apply()
        else:
            with pytest.raises(wd.Failure, match="the image has no session host"):
                d.apply()
    if image_has_session_host:
        assert builder == [{"--worker": "aq-worker of " + NEW, "--session-host": "aq-session-host of " + NEW}]
        assert versions(host, "laptop") == {"0.5.1+" + NEW}
    else:
        assert builder == [] and not any(c[0] in ("restage", "drain", "update", "manifest") for c in host.calls)
        assert d.load()["published"] == []


def test_pruning_keeps_recent_publications_and_the_manifest():
    published = [{"installer_sha256": f"i{n}", "bundle_sha256": f"b{n}"} for n in range(4)]
    manifest = {"installer_sha256": "i0", "bundle_sha256": "b0"}
    assert wd.bundles_to_prune(published, 2, manifest) == ["i1.sh", "b1.tar.gz"]


def test_legacy_drained_state_does_not_prove_admission_ownership(cfg):
    d, host = deployer(cfg)
    state = d.load()
    state["drained"] = ["laptop"]
    d.save(state)
    host.machines["laptop"]["control"]["desired"] = "draining"
    with pytest.raises(wd.Deferred, match="admission_ownership_unknown"):
        d.restore_admission(state, "laptop")
    assert ("start", "laptop") not in host.calls


def test_publication_requires_the_gateway_to_serve_the_template_image(cfg, monkeypatch):
    """The builder is told which gateway to check, so a bundle whose template image the gateway
    does not serve is never published and no machine is told to update to it."""
    import subprocess
    cfg.gateway.mkdir()
    argv = []

    class Recording(wd.Host):
        def run(self, command, **_kw):
            argv.append([str(a) for a in command])
            return '{"installer_sha256": "i", "bundle_sha256": "b", "worker_revision": "r"}\n'
    monkeypatch.setattr(wd.subprocess, "run", lambda *a, **_kw: subprocess.CompletedProcess(a, 0, b"", b""))
    Recording(cfg).restage(NEW, cfg.gateway / "base.tar.gz", cfg.state_dir / "aq-worker", cfg.state_dir / "m.json")
    builder = argv[-1]
    assert builder[builder.index("--output") + 1] == str(cfg.gateway)
    assert builder[builder.index("--gateway-url") + 1] == "http://127.0.0.1:28443"  # the builder's default listener
    assert builder[builder.index("--nginx") + 1] == "nginx"
    # A refused publication fails the run before any machine is drained or updated.
    d, host = deployer(cfg)
    def refused(*_args):
        raise wd.Failure("prepare-worker-install.py exited 1: The install gateway does not serve 2 of the 4 paths")
    host.restage = refused
    with pytest.raises(wd.Failure, match="does not serve"):
        d.apply()
    assert not any(c[0] in ("drain", "update", "manifest") for c in host.calls)


def test_held_idle_release_preserves_stopped_custody_and_skips_busy_sibling(cfg):
    d, host = deployer(cfg)
    host.holds = {"n1": 4, "n2": 1}
    host.busy_until["desktop"] = 10 ** 6
    host.machines["laptop"]["control"]["desired"] = "draining"
    with pytest.raises(wd.Deferred, match="desktop"):
        d.apply()
    assert ("update", "n1", NEW_INSTALLER) in host.calls
    assert not any(c[:2] == ("update", "n2") for c in host.calls)
    assert host.holds == {"n1": 4, "n2": 1}
    assert host.machines["laptop"]["control"]["desired"] == "draining"
    assert host.manifest["worker_revision"] == NEW


@pytest.mark.parametrize("evidence", [None, {}, {"schema_version": 2},
    {"schema_version": 1, "compute_claims": False, "manual_sessions": 0},
    {"schema_version": 1, "compute_claims": -1, "manual_sessions": 0},
    {"schema_version": 1, "compute_claims": 0, "manual_sessions": 1}])
def test_invalid_or_busy_allocation_fails_closed(cfg, evidence):
    d, host = deployer(cfg)
    swarm = host.swarm
    def invalid():
        reply = swarm()
        reply["machines"][0]["nodes"][0]["allocation"] = evidence
        return reply
    host.swarm = invalid
    with pytest.raises(wd.Deferred, match="laptop"):
        d.apply()
    assert ("drain", "laptop") not in host.calls
    assert versions(host, "laptop") == {"0.5.1+" + OLD}


@pytest.mark.parametrize("observed", ["1970-01-01T00:00:00+00:00", "2099-01-01T00:00:00+00:00",
                                      "bad", "1970-01-01T00:16:40", None])
def test_stale_or_missing_allocation_timestamp_blocks(cfg, observed):
    d, host = deployer(cfg)
    swarm = host.swarm
    def stale():
        reply = swarm()
        reply["machines"][0]["nodes"][0]["allocation"]["observed_at"] = observed
        return reply
    host.swarm = stale
    assert not d.idle("laptop")


@pytest.mark.parametrize("occupied,expected", [(0, True), (4, False), (None, False), (False, False)])
def test_older_servers_keep_conservative_occupied_behavior(cfg, occupied, expected):
    d, host = deployer(cfg)
    swarm = host.swarm
    def legacy():
        reply = swarm()
        node = reply["machines"][0]["nodes"][0]
        del node["allocation"]
        node["slots"]["occupied"] = occupied
        return reply
    host.swarm = legacy
    assert d.idle("laptop") is expected


def test_active_agent_blocks_even_with_zero_allocation(cfg):
    d, host = deployer(cfg)
    host.machines["laptop"]["nodes"][0]["agents"] = [{"id": "active"}]
    assert not d.idle("laptop")


@pytest.mark.parametrize("change", ["claim", "session", "receiver", "generation", "stale"])
def test_post_drain_rechecks_evidence(cfg, change):
    d, host = deployer(cfg)
    admission = host.admission
    swarm = host.swarm
    def changed_swarm():
        reply = swarm()
        if change == "stale" and host.machines["laptop"]["control"]["desired"] == "draining":
            reply["machines"][0]["nodes"][0]["allocation"]["observed_at"] = "1970-01-01T00:00:00Z"
        return reply
    host.swarm = changed_swarm
    def on_drain(verb, machine, generation, operation):
        admission(verb, machine, generation, operation)
        if verb != "drain" or machine != "laptop":
            return
        if change == "claim":
            host.busy_until[machine] = 10 ** 6
            host.holds["n1"] = 1  # live claim overlaps the same hold
        elif change == "session":
            host.sessions_list = [{"node_id": "n1", "status": "pending"}]
        elif change == "receiver":
            host.receivers["n1"] = 10 ** 4
        elif change == "generation":
            host.machines[machine]["control"]["generation"] = "7"
    host.admission = on_drain
    with pytest.raises(wd.Deferred, match="laptop"):
        d.apply()
    assert ("drain", "laptop") in host.calls
    assert not any(c[:2] == ("update", "n1") for c in host.calls)


def test_standard_host_install_uses_allocation_fix(cfg, tmp_path):
    source = Path(__file__).parents[1]
    installed_bin = tmp_path / "bin"
    subprocess.run(["sh", str(source / "install-ms1-worker-deploy.sh"), str(installed_bin)], check=True)
    installed = installed_bin / "ms1-worker-deploy.py"
    assert installed.read_bytes() == (source / "ms1-worker-deploy.py").read_bytes()
    subprocess.run([str(installed), "--help"], check=True, capture_output=True)
    installed_spec = importlib.util.spec_from_file_location("installed_deployer", installed)
    module = importlib.util.module_from_spec(installed_spec)
    installed_spec.loader.exec_module(module)
    host = FakeHost(cfg)
    host.holds["n1"] = 4
    module.Deployer(cfg, host).apply()
    assert ("update", "n1", NEW_INSTALLER) in host.calls
    assert host.holds["n1"] == 4


def test_one_busy_node_blocks_its_whole_machine(cfg):
    d, host = deployer(cfg)
    host.holds["n2"] = 4
    swarm = host.swarm
    def sibling_claim():
        reply = swarm()
        reply["machines"][1]["nodes"][1]["allocation"]["compute_claims"] = 1
        return reply
    host.swarm = sibling_claim
    with pytest.raises(wd.Deferred, match="desktop"):
        d.apply()
    assert versions(host, "laptop") == {"0.5.1+" + NEW}
    assert ("drain", "desktop") not in host.calls
    assert not any(c[:2] == ("update", "n2") for c in host.calls)

@pytest.mark.parametrize("body,code,calls", [(None, 503, 3), (None, 403, 1), ({"update": True}, 503, 1)])
def test_transient_inventory_reads_have_bounded_retries(cfg, monkeypatch, body, code, calls):
    import io
    host = wd.Host(cfg)
    seen = []
    def unavailable(request, timeout):
        seen.append(request.get_method())
        raise wd.urllib.error.HTTPError(request.full_url, code, "unavailable", {}, io.BytesIO(b"temporary"))
    monkeypatch.setattr(wd.urllib.request, "urlopen", unavailable)
    monkeypatch.setattr(host, "sleep", lambda seconds: None)
    with pytest.raises(wd.Failure, match=f"HTTP {code}"):
        host.http("/api/v1/swarm", body)
    assert len(seen) == calls


def test_inventory_recovers_after_one_503(cfg, monkeypatch):
    import io
    host = wd.Host(cfg)
    responses = iter([None, io.BytesIO(b'{"data":{"machines":[]},"server_time":"now"}')])
    def request(req, timeout):
        response = next(responses)
        if response is None:
            raise wd.urllib.error.HTTPError(req.full_url, 503, "unavailable", {}, io.BytesIO())
        return response
    monkeypatch.setattr(wd.urllib.request, "urlopen", request)
    monkeypatch.setattr(host, "sleep", lambda seconds: None)
    assert host.swarm() == {"machines": [], "server_time": "now"}


@pytest.mark.parametrize("verb", ["drain", "start"])
def test_busy_rejection_uses_new_id_at_original_generation(cfg, verb):
    d, host = deployer(cfg)
    admission = host.admission
    rejected = []
    inspected = []
    operation = host.operation

    def inspect(op):
        inspected.append(op)
        return operation(op)

    def busy(action, mid, generation, op):
        if action == verb and mid == "laptop" and not rejected:
            rejected.append(op)
            host.admission_requests.append((action, mid, str(generation), op))
            host.operations[op] = {"status": "rejected", "error": {"code": "busy"}}
            raise wd.Failure("operation_unconfirmed")
        if rejected:
            assert rejected[0] in inspected  # inspect before a replacement request
        admission(action, mid, generation, op)

    host.admission, host.operation = busy, inspect
    d.apply()
    requests = [r for r in host.admission_requests if r[:2] == (verb, "laptop")]
    assert len(requests) == 2 and requests[0][3] != requests[1][3]
    assert requests[0][2] == requests[1][2] == ("5" if verb == "drain" else "6")
    receipt = d.load()["deployments"]["laptop"]
    assert receipt[verb][0]["status"] == "busy"
    assert receipt[verb][1]["status"] == "confirmed"
    assert receipt["status"] == "completed"
    assert receipt["updates"]
    assert receipt["final_control"] == {"desired": "running", "generation": "7"}


@pytest.mark.parametrize("action", ["drain", "start"])
def test_ambiguous_original_is_confirmed_on_resume_without_replacement(cfg, action):
    d, host = deployer(cfg)
    admission, operation = host.admission, host.operation
    uncertain = []

    def lost_reply(verb, mid, generation, op):
        admission(verb, mid, generation, op)
        if mid == "laptop" and verb == action:
            uncertain.append(op)
            raise wd.Failure("operation_unconfirmed")

    def pending(op):
        return {"status": "pending"} if op in uncertain else operation(op)

    host.admission, host.operation = lost_reply, pending
    with pytest.raises(wd.Deferred, match="deferred: laptop"):
        d.apply()
    if action == "drain":
        assert not any(c[:2] == ("update", "n1") for c in host.calls)
    host.operation = operation
    wd.Deployer(cfg, host).apply()
    assert len([r for r in host.admission_requests if r[:2] == (action, "laptop")]) == 1
    assert versions(host, "laptop") == {"0.5.1+" + NEW}
    assert d.load()["deployments"]["laptop"][action][0]["operation_id"] == uncertain[0]


@pytest.mark.parametrize("receipt", ["pending", "unavailable"])
@pytest.mark.parametrize("action", ["drain", "start"])
def test_missing_definite_receipt_never_replaces_operation(cfg, receipt, action):
    d, host = deployer(cfg)
    admission = host.admission

    def unconfirmed(verb, mid, generation, op):
        if mid != "laptop" or verb != action:
            return admission(verb, mid, generation, op)
        host.admission_requests.append((verb, mid, str(generation), op))
        raise wd.Failure("operation_unconfirmed")

    operation = host.operation
    def inspect(op):
        if any(r[3] == op and r[:2] == (action, "laptop") for r in host.admission_requests):
            if receipt == "unavailable":
                raise wd.Failure("journal unavailable")
            return {"status": "pending"}
        return operation(op)

    host.admission, host.operation = unconfirmed, inspect
    for _ in range(2):
        with pytest.raises(wd.Deferred):
            d.apply()
    assert len([r for r in host.admission_requests if r[:2] == (action, "laptop")]) == 1
    assert not d.load()["failed"]
    assert versions(host, "laptop") == {"0.5.1+" + (OLD if action == "drain" else NEW)}


@pytest.mark.parametrize("verb", ["drain", "start"])
@pytest.mark.parametrize("desired", ["draining", "revoked"])
def test_other_operation_advancing_generation_is_not_overridden(cfg, verb, desired):
    d, host = deployer(cfg)
    admission = host.admission

    def competing(action, mid, generation, op):
        if mid == "laptop" and action == verb:
            host.admission_requests.append((action, mid, str(generation), op))
            host.operations[op] = {"status": "rejected", "error": {"code": "busy"}}
            host.machines[mid]["control"] = {"desired": desired, "generation": str(int(generation) + 1)}
            return
        admission(action, mid, generation, op)

    host.admission = competing
    with pytest.raises(wd.Deferred):
        d.apply()
    assert len([r for r in host.admission_requests if r[:2] == (verb, "laptop")]) == 1
    assert host.machines["laptop"]["control"]["desired"] == desired
    if verb == "drain":
        assert not any(c[:2] == ("update", "n1") for c in host.calls)
        assert ("start", "laptop") not in host.calls


@pytest.mark.parametrize("verb", ["drain", "start"])
def test_busy_exhaustion_is_recoverable_and_resume_does_not_repeat_update(cfg, verb):
    d, host = deployer(cfg)
    admission = host.admission

    def busy(action, mid, generation, op):
        if mid == "laptop" and action == verb:
            host.admission_requests.append((action, mid, str(generation), op))
            host.operations[op] = {"status": "rejected", "error": {"code": "busy"}}
            raise wd.Failure("operation_unconfirmed")
        admission(action, mid, generation, op)

    host.admission = busy
    with pytest.raises(wd.Deferred):
        d.apply()
    state = d.load()
    assert state["deployments"]["laptop"]["status"] == "admission_busy_exhausted"
    assert len([r for r in host.admission_requests if r[:2] == (verb, "laptop")]) == wd.ADMISSION_ATTEMPTS
    assert not state["failed"]
    host.admission = admission
    wd.Deployer(cfg, host).apply()
    assert len([c for c in host.calls if c[:2] == ("update", "n1")]) == 1
    assert host.machines["laptop"]["control"] == {"desired": "running", "generation": "7"}


@pytest.mark.parametrize("point", ["drain", "update", "start"])
def test_process_interruption_resumes_original_operations(cfg, point):
    d, host = deployer(cfg)
    admission, request_update = host.admission, host.request_update
    class Interrupted(BaseException):
        pass

    def interrupt_admission(verb, mid, generation, op):
        admission(verb, mid, generation, op)
        if verb == point and mid == "laptop":
            raise Interrupted()

    def interrupt_update(node, operation, installer):
        request_update(node, operation, installer)
        if point == "update" and node == "n1":
            raise Interrupted()

    host.admission, host.request_update = interrupt_admission, interrupt_update
    with pytest.raises(Interrupted):
        d.apply()
    host.admission, host.request_update = admission, request_update
    wd.Deployer(cfg, host).apply()
    assert len([c for c in host.calls if c[:2] == ("update", "n1")]) == 1
    for verb in ("drain", "start"):
        assert len([r for r in host.admission_requests if r[:2] == (verb, "laptop")]) == 1
    receipt = d.load()["deployments"]["laptop"]
    assert receipt["status"] == "completed"
    assert receipt["final_control"] == {"desired": "running", "generation": "7"}


def test_revoked_host_is_left_to_operator(cfg):
    d, host = deployer(cfg)
    host.machines["laptop"]["control"]["desired"] = "revoked"
    d.apply()
    assert not any(c[0] in ("drain", "start", "update") and c[1] in ("laptop", "n1") for c in host.calls)


def test_installed_entry_point_reports_busy_as_exit_75(cfg, tmp_path, monkeypatch, capsys):
    source = Path(__file__).parents[1]
    installed = tmp_path / "bin" / "ms1-worker-deploy.py"
    subprocess.run(["sh", str(source / "install-ms1-worker-deploy.sh"), str(installed.parent)], check=True)
    installed_spec = importlib.util.spec_from_file_location("installed_busy_deployer", installed)
    module = importlib.util.module_from_spec(installed_spec)
    installed_spec.loader.exec_module(module)
    host = FakeHost(cfg)
    admission = host.admission
    def busy(verb, mid, generation, op):
        if mid == "laptop":
            host.admission_requests.append((verb, mid, str(generation), op))
            host.operations[op] = {"status": "rejected", "error": {"code": "busy"}}
            return
        admission(verb, mid, generation, op)
    host.admission = busy
    monkeypatch.setattr(module, "Host", lambda config: host)
    config_path = cfg.state_dir.parent / "cfg.toml"
    assert module.main(["--config", str(config_path), "apply"]) == 75
    assert "admission_busy_exhausted" in capsys.readouterr().out
    host.admission = admission
    assert module.main(["--config", str(config_path), "apply"]) == 0
    receipt = json.loads((cfg.state_dir / "state.json").read_text())["deployments"]["laptop"]
    assert len(receipt["drain"]) == 4
    assert len({r["operation_id"] for r in receipt["drain"]}) == 4
    assert receipt["final_control"] == {"desired": "running", "generation": "7"}
    assert receipt["updates"]


def test_host_passes_explicit_operation_id_and_inspects_journal(cfg, monkeypatch):
    host = wd.Host(cfg)
    calls = []
    def run(argv):
        calls.append(argv)
        return json.dumps({"schema_version": 1, "data": {"status": "confirmed"}})
    monkeypatch.setattr(host, "run", run)
    op = str(wd.uuid.uuid4())
    host.admission("drain", "desktop", "108", op)
    assert calls[0][-6:] == ["--expected-generation", "108", "--operation-id", op,
                            "--reason", "ms1-worker-deploy receiver update"]
    assert host.operation(op) == {"status": "confirmed"}
    assert calls[1][-3:] == ["operations", "show", op]


@pytest.mark.parametrize("disposition", ["confirmed", "rejected", "pending"])
def test_dashboard_operation_receipt(cfg, monkeypatch, disposition):
    host = wd.Host(cfg)
    operation = str(wd.uuid.uuid4())
    receipt = {"operation_id": operation, "disposition": disposition, "reason": "busy"}
    reply = {"data": {"api_version": "dashboard-actions-1", "data": receipt}}
    monkeypatch.setattr(host, "run", lambda argv: json.dumps(reply))
    result = host.operation(operation)
    assert result["status"] == disposition
    if disposition == "rejected":
        assert result["error"]["code"] == "busy"
    with pytest.raises(wd.Failure, match="mismatched"):
        host.operation(str(wd.uuid.uuid4()))


def test_resume_keeps_original_revision_when_image_tag_moves(cfg):
    d, host = deployer(cfg)
    admission = host.admission
    op = []
    def uncertain(verb, mid, generation, operation):
        admission(verb, mid, generation, operation)
        if mid == "laptop" and verb == "drain":
            op.append(operation)
    host.admission = uncertain
    inspect = host.operation
    host.operation = lambda operation: {"status": "pending"} if operation in op else inspect(operation)
    with pytest.raises(wd.Deferred):
        d.apply()
    host.operation = inspect
    newer = "c" * 40
    host.image = lambda ref: {"Id": "sha256:next", "Config": {"Labels": {wd.REVISION: newer}}}
    # Prepublished next tag: resumption must still use the original deployment's installer.
    state = d.load()
    entry = {**state["published"][0], "revision": newer, "worker_revision": newer, "installer_sha256": "3" * 64}
    state["published"].append(entry)
    d.save(state)
    host.installers["3" * 64] = newer
    d.apply()
    assert versions(host, "laptop") == {"0.5.1+" + NEW}
    assert d.load()["deployments"]["laptop"]["revision"] == NEW


def test_confirmed_original_with_later_generation_does_not_authorize_start(cfg):
    d, host = deployer(cfg)
    admission = host.admission
    def later(verb, mid, generation, operation):
        admission(verb, mid, generation, operation)
        if mid == "laptop" and verb == "drain":
            host.machines[mid]["control"]["generation"] = "7"
    host.admission = later
    with pytest.raises(wd.Deferred):
        d.apply()
    assert ("start", "laptop") not in host.calls
    assert not any(c[:2] == ("update", "n1") for c in host.calls)
    assert d.load()["deployments"]["laptop"]["final_machine"]["control"]["generation"] == "7"


@pytest.fixture
def reservation_config(cfg):
    config_path = cfg.state_dir.parent / "cfg.toml"
    with config_path.open("a") as config:
        config.write('\nreservation_machines = ["desktop", "laptop"]\nreservation_cooldown_secs = 60\n')
    return wd.Config.load(config_path)


class DispatchingHost(FakeHost):
    def __init__(self, cfg):
        super().__init__(cfg)
        self.claims = {}
        self.grants = []
        self.finishes = []
        self.update_times = []
        self.duration = 20
        self.digest = PINNED.rpartition("@")[2]
        self.dispatch()

    def release_digest(self, ref):
        return self.digest

    def dispatch(self):
        for mid in ("laptop", "desktop"):
            control = self.machines[mid]["control"]
            if mid in self.claims and self.now >= self.claims[mid][1]:
                self.finishes.append(self.claims.pop(mid)[0])
            if mid not in self.claims and control["desired"] == "running":
                attempt = f"attempt-{len(self.grants)}"
                self.claims[mid] = attempt, self.now + self.duration
                self.grants.append((mid, control["generation"], attempt))

    def swarm(self):
        self.dispatch()
        reply = super().swarm()
        for machine in reply["machines"]:
            claim = self.claims.get(machine["id"])
            for index, node in enumerate(machine["nodes"]):
                occupied = int(index == 0 and claim is not None)
                node["agents"] = [{"attempt_id": claim[0]}] if occupied else []
                node["allocation"]["compute_claims"] = occupied
                node["capability_observed_at"] = reply["server_time"]
                node["slots"] = {"total": 2, "idle": 2 - occupied, "occupied": occupied,
                                 "availability": {"state": "fresh"}}
        return reply

    def request_update(self, node, operation, installer):
        mid = next(mid for mid, machine in self.machines.items() if any(n["node"]["id"] == node for n in machine["nodes"]))
        assert mid not in self.claims
        assert self.machines[mid]["control"]["desired"] == "draining"
        spare = "laptop" if mid == "desktop" else "desktop"
        assert self.machines[spare]["control"]["desired"] == "running"
        self.update_times.append(self.now)
        super().request_update(node, operation, installer)


@pytest.fixture
def fleet(reservation_config):
    host = DispatchingHost(reservation_config)
    return wd.Deployer(reservation_config, host), host


def defer_rollout(deployer, count=1):
    for _ in range(count):
        with pytest.raises(wd.Deferred):
            deployer.apply()


def test_reservation_continuous_dispatch_keeps_spare_and_waits_for_fresh_zero(fleet):
    d, host = fleet
    original = host.claims["desktop"][0]
    swarm = host.swarm

    def delayed_zero():
        reply = swarm()
        if "desktop" not in host.claims and host.now < 40:
            desktop = next(m for m in reply["machines"] if m["id"] == "desktop")
            desktop["nodes"][0]["allocation"]["observed_at"] = "1970-01-01T00:00:00Z"
        return reply

    host.swarm = delayed_zero
    defer_rollout(d, wd.RESERVATION_DEFERRALS - 1)
    assert not host.admission_requests
    defer_rollout(d)
    assert [(r[0], r[1], r[2]) for r in host.admission_requests] == [("drain", "desktop", "5"), ("start", "desktop", "6")]
    assert original in host.finishes
    assert host.update_times == [40]
    assert versions(host, "desktop") == {"0.5.1+" + NEW}
    assert versions(host, "laptop") == {"0.5.1+" + OLD}
    assert host.manifest["worker_revision"] == NEW
    assert len([g for g in host.grants if g[:2] == ("laptop", "5")]) == 3
    assert any(g[:2] == ("desktop", "7") for g in host.grants)  # Dispatch reached the restored worker.
    rollout = d.load()["deployments"]["desktop"]
    assert rollout["updated"] and rollout["window"]["status"] == "released"
    assert rollout["window"]["owner"]["drain_operation_id"] == host.admission_requests[0][3]
    assert rollout["final_control"] == {"desired": "running", "generation": "7"}


@pytest.mark.parametrize("evidence", ["full", "stale_slots", "stale_capability", "stale_allocation", "missing_allocation", "holding"])
def test_reservation_requires_fresh_eligible_spare_slot(fleet, evidence):
    d, host = fleet
    swarm = host.swarm

    def unavailable():
        reply = swarm()
        for machine in reply["machines"]:
            for node in machine["nodes"]:
                if evidence == "full":
                    node["slots"].update(idle=0, occupied=2)
                elif evidence == "stale_slots":
                    node["slots"]["availability"]["state"] = "stale"
                elif evidence == "stale_capability":
                    node["capability_observed_at"] = "1970-01-01T00:00:00Z"
                elif evidence == "stale_allocation":
                    node["allocation"]["observed_at"] = "1970-01-01T00:00:00Z"
                elif evidence == "missing_allocation":
                    node.pop("allocation")
                else:
                    node["holding"] = [{"code": "sandbox_admission_deferred"}]
        return reply

    host.swarm = unavailable
    defer_rollout(d, wd.RESERVATION_DEFERRALS + 1)
    assert not host.admission_requests and not host.update_times


def test_reservation_two_controller_processes_share_fleet_lock(fleet, tmp_path, monkeypatch):
    d, host = fleet
    config = d.cfg.state_dir.parent / "cfg.toml"
    alias = tmp_path / "shared-state"
    alias.symlink_to(d.cfg.state_dir, target_is_directory=True)
    controller_two = tmp_path / "controller-two.toml"
    controller_two.write_text(config.read_text().replace(str(d.cfg.state_dir), str(alias)))
    monkeypatch.setattr(wd, "Host", lambda cfg: host)
    admission = host.admission
    results = []

    def compete(verb, mid, generation, operation):
        if verb == "drain":
            results.append(subprocess.run([sys.executable, wd.__file__, "--config", str(controller_two), "apply"],
                                          capture_output=True, text=True))
        admission(verb, mid, generation, operation)

    host.admission = compete
    for _ in range(wd.RESERVATION_DEFERRALS):
        assert wd.main(["--config", str(config), "apply"]) == wd.DEFERRED
    assert len(results) == 1 and results[0].returncode == wd.DEFERRED
    assert "holds the lock" in results[0].stdout
    assert [(r[0], r[1]) for r in host.admission_requests] == [("drain", "desktop"), ("start", "desktop")]


@pytest.mark.parametrize("change", ["superseded", "operator", "spare_lost", "registry_outage"])
def test_reservation_cancels_during_active_work(fleet, change):
    d, host = fleet
    sleep, digest = host.sleep, host.release_digest
    attempt = host.claims["desktop"][0]

    def changed(seconds):
        sleep(seconds)
        if change == "operator":
            host.machines["desktop"]["control"] = {"desired": "draining", "generation": "7"}
        elif change == "spare_lost":
            host.machines["laptop"]["state"] = "offline"
        elif change == "superseded":
            host.digest = "sha256:" + "e" * 64

    def unavailable(ref):
        if change == "registry_outage" and host.now > 0:
            raise wd.Failure("registry unavailable")
        return digest(ref)

    host.sleep, host.release_digest = changed, unavailable
    defer_rollout(d, wd.RESERVATION_DEFERRALS)
    assert host.now == d.cfg.poll_secs
    assert host.claims["desktop"][0] == attempt and not host.update_times
    assert host.machines["desktop"]["control"] == {"desired": "draining" if change == "operator" else "running", "generation": "7"}
    assert len([r for r in host.admission_requests if r[0] == "start"]) == (0 if change == "operator" else 1)
    window = d.load()["deployments"]["desktop"]["window"]
    expected = {"superseded": "release superseded", "operator": "admission_generation_changed",
                "spare_lost": "spare capacity unavailable", "registry_outage": "registry unavailable"}
    assert expected[change] in window["reason"]


def test_reserved_drain_needs_its_own_confirmed_operation(fleet):
    d, host = fleet

    def competing(verb, mid, generation, operation):
        assert verb == "drain"
        host.admission_requests.append((verb, mid, str(generation), operation))
        host.operations[operation] = {"status": "rejected", "error": {"code": "stale_generation"}}
        host.machines[mid]["control"] = {"desired": "draining", "generation": "6"}

    host.admission = competing
    defer_rollout(d, wd.RESERVATION_DEFERRALS)
    assert len(host.admission_requests) == 1 and not host.update_times
    assert host.machines["desktop"]["control"] == {"desired": "draining", "generation": "6"}
    assert d.load()["deployments"]["desktop"]["window"]["owner"]["drain_operation_id"] is None


def test_reservation_expiry_includes_slow_idle_read(fleet):
    d, host = fleet
    swarm = host.swarm

    def slow_after_claim_finishes():
        reply = swarm()
        if "desktop" not in host.claims and host.now < d.cfg.drain_timeout_secs:
            host.sleep(d.cfg.drain_timeout_secs)
        return reply

    host.swarm = slow_after_claim_finishes
    defer_rollout(d, wd.RESERVATION_DEFERRALS)
    assert not host.update_times
    assert host.machines["desktop"]["control"]["desired"] == "running"
    assert d.load()["deployments"]["desktop"]["window"]["reason"] == "reservation_expired"


def test_reservation_http_budget_limits_the_entire_inventory_read(cfg, monkeypatch):
    host = wd.Host(cfg)

    class StalledResponse:
        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return False

        def read(self):
            wd.signal.raise_signal(wd.signal.SIGALRM)
            pytest.fail("inventory read exceeded its deadline")

    def urlopen(request, timeout):
        assert 0 < timeout <= 5
        return StalledResponse()

    monkeypatch.setattr(wd.urllib.request, "urlopen", urlopen)
    handler = wd.signal.getsignal(wd.signal.SIGALRM)
    with host.until(host.wall() + 5), pytest.raises(wd.Deferred, match="reservation_expired"):
        host.swarm()
    assert wd.signal.getsignal(wd.signal.SIGALRM) == handler


def test_reservation_recovers_queued_update_before_restoring_admission(fleet):
    d, host = fleet
    request = host.request_update

    class Interrupted(BaseException):
        pass

    def queued(node, operation, installer):
        host.jobs.append({"id": operation, "node_id": node, "status": "queued"})
        raise Interrupted()

    host.request_update = queued
    defer_rollout(d, wd.RESERVATION_DEFERRALS - 1)
    with pytest.raises(Interrupted):
        d.apply()
    rollout = d.load()["deployments"]["desktop"]
    operation = rollout["updates"][0]
    host.sleep(d.cfg.drain_timeout_secs)
    restarted = wd.Deployer(d.cfg, host)
    with pytest.raises(wd.Deferred, match="update still in flight"):
        restarted.reconcile()
    assert host.machines["desktop"]["control"] == {"desired": "draining", "generation": "6"}
    host.jobs.clear()
    request(rollout["node"], operation, NEW_INSTALLER)  # Receiver completed the original queued job.
    restarted.reconcile()
    assert restarted.load()["deployments"]["desktop"]["updated"]
    assert host.machines["desktop"]["control"] == {"desired": "running", "generation": "7"}
    assert len(host.update_times) == 1


@pytest.mark.parametrize("lost_start_reply", [False, True])
def test_reservation_restart_during_cleanup_and_cooldown(fleet, lost_start_reply):
    d, host = fleet
    host.duration = 10_000
    host.claims.clear()
    host.dispatch()
    original = host.claims["desktop"][0]
    swarm, admission = host.swarm, host.admission
    outage = True

    def unavailable():
        if outage and host.now >= d.cfg.drain_timeout_secs:
            raise wd.Failure("swarm HTTP 503")
        return swarm()

    class Interrupted(BaseException):
        pass

    def lost_reply(verb, mid, generation, operation):
        admission(verb, mid, generation, operation)
        if verb == "start":
            raise Interrupted()

    if lost_start_reply:
        host.admission = lost_reply
    else:
        host.swarm = unavailable
    defer_rollout(d, wd.RESERVATION_DEFERRALS - 1)
    if lost_start_reply:
        with pytest.raises(Interrupted):
            d.apply()
    else:
        with pytest.raises(wd.Deferred, match="cleanup pending.*503"):
            d.apply()
    before = d.load()["deployments"]["desktop"]
    assert before["phase"] == "restoring" and before["window"]["reason"] == "reservation_expired"
    restarted = wd.Deployer(d.cfg, host)
    if not lost_start_reply:
        with pytest.raises(wd.Deferred, match="503"):
            restarted.reconcile()
        outage = False
    host.admission = admission
    restarted.reconcile()
    restarted.reconcile()
    assert host.claims["desktop"][0] == original and not host.update_times
    assert [(r[0], r[1], r[2]) for r in host.admission_requests] == [("drain", "desktop", "5"), ("start", "desktop", "6")]
    assert restarted.load()["reservation_cooldown_until"] == host.wall() + d.cfg.reservation_cooldown_secs
    defer_rollout(restarted, wd.RESERVATION_DEFERRALS + 1)
    assert len(host.admission_requests) == 2
    host.sleep(d.cfg.reservation_cooldown_secs)
    defer_rollout(restarted, wd.RESERVATION_DEFERRALS)
    assert [(r[0], r[2]) for r in host.admission_requests[2:]] == [("drain", "7"), ("start", "8")]


ATTEMPTS = [{"id": f"attempt-{n}"} for n in range(4)]


@pytest.fixture
def expired_window(cfg, monkeypatch):
    """Dec 7: the laptop gains four claims after its drain; the window expires while /api/v1/swarm
    answers 503, so cleanup cannot read the machine and the process exits leaving it draining."""
    d, host = deployer(cfg)
    host.receivers = {"n1": 0}
    host.machines["operator"]["control"] = {"desired": "draining", "generation": "3"}  # unrelated operator drain
    admission, swarm = host.admission, host.swarm
    host.outage, host.outage_reads, host.window_before_outage = None, 0, None

    def claim(verb, mid, generation, op):
        admission(verb, mid, generation, op)
        if verb == "drain" and mid == "laptop":
            host.busy_until["laptop"] = 10 ** 6
            host.machines["laptop"]["nodes"][0]["agents"] = [dict(a) for a in ATTEMPTS]

    http_host = wd.Host(cfg)
    http_host.sleep = host.sleep

    def swarm_response(request, timeout):
        assert request.full_url == cfg.origin + "/api/v1/swarm"
        laptop = host.machines["laptop"]["control"]
        if host.outage is None and host.now >= cfg.drain_timeout_secs and laptop["desired"] == "draining":
            host.outage = True
            host.window_before_outage = json.loads((cfg.state_dir / "state.json").read_text())["deployments"]["laptop"]["window"]
        if host.outage:
            host.outage_reads += 1
            raise wd.urllib.error.HTTPError(request.full_url, 503, "unavailable", {},
                                           io.BytesIO(b"temporarily unavailable"))
        reply = swarm()
        if host.now < host.busy_until.get("laptop", -1):
            node = reply["machines"][0]["nodes"][0]
            node["allocation"]["compute_claims"] = node["slots"]["occupied"] = len(ATTEMPTS)
        return io.BytesIO(json.dumps({"data": {"machines": reply["machines"]},
                                      "server_time": reply["server_time"]}).encode())

    monkeypatch.setattr(wd.urllib.request, "urlopen", swarm_response)
    host.admission, host.swarm = claim, http_host.swarm
    with pytest.raises(wd.Failure, match="HTTP 503"):
        d.apply()
    assert host.machines["laptop"]["control"] == {"desired": "draining", "generation": "6"}
    assert host.outage_reads == 9  # three each for idle polling, cleanup and the manifest check
    state = d.load()
    assert not state["failed"]  # an outage during cleanup is not a failed revision
    window = state["deployments"]["laptop"]["window"]
    assert window == {**host.window_before_outage, "history": window["history"], "reason": window["reason"]}
    assert window["reason"] == "evidence_unavailable (/api/v1/swarm: HTTP 503 temporarily unavailable)"
    drain = state["deployments"]["laptop"]["drain"][0]["operation_id"]
    assert window["machine"] == "laptop" and window["status"] == "open" and window["generation"] == "6"
    assert window["owner"] == {"controller": "ms1-worker-deploy", "revision": NEW, "drain_operation_id": drain}
    assert window["deadline"] == host.wall() - host.now + cfg.drain_timeout_secs
    return d, host


def starts(host, mid="laptop"):
    return [r for r in host.admission_requests if r[:2] == ("start", mid)]


def test_window_expired_during_outage_is_released_once_after_restart(cfg, expired_window, monkeypatch):
    d, host = expired_window
    monkeypatch.setattr(wd, "Host", lambda config: host)
    args = ["--config", str(cfg.state_dir.parent / "cfg.toml"), "apply"]
    # Restart while the API is still down: the reason is recorded and nothing is sent.
    assert wd.main(args) == 1
    window = d.load()["deployments"]["laptop"]["window"]
    assert window["status"] == "open" and window["reason"].startswith("evidence_unavailable")
    assert not starts(host)
    # The API recovers; the next supervised run lifts exactly the rollout's drain.
    host.outage = False
    assert wd.main(args) == wd.DEFERRED  # still four claims: no update
    assert len(starts(host)) == 1 and starts(host)[0][2] == "6"
    assert host.machines["laptop"]["control"] == {"desired": "running", "generation": "7"}
    assert host.machines["laptop"]["nodes"][0]["agents"] == ATTEMPTS  # attempts keep their IDs
    assert not any(c[:2] == ("update", "n1") for c in host.calls)
    assert host.machines["operator"]["control"] == {"desired": "draining", "generation": "3"}
    rollout = d.load()["deployments"]["laptop"]
    window = rollout["window"]
    assert rollout["status"] == "completed" and window["status"] == "released" and window["reason"] is None
    assert [h["result"] for h in window["history"]] == ["open", "kept", "kept", "released"]
    assert window["released"]["control"] == {"desired": "running", "generation": "7"}
    observed = window["released"]["capacity"]["n1"]
    assert observed["health"] == "online" and observed["occupied"] == observed["allocation"]["compute_claims"] == 4
    assert observed["agents"] == [a["id"] for a in ATTEMPTS]
    # Duplicate reconciliation never sends a second start.
    for _ in range(2):
        with pytest.raises(wd.Deferred, match="deferred: laptop"):
            wd.Deployer(cfg, host).apply()
        wd.Deployer(cfg, host).reconcile()
    assert len(starts(host)) == 1


@pytest.mark.parametrize("desired", ["running", "draining"])
def test_window_with_newer_operator_generation_is_not_released(cfg, expired_window, desired):
    d, host = expired_window
    host.outage = False
    host.machines["laptop"]["control"] = {"desired": desired, "generation": "7"}  # operator acted at 10:46
    with pytest.raises(wd.Deferred, match="deferred: laptop"):
        wd.Deployer(cfg, host).apply()
    wd.Deployer(cfg, host).reconcile()
    assert not starts(host)
    assert host.machines["laptop"]["control"] == {"desired": desired, "generation": "7"}
    assert host.machines["laptop"]["nodes"][0]["agents"] == ATTEMPTS
    rollout = d.load()["deployments"]["laptop"]
    assert rollout["status"] == rollout["window"]["status"] == "superseded"
    assert rollout["window"]["reason"].startswith(
        f"operator_generation_changed (window drained at generation 6; now {desired} at generation 7)")


def test_operator_action_between_read_and_start_supersedes_window(cfg, expired_window):
    d, host = expired_window
    host.outage = False

    def newer_operator_drain(verb, mid, generation, op):
        assert (verb, mid, generation) == ("start", "laptop", "6")
        host.admission_requests.append((verb, mid, generation, op))
        host.machines[mid]["control"] = {"desired": "draining", "generation": "7"}
        host.operations[op] = {"status": "rejected", "error": {"code": "conflict"}}

    host.admission = newer_operator_drain
    wd.Deployer(cfg, host).reconcile()
    wd.Deployer(cfg, host).reconcile()
    rollout = d.load()["deployments"]["laptop"]
    assert rollout["window"]["status"] == "superseded"
    assert rollout["window"]["reason"].startswith("operator_generation_changed")
    assert len(starts(host)) == 1 and ("start", "laptop") not in host.calls
    assert host.machines["laptop"]["control"] == {"desired": "draining", "generation": "7"}


def test_window_with_missing_drain_receipt_stays_drained(cfg, expired_window):
    d, host = expired_window
    host.outage = False
    state = d.load()
    del state["deployments"]["laptop"]["drain"][-1]["receipt"]
    d.save(state)
    with pytest.raises(wd.Deferred, match="admission_ownership_unknown"):
        wd.Deployer(cfg, host).apply()
    assert not starts(host)
    assert d.load()["deployments"]["laptop"]["window"]["status"] == "open"


def test_expired_confirmed_window_recovers_before_image_resolution(cfg):
    d, host = deployer(cfg)
    idle = d.idle

    def interrupt_after_confirmation(mid, control=None):
        if control is not None:
            raise SystemExit(1)
        return idle(mid)

    d.idle = interrupt_after_confirmation
    with pytest.raises(SystemExit):
        d.apply()
    rollout = d.load()["deployments"]["laptop"]
    assert rollout["window"]["status"] == "open" and "phase" not in rollout
    wd.Deployer(cfg, host).reconcile()
    assert not starts(host)
    host.now += cfg.drain_timeout_secs
    registry_unavailable(host)
    with pytest.raises(wd.Deferred, match="registry resolution failed"):
        wd.Deployer(cfg, host).apply()
    assert len(starts(host)) == 1
    assert d.load()["deployments"]["laptop"]["window"]["status"] == "released"


def test_window_under_deployer_hold_is_kept_until_release(cfg):
    d, host = deployer(cfg)
    host.receivers = {"n1": 0}
    host.broken.update({NEW_INSTALLER, OLD_INSTALLER})
    with pytest.raises(wd.Failure, match="left drained"):
        d.apply()
    host.now += cfg.drain_timeout_secs + 1
    with pytest.raises(wd.Deferred, match="laptop: deployer_hold"):
        wd.Deployer(cfg, host).apply()
    with pytest.raises(wd.Deferred, match="deployer_hold"):
        wd.Deployer(cfg, host).reconcile()
    assert not starts(host)
    assert host.machines["laptop"]["control"] == {"desired": "draining", "generation": "6"}
    d.release("laptop")
    wd.Deployer(cfg, host).apply()  # the revision stays failed; only the window is closed
    assert len(starts(host)) == 1
    assert host.machines["laptop"]["control"] == {"desired": "running", "generation": "7"}
    assert d.load()["deployments"]["laptop"]["window"]["status"] == "released"


def test_lost_start_reply_during_reconciliation_is_inspected_not_repeated(cfg, expired_window, monkeypatch):
    d, host = expired_window
    host.outage = False
    admission, operation = host.admission, host.operation
    lost = []

    def lost_reply(verb, mid, generation, op):
        admission(verb, mid, generation, op)
        if verb == "start":
            lost.append(op)
            raise wd.Failure("operation_unconfirmed")

    host.admission = lost_reply
    host.operation = lambda op: {"status": "pending"} if op in lost else operation(op)
    monkeypatch.setattr(wd, "Host", lambda config: host)
    config = ["--config", str(cfg.state_dir.parent / "cfg.toml")]
    assert wd.main([*config, "reconcile"]) == wd.DEFERRED
    assert d.load()["deployments"]["laptop"]["window"]["reason"].startswith("admission_pending")
    host.operation = operation
    assert wd.main([*config, "reconcile"]) == 0
    assert wd.main([*config, "reconcile"]) == 0
    assert len(starts(host)) == 1 and starts(host)[0][3] == lost[0]
    assert d.load()["deployments"]["laptop"]["window"]["status"] == "released"


def test_window_saved_before_an_unconfirmed_drain_is_recovered(cfg):
    """The process exits between the drain request and its receipt; claims arrive meanwhile."""
    d, host = deployer(cfg)
    host.receivers = {"n1": 0}
    admission, operation = host.admission, host.operation
    unconfirmed = []

    def lost_drain(verb, mid, generation, op):
        admission(verb, mid, generation, op)
        if verb == "drain":
            unconfirmed.append(op)
            host.busy_until["laptop"] = 10 ** 6
            host.machines["laptop"]["nodes"][0]["agents"] = [dict(a) for a in ATTEMPTS]
            raise wd.Failure("operation_unconfirmed")

    host.admission = lost_drain
    host.operation = lambda op: {"status": "pending"} if op in unconfirmed else operation(op)
    with pytest.raises(wd.Deferred, match="deferred: laptop"):
        d.apply()
    window = d.load()["deployments"]["laptop"]["window"]
    assert window["status"] == "requested" and window["generation"] == "6"
    host.now += cfg.drain_timeout_secs
    with pytest.raises(wd.Deferred, match="drain_unconfirmed"):
        wd.Deployer(cfg, host).reconcile()
    host.operation = operation
    with pytest.raises(wd.Deferred, match="deferred: laptop"):
        wd.Deployer(cfg, host).apply()
    assert len([r for r in host.admission_requests if r[:2] == ("drain", "laptop")]) == 1
    assert len(starts(host)) == 1
    assert host.machines["laptop"]["control"] == {"desired": "running", "generation": "7"}
    assert host.machines["laptop"]["nodes"][0]["agents"] == ATTEMPTS
    window = d.load()["deployments"]["laptop"]["window"]
    assert window["status"] == "released" and window["owner"]["drain_operation_id"] == unconfirmed[0]


# ------------------------------------------------- Dec 7: diagnostics disconnect during an update

DIAGNOSTICS, SWARM = "/api/worker-diagnostics", "/api/v1/swarm"


def disconnect(host, loss, sent):
    """Lose the connection at one point of the laptop's receiver update."""
    request = host.request_update

    def lost(node, operation, installer):
        sent.append((node, operation, installer))
        if loss == "request" and len(sent) == 1:  # reset before the server accepted it
            host.calls.append(("update", node, installer))
            raise host.unavailable(f"{DIAGNOSTICS}/{node}: <urlopen error [Errno 104] Connection reset by peer>")
        request(node, operation, installer)
        if installer != NEW_INSTALLER or len(sent) > 1:
            return
        if loss == "reply":  # accepted, then the reply was lost
            raise host.unavailable(f"{DIAGNOSTICS}/{node}: RemoteDisconnected('Remote end closed connection')")
        host.down.add({"polling": DIAGNOSTICS, "inventory": SWARM}[loss])
    host.request_update = lost
    return request


def laptop_only(cfg):
    d, host = deployer(cfg)
    host.receivers = {"n1": 0}
    return d, host


def assert_kept_drained(d, host, reason="receiver_update_in_flight"):
    state = d.load()
    rollout = state["deployments"]["laptop"]
    assert host.machines["laptop"]["control"] == {"desired": "draining", "generation": "6"}
    assert not starts(host) and not state["failed"] and not state["held"]
    assert rollout["window"]["status"] == "open" and rollout["window"]["reason"].startswith(reason)
    return rollout


@pytest.mark.parametrize("loss", ["request", "reply", "polling", "inventory"])
def test_transport_loss_resumes_the_installer_operation_without_rollback(cfg, monkeypatch, loss):
    d, host = laptop_only(cfg)
    sent = []
    disconnect(host, loss, sent)
    monkeypatch.setattr(wd, "Host", lambda config: host)
    args = ["--config", str(cfg.state_dir.parent / "cfg.toml")]
    # The swarm outage also fails the final manifest read; a reset diagnostics feed defers.
    assert wd.main([*args, "apply"]) == (1 if loss == "inventory" else wd.DEFERRED)
    rollout = assert_kept_drained(d, host)
    operation = sent[0][1]
    assert rollout["updates"] == [operation] and operation in rollout["pending"]
    assert d.load()["requests"] == {f"n1/{NEW_INSTALLER}": operation}
    # Restart while the server still resets: the outcome stays unknown, nothing new is sent.
    host.down.add(DIAGNOSTICS)
    assert wd.main([*args, "reconcile"]) == wd.DEFERRED
    assert_kept_drained(d, host)
    assert len(sent) == 1
    host.down.clear()
    assert wd.main([*args, "reconcile"]) == 0
    assert wd.main([*args, "reconcile"]) == 0
    assert wd.main([*args, "apply"]) == 0
    assert {op for _, op, _ in sent} == {operation}  # only ever the journaled operation ID
    assert host.installs == [("n1", operation, NEW_INSTALLER)]  # installed once, never rolled back
    assert not any(c == ("update", "n1", OLD_INSTALLER) for c in host.calls)
    assert [s[2] for s in starts(host)] == ["6"]
    assert host.machines["laptop"]["control"] == {"desired": "running", "generation": "7"}
    state = d.load()
    rollout = state["deployments"]["laptop"]
    assert rollout["updated"] and "pending" not in rollout and not state["requests"] and not state["failed"]
    assert rollout["window"]["status"] == "released" and rollout["status"] == "completed"
    assert versions(host, "laptop") == {"0.5.1+" + NEW}


def test_supervisor_entry_point_closes_the_window_and_excludes_overlapping_runs(cfg, tmp_path, monkeypatch, capsys):
    source = Path(__file__).parents[1]
    installed = tmp_path / "bin" / "ms1-worker-deploy.py"
    subprocess.run(["sh", str(source / "install-ms1-worker-deploy.sh"), str(installed.parent)], check=True)
    installed_spec = importlib.util.spec_from_file_location("installed_recovery_deployer", installed)
    module = importlib.util.module_from_spec(installed_spec)
    installed_spec.loader.exec_module(module)
    host = FakeHost(cfg)
    host.receivers, host.unavailable = {"n1": 0}, module.Unavailable
    monkeypatch.setattr(module, "Host", lambda config: host)
    args = ["--config", str(cfg.state_dir.parent / "cfg.toml")]
    sent, overlapping = [], []
    disconnect(host, "polling", sent)
    diagnostics = host.diagnostics

    def polled_during_outage():
        if DIAGNOSTICS in host.down and not overlapping:
            overlapping.extend([module.main([*args, "apply"]), module.main([*args, "reconcile"])])
        return diagnostics()

    host.diagnostics = polled_during_outage
    assert module.main([*args, "apply"]) == module.DEFERRED
    assert overlapping == [module.DEFERRED, module.DEFERRED]
    assert capsys.readouterr().out.count("holds the lock") == 2
    assert len(sent) == 1 and len(host.installs) == 1
    window = json.loads((cfg.state_dir / "state.json").read_text())["deployments"]["laptop"]["window"]
    assert window["reason"].startswith(f"receiver_update_in_flight (receiver_update_unconfirmed ({sent[0][1]}")
    host.now += cfg.drain_timeout_secs  # the window expires while the outcome is unknown
    host.down.clear()
    assert module.main([*args, "reconcile"]) == 0
    assert module.main([*args, "apply"]) == 0
    assert len(sent) == 1 and len(host.installs) == 1 and [s[2] for s in starts(host)] == ["6"]
    rollout = json.loads((cfg.state_dir / "state.json").read_text())["deployments"]["laptop"]
    assert rollout["window"]["status"] == "released"
    assert rollout["final_control"] == {"desired": "running", "generation": "7"}


@pytest.mark.parametrize("evidence", ["node", "installer", "stale_inventory"])
def test_recovery_requires_exact_node_installer_and_fresh_inventory(cfg, evidence):
    d, host = laptop_only(cfg)
    sent = []
    disconnect(host, "polling", sent)
    with pytest.raises(wd.Deferred):
        d.apply()
    job = host.ledger[sent[0][1]]
    node = host.machines["laptop"]["nodes"][0]
    fresh_at = node["capability_observed_at"]
    if evidence == "node":
        job["node_id"] = "n2"
    elif evidence == "installer":
        job["result"]["details"]["installer_sha256"] = "3" * 64
    else:
        node["capability_observed_at"] = "1970-01-01T00:00:00+00:00"  # before the request
    host.down.clear()
    with pytest.raises(wd.Deferred, match="receiver_update_in_flight"):
        wd.Deployer(cfg, host).reconcile()
    reason = assert_kept_drained(d, host)["window"]["reason"]
    assert ("receiver_update_pending" if evidence == "stale_inventory" else "identity_mismatch") in reason
    assert host.installs == [("n1", sent[0][1], NEW_INSTALLER)] and len(sent) == 1
    job["node_id"] = "n1"
    job["result"]["details"]["installer_sha256"] = NEW_INSTALLER
    node["capability_observed_at"] = fresh_at
    wd.Deployer(cfg, host).reconcile()
    assert [s[2] for s in starts(host)] == ["6"] and len(host.installs) == 1


def test_job_dropped_from_the_feed_is_replayed_under_its_operation_id(cfg):
    d, host = laptop_only(cfg)
    sent = []
    disconnect(host, "polling", sent)
    with pytest.raises(wd.Deferred):
        d.apply()
    host.down.clear()
    host.jobs.clear()  # the server restarted; the feed no longer lists the completed job
    wd.Deployer(cfg, host).reconcile()
    assert [op for _, op, _ in sent] == [sent[0][1]] * 2
    assert len(host.installs) == 1 and [s[2] for s in starts(host)] == ["6"]


def test_expired_window_with_running_job_stays_drained_until_verified(cfg):
    d, host = laptop_only(cfg)
    request = host.request_update
    running = []

    def accepted(node, operation, installer):
        running.append((node, operation, installer))
        host.calls.append(("update", node, installer))
        host.jobs.append({"id": operation, "node_id": node, "status": "running", "result": None})

    host.request_update = accepted
    with pytest.raises(wd.Deferred, match="deferred: laptop"):
        d.apply()
    assert "receiver_update_pending" in assert_kept_drained(d, host)["window"]["reason"]
    host.now += cfg.drain_timeout_secs
    for _ in range(2):
        with pytest.raises(wd.Deferred, match="receiver_update_in_flight.*receiver_update_pending"):
            wd.Deployer(cfg, host).reconcile()
    assert_kept_drained(d, host)
    host.jobs.clear()
    request(*running[0])  # the receiver finishes the original job
    wd.Deployer(cfg, host).reconcile()
    assert len(running) == 1 and len(host.installs) == 1 and [s[2] for s in starts(host)] == ["6"]
    assert d.load()["deployments"]["laptop"]["window"]["status"] == "released"


def test_unanswered_reads_are_bounded_per_run(cfg):
    d, host = laptop_only(cfg)
    sent = []
    disconnect(host, "polling", sent)
    reads = []
    diagnostics = host.diagnostics

    def counted():
        reads.append(DIAGNOSTICS in host.down)
        return diagnostics()

    host.diagnostics = counted
    with pytest.raises(wd.Deferred):
        d.apply()
    assert reads.count(True) == wd.UPDATE_READ_ATTEMPTS
    reads.clear()
    with pytest.raises(wd.Deferred, match="receiver_update_in_flight.*receiver_update_unconfirmed"):
        wd.Deployer(cfg, host).reconcile()  # the first read of a journaled operation fails: defer
    assert reads == [True] and len(sent) == 1


def test_failure_proven_after_disconnect_is_rolled_back_once(cfg):
    d, host = laptop_only(cfg)
    host.broken.add(NEW_INSTALLER)
    sent = []
    disconnect(host, "polling", sent)
    with pytest.raises(wd.Deferred):
        d.apply()
    assert_kept_drained(d, host)
    assert [i[2] for i in host.installs] == [NEW_INSTALLER]  # unknown outcome: no rollback yet
    host.down.clear()
    wd.Deployer(cfg, host).reconcile()
    assert [i[2] for i in host.installs] == [NEW_INSTALLER, OLD_INSTALLER]
    assert versions(host, "laptop") == {"0.5.1+" + OLD}
    assert [s[2] for s in starts(host)] == ["6"]
    state = d.load()
    assert "rolled back" in state["failed"][NEW] and state["deployments"]["laptop"]["rolled_back"]
    host.calls.clear()
    wd.Deployer(cfg, host).apply()  # the failed revision is not retried
    assert [c[0] for c in host.calls] == ["pull"]


def test_unknown_rollback_outcome_is_inspected_after_restart(cfg):
    d, host = laptop_only(cfg)
    host.broken.add(NEW_INSTALLER)
    request = host.request_update

    def rollback_reply_lost(node, operation, installer):
        request(node, operation, installer)
        if installer == OLD_INSTALLER and len(host.installs) == 2:
            raise wd.Unavailable(f"{DIAGNOSTICS}/{node}: <urlopen error timed out>")

    host.request_update = rollback_reply_lost
    with pytest.raises(wd.Deferred, match="laptop"):
        d.apply()
    rollout = assert_kept_drained(d, host)
    assert rollout["update_error"] and not rollout.get("rolled_back")
    restarted = wd.Deployer(cfg, host)
    restarted.reconcile()
    assert [i[2] for i in host.installs] == [NEW_INSTALLER, OLD_INSTALLER]
    assert len([c for c in host.calls if c[0] == "update"]) == 2
    assert [s[2] for s in starts(host)] == ["6"] and "laptop" not in d.load()["held"]
    assert "rolled back" in d.load()["failed"][NEW]


@pytest.mark.parametrize("control", ["operator_drain", "later_generation", "proven_failure_after_operator",
                                     "initial_drain", "quarantine"])
def test_unknown_outcome_preserves_operator_initial_drain_and_quarantine(cfg, control):
    d, host = laptop_only(cfg)
    if control == "initial_drain":
        host.machines["laptop"]["control"] = {"desired": "draining", "generation": "5"}
    if control == "proven_failure_after_operator":
        host.broken.add(NEW_INSTALLER)
    if control == "quarantine":
        host.broken.update({NEW_INSTALLER, OLD_INSTALLER})
    sent = []
    disconnect(host, "polling", sent)
    with pytest.raises(wd.Deferred, match="laptop"):
        d.apply()
    host.down.clear()
    operator = {"operator_drain": {"desired": "draining", "generation": "7"},
                "later_generation": {"desired": "running", "generation": "7"},
                "proven_failure_after_operator": {"desired": "running", "generation": "7"}}.get(control)
    if operator is not None:
        host.machines["laptop"]["control"] = dict(operator)
        wd.Deployer(cfg, host).reconcile()
        rollout = d.load()["deployments"]["laptop"]
        assert rollout["window"]["status"] == "superseded" and not starts(host)
        assert host.machines["laptop"]["control"] == operator
        assert [i[2] for i in host.installs] == [NEW_INSTALLER]  # no rollback under the operator's generation
        assert bool(d.load()["failed"]) == (control == "proven_failure_after_operator")
    elif control == "initial_drain":
        wd.Deployer(cfg, host).apply()
        assert not host.admission_requests and len(host.installs) == 1
        assert host.machines["laptop"]["control"] == {"desired": "draining", "generation": "5"}
        assert d.load()["deployments"]["laptop"]["status"] == "completed"
    else:
        with pytest.raises(wd.Deferred, match="deployer_hold"):
            wd.Deployer(cfg, host).reconcile()
        with pytest.raises(wd.Deferred, match="deployer_hold"):
            wd.Deployer(cfg, host).reconcile()
        assert [i[2] for i in host.installs] == [NEW_INSTALLER, OLD_INSTALLER] and not starts(host)
        assert host.machines["laptop"]["control"] == {"desired": "draining", "generation": "6"}
        d.release("laptop")
        wd.Deployer(cfg, host).reconcile()
        assert [s[2] for s in starts(host)] == ["6"] and len(host.installs) == 2
    assert len([s for s in sent if s[2] == NEW_INSTALLER]) == 1


@pytest.mark.parametrize("failure", [ConnectionResetError(104, "Connection reset by peer"),
                                     wd.http.client.RemoteDisconnected("closed"),
                                     wd.http.client.IncompleteRead(b"{"), "500", "truncated_json"])
def test_transport_loss_is_unavailable_not_a_verdict(cfg, monkeypatch, failure):
    host = wd.Host(cfg)

    def urlopen(request, timeout):
        if failure == "500":
            raise wd.urllib.error.HTTPError(request.full_url, 500, "error", {}, io.BytesIO(b"thread overflowed its stack"))
        if failure == "truncated_json":
            return io.BytesIO(b'{"jobs": [')
        raise failure

    monkeypatch.setattr(wd.urllib.request, "urlopen", urlopen)
    with pytest.raises(wd.Unavailable):
        host.diagnostics()
    with pytest.raises(wd.Unavailable):
        host.request_update("n1", "op", NEW_INSTALLER)


@pytest.mark.parametrize("features", [None, [], ["held_slot_diagnosis_v1"]])
def test_local_or_legacy_receiver_is_left_to_operator_before_drain(cfg, features, capsys):
    d, host = laptop_only(cfg)
    diagnostics = host.diagnostics

    def local_only():
        data = diagnostics()
        for receiver in data["receivers"]:
            if features is None:
                receiver.pop("features")
            else:
                receiver["features"] = features
        return data

    host.diagnostics = local_only
    d.apply()
    assert not any(c[0] in ("drain", "update", "start") for c in host.calls)
    assert "enrolled service operator" in capsys.readouterr().out


def test_local_and_hosted_receivers_on_same_node_can_update(cfg):
    d, host = laptop_only(cfg)
    diagnostics = host.diagnostics

    def both():
        data = diagnostics()
        data["receivers"].insert(0, {"node_id": "n1", "seen_at_ms": data["server_time_ms"],
                                     "features": ["held_slot_diagnosis_v1"], "receiver_id": "local_diagnosis"})
        return data

    host.diagnostics = both
    d.apply()
    assert versions(host, "laptop") == {"0.5.1+" + NEW}
    assert [s[2] for s in starts(host)] == ["6"]


@pytest.mark.parametrize("evidence", ["unsupported", "new_operator", "wrong_node", "wrong_installer", "wrong_kind", "different_error"])
def test_completed_legacy_unsupported_recovery_is_scoped_and_never_replayed(cfg, evidence):
    d, host = laptop_only(cfg)
    sent = []
    disconnect(host, "polling", sent)
    with pytest.raises(wd.Deferred):
        d.apply()
    job = host.ledger[sent[0][1]]
    job["result"] = {"ok": False, "phase": "receiver",
                     "error": "This receiver does not support the requested check."}
    if evidence == "wrong_node":
        job["node_id"] = "n2"
    elif evidence == "wrong_installer":
        job["result"]["details"] = {"installer_sha256": OLD_INSTALLER}
    elif evidence == "wrong_kind":
        job["kind"] = "sandbox_startup_v1"
    elif evidence == "different_error":
        job["result"]["error"] = "An uncertain failure"
    elif evidence == "new_operator":
        host.machines["laptop"]["control"] = {"desired": "draining", "generation": "8"}
    host.down.clear()
    if evidence in ("unsupported", "new_operator"):
        wd.Deployer(cfg, host).reconcile()
        state = d.load()
        rollout = state["deployments"]["laptop"]
        assert rollout["update_unsupported"] and not rollout.get("rolled_back")
        assert not state["requests"] and not state["held"]
        assert NEW not in state["failed"]
        assert rollout["window"]["status"] == ("superseded" if evidence == "new_operator" else "released")
        assert [s[2] for s in starts(host)] == ([] if evidence == "new_operator" else ["6"])
        host.jobs.clear()  # no completed feed entry: durable state must still prevent replay
        wd.Deployer(cfg, host).apply()
        wd.Deployer(cfg, host).reconcile()
        assert len(sent) == 1
    else:
        with pytest.raises(wd.Deferred, match="identity_mismatch"):
            wd.Deployer(cfg, host).reconcile()
        assert not starts(host) and d.load()["requests"]
    assert len(sent) == 1


def test_reservation_unsupported_update_closes_its_drain_without_rollback(fleet):
    d, host = fleet
    sent = []

    def unsupported(node, operation, installer):
        sent.append(operation)
        host.jobs.append({"id": operation, "node_id": node, "kind": "receiver_update_v1",
                          "status": "completed", "result": {"ok": False, "phase": "receiver",
                          "error": "This receiver does not support the requested check."}})

    host.request_update = unsupported
    defer_rollout(d, wd.RESERVATION_DEFERRALS - 1)
    with pytest.raises(wd.Deferred):
        d.apply()
    rollout = d.load()["deployments"]["desktop"]
    assert rollout["update_unsupported"] and not rollout.get("rolled_back")
    assert rollout["window"]["status"] == "released"
    assert host.machines["desktop"]["control"] == {"desired": "running", "generation": "7"}
    assert not d.load()["requests"] and not d.load()["held"]
    d.reconcile()
    assert len(sent) == 1

def test_unsupported_receiver_does_not_block_other_machine_or_repeat_install(cfg):
    host = FakeHost(cfg)
    deployer = wd.Deployer(cfg, host)
    installed = host.request_update
    refusals = []

    def update(node, operation, installer):
        if node != "n1":
            return installed(node, operation, installer)
        refusals.append(operation)
        host.jobs.append({"id": operation, "node_id": node, "kind": "receiver_update_v1",
                          "status": "completed", "result": {"ok": False, "phase": "receiver",
                          "error": "This receiver does not support the requested check."}})

    host.request_update = update
    with pytest.raises(wd.Deferred, match="laptop"):
        deployer.apply()
    state = deployer.load()
    assert NEW not in state["failed"]
    assert versions(host, "desktop") == {"0.5.1+" + NEW}
    assert versions(host, "laptop") == {"0.5.1+" + OLD}
    rollout = state["deployments"]["laptop"]
    assert rollout["window"]["status"] == "released" and rollout["update_unsupported"]
    # An existing installation may be upgrading from a journal written by #217.
    state["failed"][NEW] = "laptop: " + rollout["update_error"]
    deployer.save(state)
    host.jobs.clear()
    with pytest.raises(wd.Deferred, match="laptop"):
        wd.Deployer(cfg, host).apply()
    assert len(refusals) == 1 and NEW not in deployer.load()["failed"]
    host.request_update = installed
    deployer.apply(retry_failed=True)
    assert versions(host, "laptop") == {"0.5.1+" + NEW}
