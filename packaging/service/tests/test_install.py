"""Install script checks: fake PATH stubs and a temporary HOME; nothing real is installed."""
import argparse
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tarfile
import tomllib
from types import SimpleNamespace
import uuid

import pytest

from install_fixtures import BINARIES, CODE, ROOT, SCRIPT, downloadable_bundle, host
# Keep the installer suite and its individual scenarios selectable from this module.
from install_service_scenarios import (
    login_helper,
    test_archive_recovery_queues_only_the_named_generation,
    test_slot_release_leaves_the_order_for_the_worker,
    test_slot_release_is_ok_only_once_the_slot_is_archived,
    test_capabilities_refresh_leaves_the_order_and_reports_the_worker_outcome,
    test_server_login_enables_manual_sessions_and_remains_private,
    test_invalid_delivery_writes_no_secrets,
    test_receipt_retry_does_not_restart_twice,
    test_manual_terminal_companion_is_installed_and_kept_alive_without_restarting_worker,
    test_unconfigured_provider_does_not_start_terminal_companion,
    test_connected_receiver_repairs_missing_terminal_companion_even_without_a_new_login,
    test_login_unit_uses_profile_and_persistent_helper,
    test_retired_primary_does_not_prevent_sibling_delivery,
    test_preflight_exercises_real_launch_limits_bridge_and_tmux,
    test_preflight_keeps_useful_engine_error_and_cleans_its_probe,
    test_preflight_refuses_missing_resource_controller_before_launch,
    test_diagnostic_acknowledgement_retry_reuses_report,
    test_receiver_update_checks_digest_and_updates_only_its_installed_helper,
    test_service_restart_restarts_only_the_worker_unit_and_reports_its_new_start_and_inventory,
    test_service_restart_refuses_running_agents_unless_forced,
    test_remote_diagnostic_rejects_main_container_socket,
    test_control_only_update_preserves_native_and_runtime_files,
    test_control_bootstrap_failure_reports_to_queued_diagnostic,
    test_diagnostics_poll_survives_a_broken_service_configuration,
    test_missing_iptables_is_restored_only_for_its_specific_startup_failure,
    test_unrelated_sandbox_failure_does_not_change_network_configuration,
    test_network_tools_install_is_private_pinned_and_restarts_only_aq_daemon,
    test_host_companion_extracts_only_regular_allowlisted_files,
)


@pytest.fixture(params=["hosted", "local"])
def held_slot_receiver(tmp_path, monkeypatch, request):
    builder_spec = importlib.util.spec_from_file_location(
        "install_builder", SCRIPT.with_name("prepare-worker-install.py"),
    )
    builder = importlib.util.module_from_spec(builder_spec)
    builder_spec.loader.exec_module(builder)
    helper = login_helper()
    local = request.param == "local"
    profile = "ms1" if local else "laptop"
    config = tmp_path / "config/agent-q/service" / profile
    package = tmp_path / "package"
    package.mkdir()
    config.mkdir(parents=True)
    home = tmp_path / "home"
    monkeypatch.setenv("HOME", str(home))
    # The installed config, rather than the receiver process's defaults, selects
    # the profile the service-owner command will inspect.
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "other-config"))
    origin = "https://worker.example"
    state = tmp_path / "custom state"
    runtime = tmp_path / "custom runtime"
    service_config = config / "service.toml"
    service_config.write_text(f'profile = "{profile}"\nmachine_key = "fixture-machine"\n'
                              f'nodes = 2\nstate_root = "{state}"\nruntime_root = "{runtime}"\n')
    if not local:
        (config / "hosted-install.json").write_text(json.dumps({"origin": origin}))
    node, boot, attempt, task, operation = (str(uuid.uuid4()) for _ in range(5))
    for number, node_id in ((1, str(uuid.uuid4())), (2, node)):
        enrollment = config / f"slots/{number}/worker.toml"
        enrollment.parent.mkdir(parents=True)
        enrollment.write_text(f'server_url = "{origin}"\nnode_id = "{node_id}"\ncredential = "node-{number}"\n')
        enrollment.chmod(0o600)

    journal = {
        "boot_id": boot, "journal_revision": 17, "attempt_id": attempt, "generation": 3,
        "task_id": task, "physical_stop_recorded": True, "stopped_receipt_digest": "b" * 64,
        "result_scope_recorded": True, "result_receipt_recorded": False,
    }
    diagnosis = {
        "schema_version": 1, "node_id": node, "slot": 4, "observed_at_ms": 531,
        "expected_attempt_id": attempt, "expected_generation": 3,
        "hold_code": "credential_in_workspace" if local else "sandbox_absent",
        "hold_attempt_id": attempt, "journal_attempt": journal,
        "missing_evidence": None, "recovery_owner": "enrolled_worker_owner",
    }
    job = {
        "operation_id": operation, "kind": "held_slot_diagnosis_v1", "node_id": node,
        "boot_id": boot, "slot": 4, "expected_attempt_id": attempt, "expected_generation": 3,
    }
    worker = (tmp_path / "fixture/diagnostic-cli" if local else
              home / ".local/share/agent-q/runtime/aq-worker")
    worker.parent.mkdir(parents=True)
    worker.write_text(f"#!{sys.executable}\n" + """
import json, os, pathlib, sys
root = pathlib.Path(__file__).parent
if sys.argv[2:] == ["diagnose-hold", "--help"]:
    sys.exit(2 if (root / "unsupported").exists() else 0)
with (root / "calls").open("a") as calls:
    calls.write(json.dumps([os.environ["XDG_CONFIG_HOME"], sys.argv[1:]]) + "\\n")
assert sys.stdin.read() == ""
if (root / "unsupported").exists():
    print("error: unrecognized subcommand 'diagnose-hold'", file=sys.stderr)
    sys.exit(2)
print((root / "answer.json").read_text())
""".lstrip())
    worker.chmod(0o700)
    for slot in (4, 5):
        slot_state = state / f"nodes/2/slots/{slot}"
        names = ["current/journal/journal.json", "current/git/fixture", "current/claim"]
        if slot == 4:
            names += ["held", "current/quarantined-sandbox"]
        for name in names:
            item = slot_state / name
            item.parent.mkdir(parents=True, exist_ok=True)
            item.write_text(f"{slot} {name}")
    def state_snapshot():
        paths = [service_config, *config.glob("slots/*/worker.toml"), *state.rglob("*"), *runtime.rglob("*")]
        return {p: (p.read_bytes(), p.stat().st_mode) for p in paths
                if p.is_file()}

    server = {"job": job, "reports": [], "polls": [], "claims": [], "lose_ack": False, "config": config}
    class Opener:
        def open(self, request, timeout):
            endpoint = request.full_url.removeprefix(origin)
            assert request.get_method() == "POST"
            headers = {key.lower(): value for key, value in request.header_items()}
            assert headers["authorization"] in {"Bearer node-1", "Bearer node-2"}
            body = json.loads(request.data)
            if endpoint == "/v1/worker/logins":
                assert not local and body == {}
                reply = {"generation": None, "logins": []}
            elif endpoint == "/v1/worker/diagnostics" and body == {}:
                server["polls"].append(headers)
                reply = server["job"] if headers["authorization"] == "Bearer node-2" else {}
                if reply:
                    server["claims"].append(reply["operation_id"])
            else:
                assert endpoint == "/v1/worker/diagnostics" and headers["authorization"] == "Bearer node-2"
                assert set(body) == {"operation_id", "report"}
                for header in ("x-aq-receiver-id", "x-aq-receiver-version", "x-aq-receiver-features"):
                    assert headers[header] == server["polls"][-1][header]
                server.setdefault("report_bytes", []).append(request.data)
                server["reports"].append(body)
                if server["lose_ack"]:
                    server["lose_ack"] = False
                    raise OSError("simulated lost acknowledgement")
                reply = {}
            return io.BytesIO(json.dumps(reply).encode())

    # Exercise the real /proc executable lookup for both installed receivers.
    runtime.mkdir()
    live_worker = runtime / "aq-worker"
    monkeypatch.chdir(runtime)
    (runtime / "run").write_text("printf 'ready\\n'\nIFS= read -r\n")
    (runtime / "service").write_text('exec "$AQ_DIAGNOSTIC_FIXTURE" service "$@"\n')
    monkeypatch.setenv("AQ_DIAGNOSTIC_FIXTURE", str(worker))

    def start_process():
        live_worker.unlink(missing_ok=True)
        shutil.copy2(shutil.which("bash"), live_worker)
        process = subprocess.Popen(
            [str(live_worker), "run", "--service-config", str(server.get("service_config", service_config))],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        )
        assert process.stdout.readline().strip() == "ready"
        live_worker.unlink()
        live_worker.write_text("a replacement file which cannot execute")
        return process

    process = start_process()

    def stop_process():
        process.stdin.close()
        process.stdout.close()
        process.wait()

    def restart_process():
        nonlocal process
        stop_process()
        process = start_process()

    request.addfinalizer(stop_process)
    server["restart_worker"] = restart_process
    commands = []
    server["commands"] = commands
    real_run = subprocess.run

    def run(args, **kwargs):
        if args[:2] != ["systemctl", "--user"]:
            return real_run(args, **kwargs)
        commands.append(args[2:])
        if args[2] == "show":
            assert args[3] == f"aq-node@{profile}.service"
            return SimpleNamespace(stdout=f"ActiveState=active\nMainPID={process.pid}\n")
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(subprocess, "run", run)
    if local:
        monkeypatch.setattr(sys, "argv", [str(SCRIPT), "install-hold-receiver", str(config)])
        before = state_snapshot()
        helper.main()
        target = config / "hold-diagnostic.py"
        assert state_snapshot() == before
        assert process.poll() is None
    else:
        target = config / "login-sync.py"
        helper.install_receiver(builder.render_bootstrap("a" * 64), target)

    def poll(answer):
        (worker.parent / "answer.json").write_text(json.dumps(answer))
        before = state_snapshot()
        # A fresh module represents a new oneshot process. Only the receipt persists.
        receiver = helper.installed_receiver(target)

        def opener(*handlers):
            assert len(handlers) == 1 and isinstance(handlers[0], receiver.NoRedirect)
            return Opener()

        monkeypatch.setattr(receiver.urllib.request, "build_opener", opener)
        try:
            if server.get("legacy_receiver"):
                enrollment = receiver.read_toml(config / "slots/2/worker.toml")
                return receiver.enrolled_request(enrollment, origin, {}, receiver.DIAGNOSTICS_ENDPOINT)
            if local:
                monkeypatch.setattr(sys, "argv", [str(target), "sync-hold-receiver", str(config)])
                receiver.main()
            else:
                monkeypatch.setattr(receiver, "ensure_host_terminal", lambda _config: None)
                if "startup" in server:
                    monkeypatch.setattr(receiver, "sandbox_diagnostics", server["startup"])
                    monkeypatch.setattr(receiver, "worker_service_report", lambda _config: {"umask": None})
                receiver.sync_logins(package, config)
        finally:
            assert process.poll() is None
            assert state_snapshot() == before
        return server["reports"][-1] if server["reports"] else None

    def calls():
        path = worker.parent / "calls"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    return server, job, diagnosis, worker, poll, calls


def test_local_hold_receiver_refuses_a_worker_from_another_profile(held_slot_receiver):
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    if server["config"].name != "ms1":
        pytest.skip("only the local hold receiver pins the running worker")
    server["service_config"] = server["config"].with_name("other") / "service.toml"
    server["restart_worker"]()
    with pytest.raises(ValueError, match="different service configuration"):
        poll(diagnosis)
    assert not server["polls"] and not server["claims"] and not server["reports"] and not calls()


@pytest.mark.parametrize("gap", [None, "exact_output_retention_receipt_missing", "unknown_gap"])
def test_held_slot_diagnosis_preserves_allowlisted_evidence(held_slot_receiver, gap):
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    diagnosis.update(missing_evidence=gap,
                     recovery_owner="aq_owner" if gap else "enrolled_worker_owner")
    # Private and unrecognized fields must stay out of the report even when
    # the worker provides a recognized evidence gap.
    answer = {
        **diagnosis, "local_path": str(worker),
        "source_workspace": {
            "state": "recorded_path_missing",
            "stopped_receipt_digest": "a" * 64,
        },
        "next_action": "check_other_source_custody",
    }
    answer["journal_attempt"] = {
        **diagnosis["journal_attempt"], "checkout": str(worker),
        "output_transfer": {"private_detail": str(worker)},
    }
    details = ({"status": "unavailable", "missing_evidence": "diagnosis_evidence_invalid"}
               if gap == "unknown_gap" else {"status": "observed", "diagnosis": diagnosis})
    assert poll(answer) == {
        "operation_id": job["operation_id"],
        "report": {"ok": gap != "unknown_gap", "phase": "held_slot_diagnosis",
                   "details": details},
    }
    assert len(calls()) == 1
    assert len(server["reports"]) == 1


def test_held_slot_diagnosis_replays_scoped_report(held_slot_receiver, tmp_path):
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    config = server["config"]
    answer = {**diagnosis, "local_path": str(worker)}
    answer["journal_attempt"] = {**diagnosis["journal_attempt"], "checkout": str(worker)}
    server["lose_ack"] = True
    with pytest.raises(ValueError, match="Worker controls|diagnostic delivery failed"):
        poll(answer)
    report = poll({"invalid": "a duplicate must reuse the recorded observation"})
    assert server["reports"] == [report, report]
    assert report == {
        "operation_id": job["operation_id"],
        "report": {"ok": True, "phase": "held_slot_diagnosis",
                   "details": {"status": "observed", "diagnosis": diagnosis}},
    }
    assert calls() == [[str(tmp_path / "config"), [
        "service", "diagnose-hold", "--profile", config.name, "--node", "2",
        "--node-id", job["node_id"], "--slot", "4", "--expected-attempt-id",
        job["expected_attempt_id"], "--expected-generation", "3",
        "--expected-boot-id", job["boot_id"],
    ]]]
    assert len(server["polls"]) == 4
    features = ("held_slot_diagnosis_v1,slot_release_v1,slot_recover_archive_v1,capabilities_refresh_v1" if config.name == "ms1" else
                                  "held_slot_diagnosis_v1,slot_release_v1,slot_recover_archive_v1,capabilities_refresh_v1,sandbox_startup_v1,receiver_update_v1,service_restart_v1")
    assert all(headers["x-aq-receiver-version"] == "2" and
               headers["x-aq-receiver-features"] == features and
               headers["x-aq-receiver-id"] == ("local_diagnosis" if config.name == "ms1" else "hosted")
               for headers in server["polls"])
    server["job"] = {**job, "slot": 5}
    assert poll(answer)["report"]["details"] == {"status": "invalid_scope"}
    server["job"] = job
    enrollment = config / "slots/2/worker.toml"
    enrollment.write_text(enrollment.read_text().replace(job["node_id"], str(uuid.uuid4())))
    assert poll(answer)["report"]["details"] == {"status": "stale_node"}
    assert len(calls()) == 1


@pytest.mark.parametrize(("case", "status", "invocations"), [
    ("node", "stale_node", 0),
    ("boot", "assignment_mismatch", 1),
    ("attempt", "assignment_mismatch", 1),
    ("generation", "assignment_mismatch", 1),
    ("journal_missing", "unavailable", 1),
    ("older_worker", "unsupported", 1),
    ("extra_command", "invalid_scope", 0),
    ("bad_slot", "invalid_scope", 0),
    ("bad_output", "unavailable", 1),
])
def test_held_slot_diagnosis_reports_only_scoped_evidence(
    held_slot_receiver, case, status, invocations,
):
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    if case == "node":
        job["node_id"] = str(uuid.uuid4())
    elif case == "boot":
        job["boot_id"] = str(uuid.uuid4())
    elif case == "attempt":
        job["expected_attempt_id"] = diagnosis["expected_attempt_id"] = str(uuid.uuid4())
        diagnosis["missing_evidence"] = "expected_attempt_mismatch"
    elif case == "generation":
        job["expected_generation"] = diagnosis["expected_generation"] = 4
        diagnosis["missing_evidence"] = "expected_generation_mismatch"
    elif case == "journal_missing":
        diagnosis.update(journal_attempt=None, missing_evidence="journal_missing", recovery_owner="aq_owner")
    elif case == "older_worker":
        (worker.parent / "unsupported").touch()
        if server["config"].name == "ms1":
            with pytest.raises(ValueError, match="running worker does not support"):
                poll(diagnosis)
            assert not server["polls"] and not server["reports"] and not calls()
            return
    elif case == "extra_command":
        job["command"] = "fixture-command"
    elif case == "bad_slot":
        job["slot"] = True
    elif case == "bad_output":
        diagnosis["journal_attempt"]["stopped_receipt_digest"] = str(worker)
    expected = {"status": status}
    if status == "assignment_mismatch":
        journal = diagnosis["journal_attempt"]
        expected["expected_identity"] = {
            "status": "known", "attempt_id": journal["attempt_id"],
            "assignment_generation": journal["generation"], "boot_id": journal["boot_id"],
        }
    if status == "unavailable":
        expected["missing_evidence"] = {
            "journal_missing": "journal_missing",
        }.get(case, "diagnosis_output_invalid")
    if case == "journal_missing":
        expected["diagnosis"] = diagnosis
    assert poll(diagnosis) == {
        "operation_id": job["operation_id"],
        "report": {"ok": False, "phase": "held_slot_diagnosis", "details": expected},
    }
    assert len(calls()) == invocations
    assert len(server["reports"]) == 1


@pytest.mark.parametrize("reason", [
    "profile_unavailable", "service_configuration_unavailable", "native_template_unavailable",
    "node_not_enrolled", "node_enrollment_unavailable", "node_identity_mismatch",
    "recovery_in_progress", "current_state_missing", "current_state_unavailable",
    "slot_state_unavailable", "hold_unreadable", "slot_state_changed", "journal_missing",
    "recovery_failures_unreadable", "recovery_failures_invalid",
])
def test_held_slot_unavailable_always_carries_a_specific_reason(held_slot_receiver, reason):
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    diagnosis.update(journal_attempt=None, missing_evidence=reason, recovery_owner="aq_owner")
    if reason in {"profile_unavailable", "service_configuration_unavailable",
                  "native_template_unavailable", "node_not_enrolled",
                  "node_enrollment_unavailable", "node_identity_mismatch"}:
        diagnosis.update(hold_code=None, hold_attempt_id=None)
    details = poll(diagnosis)["report"]["details"]
    assert details["status"] == "unavailable"
    assert details["missing_evidence"] == reason
    assert details["missing_evidence"]


def test_held_slot_projects_recovery_failures(held_slot_receiver):
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    diagnosis.update(hold_code="result_source_retention_failed", journal_attempt=None,
                     missing_evidence="recovery_in_progress", recovery_owner="aq_owner",
                     recovery_failures={"count": 8, "last_cause": "source_transport_unconfirmed"})
    details = poll(diagnosis)["report"]["details"]
    assert details["missing_evidence"] == "recovery_in_progress"
    assert details["diagnosis"] == diagnosis


def test_held_slot_diagnosis_while_recovery_owns_the_slot_answers_with_its_identity(held_slot_receiver):
    # The worker answers from the published binding while a source-recovery pass holds
    # the slot lock: the reported identity, with the typed busy gap and retry action.
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    diagnosis.update(hold_code="result_source_retention_failed",
                     missing_evidence="recovery_in_progress", recovery_owner="aq_owner",
                     recovery_failures={"count": 8, "last_cause": "source_transport_unconfirmed"})
    journal = diagnosis["journal_attempt"]
    assert (journal["attempt_id"], journal["generation"], journal["boot_id"]) == (
        job["expected_attempt_id"], job["expected_generation"], job["boot_id"])
    report = poll({**diagnosis, "next_action": "retry_inspection"})["report"]
    assert report == {"ok": True, "phase": "held_slot_diagnosis",
                      "details": {"status": "observed", "diagnosis": diagnosis}}
    assert report["details"]["diagnosis"]["missing_evidence"] == "recovery_in_progress"
    assert len(calls()) == 1


def test_receiver_handles_v1_diagnostic_poll(held_slot_receiver):
    server, job, diagnosis, _, poll, calls = held_slot_receiver
    server["job"] = {"kind": "sandbox_startup_v1", "operation_id": job["operation_id"]}
    server["startup"] = lambda _config: {"ok": True, "phase": "complete"}
    if server["config"].name == "ms1":
        with pytest.raises(ValueError, match="diagnostic delivery failed"):
            poll(diagnosis)
        assert server["reports"] == []
    else:
        report = poll(diagnosis)
        assert report["operation_id"] == job["operation_id"]
        assert report["report"] == {"ok": True, "phase": "complete", "details": {"worker": {"umask": None}}}
    assert calls() == []


@pytest.mark.parametrize("held_slot_receiver", ["local"], indirect=True)
@pytest.mark.parametrize("kind", ["service_restart_v1", "receiver_update_v1"])
def test_local_hold_receiver_refuses_mutating_diagnostics(held_slot_receiver, kind):
    server, job, diagnosis, _, poll, calls = held_slot_receiver
    server["job"] = {"kind": kind, "operation_id": job["operation_id"]}
    command_count = len(server["commands"])
    # Even a receipt written by an older receiver must not acknowledge this kind.
    receipt = server["config"] / "hold-diagnostic-receipt-2.json"
    receipt.write_text(json.dumps({"operation_id": job["operation_id"], "report": {"ok": False}}))
    before = receipt.read_bytes()
    with pytest.raises(ValueError, match="diagnostic delivery failed"):
        poll(diagnosis)
    assert server["reports"] == [] and receipt.read_bytes() == before
    assert [args[0] for args in server["commands"][command_count:]] == ["show"]
    assert calls() == []


@pytest.mark.parametrize("held_slot_receiver", ["local"], indirect=True)
def test_local_hold_receiver_installs_only_its_profile_units(held_slot_receiver, tmp_path):
    server, _, _, _, _, _ = held_slot_receiver
    config = server["config"]
    name = "aq-hold-diagnostic-ms1"
    units = tmp_path / "other-config/systemd/user"
    assert {p.name for p in units.iterdir()} == {name + ".service", name + ".timer"}
    service = (units / (name + ".service")).read_text()
    assert f'ExecStart=:"{sys.executable}" "{config / "hold-diagnostic.py"}" "sync-hold-receiver" "{config}"\n' in service
    assert "Type=oneshot\nUMask=0077" in service
    timer = (units / (name + ".timer")).read_text()
    assert "OnUnitInactiveSec=10s\nAccuracySec=1s" in timer
    assert "WantedBy=timers.target" in timer
    assert server["commands"] == [
        ["show", "aq-node@ms1.service", "--property=ActiveState,ActiveEnterTimestamp,ActiveEnterTimestampMonotonic,MainPID"],
        ["daemon-reload"], ["enable", "--now", name + ".timer"], ["start", "--no-block", name + ".service"],
    ]
    assert (config / "hold-diagnostic.py").stat().st_mode & 0o777 == 0o600
    assert not (config / "hosted-install.json").exists()


def with_socket(host):
    path = host["runtime"] / "aq-sandbox/podman.sock"
    path.unlink(missing_ok=True)
    daemon = socket.socket(socket.AF_UNIX)
    daemon.bind(str(path))
    return daemon


def run(host, *args, env=None, script=SCRIPT):
    full = {**host["env"], **(env or {})}
    return subprocess.run(
        ["bash", str(script), "--server", "https://machine.example",
         "--bundle", str(host["bundle"]), *args],
        env=full, input=CODE + "\n", capture_output=True, text=True, timeout=20)


def calls(host):
    path = Path(host["env"]["CALLS"])
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def worker_calls(host):
    return [c for c in calls(host) if c["name"] == "aq-worker"]


def test_shellcheck_when_present():
    if shutil.which("shellcheck") is None:
        pytest.skip("shellcheck is not installed")
    result = subprocess.run(["shellcheck", str(SCRIPT)], capture_output=True, text=True)
    assert result.returncode == 0, result.stdout


def test_refuses_wsl_without_systemd(host):
    host["osrelease"].write_text("5.15.0-microsoft-standard-WSL2\n")
    host["pid1"].write_text("init\n")
    result = run(host)
    assert result.returncode == 3
    assert "systemd=true" in result.stderr and "/etc/wsl.conf" in result.stderr
    assert worker_calls(host) == []
    # PID 1 comes from /proc/1/comm, not from ps.
    assert not [c for c in calls(host) if c["name"] == "ps"]
    host["pid1"].write_text("systemd\n")
    with with_socket(host):
        assert run(host).returncode == 0


def test_refuses_macos_with_a_clear_message(host):
    result = run(host, env={"STUB_UNAME": "Darwin"})
    assert result.returncode == 2
    assert "Only Linux and WSL2 are supported." in result.stderr


def test_never_passes_secrets_in_argv(host):
    with with_socket(host):
        result = run(host, "--cf-service-token")
    assert result.returncode == 0, result.stderr
    enroll = next(c for c in worker_calls(host) if c["args"][:2] == ["service", "enroll"])
    assert enroll["stdin"] == CODE + "\n"
    assert "--cf-service-token" in enroll["args"]
    # The code reaches only the enroll call's stdin: no argv, and no other call's stdin.
    for c in calls(host):
        assert CODE not in json.dumps(c["args"]), c
        assert c == enroll or CODE not in c["stdin"], c
    assert CODE not in result.stdout + result.stderr


def test_installs_binaries_and_calls_enroll_install_status_in_order(host):
    with with_socket(host):
        result = run(host, "--profile", "p1", "--slots", "3", "--name", "box", "--machine-key", "box-1")
    assert result.returncode == 0, result.stderr
    runtime = Path(host["env"]["HOME"]) / ".local/share/agent-q/runtime"
    for name in BINARIES:
        assert (runtime / name).stat().st_mode & 0o777 == 0o755
    link = Path(host["env"]["HOME"]) / ".local/bin/aq-worker"
    assert link.is_symlink() and link.resolve() == (runtime / "aq-worker").resolve()
    steps = [c["args"][:2] for c in worker_calls(host)]
    assert steps == [["service", "enroll"], ["service", "install"], ["service", "status"]]
    enroll = worker_calls(host)[0]["args"]
    assert enroll[enroll.index("--nodes") + 1] == "3"
    assert enroll[enroll.index("--name") + 1] == "box"
    assert enroll[enroll.index("--machine-key") + 1] == "box-1"
    assert enroll[enroll.index("--aq-git") + 1] == str(runtime / "aq-git")
    assert not any("measurement" in arg for arg in enroll)
    assert "allow_enrolled_nodes" in result.stdout


def test_defaults_template_from_the_bundle_and_no_repositories_are_passed(host):
    with with_socket(host):
        result = run(host)
    assert result.returncode == 0, result.stderr
    enroll = worker_calls(host)[0]["args"]
    assert enroll[enroll.index("--native-template") + 1] == str(host["bundle"] / "native.json")
    assert "--repositories" not in enroll
    assert enroll[enroll.index("--profile") + 1] == "local"
    assert enroll[enroll.index("--nodes") + 1] == "1"


@pytest.mark.parametrize("key", ["Bad", "-x", "a_b", "a" * 64, ""])
def test_refuses_an_invalid_machine_key(host, key):
    with with_socket(host):
        result = run(host, "--machine-key", key)
    assert result.returncode == 2
    assert worker_calls(host) == []


def test_prints_but_never_runs_the_windows_probe(host):
    host["osrelease"].write_text("5.15.0-microsoft-standard-WSL2\n")
    with with_socket(host):
        result = run(host)
    assert result.returncode == 0, result.stderr
    assert "aq-host-load.ps1 -Install -StartNow" in result.stdout
    powershell, = [c for c in calls(host) if c["name"] == "powershell.exe"]
    assert "aq-host-load.ps1" not in " ".join(powershell["args"])
    assert powershell["args"] == [
        "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
        "-File", "C:\\AQ install\\aq-wsl-autostart.ps1", "-Distro", "Ubuntu 24.04",
        "-StartNow", "-NoDockerDesktop",
    ]


@pytest.mark.parametrize("require_sudo", [False, True])
def test_enables_linger_without_consuming_enrollment_stdin(host, require_sudo):
    with with_socket(host):
        result = run(host, env={"STUB_LINGER": "no", **({"STUB_REQUIRE_SUDO": "1"} if require_sudo else {})})
    assert result.returncode == 0, result.stderr
    log = calls(host)
    enabled = [c for c in log if c["name"] == "loginctl" and c["args"] == ["enable-linger", "worker"]]
    assert len(enabled) == (2 if require_sudo else 1)
    assert bool([c for c in log if c["name"] == "sudo"]) == require_sudo
    assert log.index(enabled[-1]) < log.index(worker_calls(host)[0])
    assert worker_calls(host)[0]["stdin"] == CODE + "\n"


def test_existing_linger_is_not_changed_and_linux_needs_no_windows_tools(host):
    with with_socket(host):
        result = run(host)
    assert result.returncode == 0, result.stderr
    assert not [c for c in calls(host) if c["name"] in ("sudo", "powershell.exe", "wslpath")]
    assert not [c for c in calls(host) if c["name"] == "loginctl" and "enable-linger" in c["args"]]
    assert "starts at boot" in result.stdout


@pytest.mark.parametrize("failure", [{"STUB_ENABLE_LINGER_RC": "1"}, {"STUB_LINGER_UNCHANGED": "1"}])
def test_refuses_to_enroll_when_boot_startup_cannot_be_enabled(host, failure):
    with with_socket(host):
        result = run(host, env={"STUB_LINGER": "no", **failure})
    assert result.returncode == 3
    assert "boot startup" in result.stderr
    assert worker_calls(host) == []


def test_windows_startup_failure_does_not_consume_an_enrollment_code(host):
    host["osrelease"].write_text("5.15.0-microsoft-standard-WSL2\n")
    with with_socket(host):
        result = run(host, env={"STUB_POWERSHELL_RC": "1"})
    assert result.returncode == 3
    assert "Windows autostart could not be configured" in result.stderr
    assert worker_calls(host) == []


def test_wsl_requires_a_distro_name_before_enrollment(host):
    host["osrelease"].write_text("5.15.0-microsoft-standard-WSL2\n")
    with with_socket(host):
        result = run(host, env={"WSL_DISTRO_NAME": ""})
    assert result.returncode == 3
    assert "WSL_DISTRO_NAME" in result.stderr
    assert worker_calls(host) == []


def test_wsl_requires_the_windows_script_in_a_standalone_installer(host):
    script = host["bundle"] / "aq-install.sh"
    shutil.copyfile(SCRIPT, script)
    host["osrelease"].write_text("5.15.0-microsoft-standard-WSL2\n")
    with with_socket(host):
        result = run(host, script=script)
    assert result.returncode == 3
    assert "bundled aq-wsl-autostart.ps1" in result.stderr
    assert worker_calls(host) == []


def test_existing_sandbox_socket_also_gets_an_enabled_service(host):
    with with_socket(host):
        result = run(host)
    assert result.returncode == 0, result.stderr
    assert ["--user", "enable", "--now", "aq-sandbox-podman.service"] in [
        c["args"] for c in calls(host) if c["name"] == "systemctl"
    ]


def test_downloadable_bundle_installs_windows_startup_without_a_checkout(host, monkeypatch):
    archive, extracted, codex_composite = downloadable_bundle(host, monkeypatch)
    template = json.loads((extracted / "native.json").read_text())
    assert "workspace_bind_paths" not in template["executor"]["settings"]["host"]["docker_local"]
    work = host["tmp"] / "prepared"
    work.mkdir()
    monkeypatch.setenv("HOME", str(host["home"]))
    config = host["home"] / ".config/agent-q/service/local"
    subprocess.run(
        [sys.executable, extracted / "worker-install-config.py", "prepare",
         extracted, work, "https://worker.example", host["tmp"] / "podman.sock",
         config, archive.name.removesuffix(".tar.gz")],
        check=True,
    )
    prepared = json.loads((work / "native.json").read_text())
    codex = prepared["executor"]["settings"]["codex"]
    assert codex == {
        "composite_definition": str(extracted / "codex-composite.json"),
        "runtime_bundle": str(extracted / "codex-bundle"),
    }
    assert Path(codex["composite_definition"]).read_bytes() == codex_composite.read_bytes()
    assert Path(codex["composite_definition"]).stat().st_mode & 0o777 == 0o600
    assert (Path(codex["runtime_bundle"]) / "codex-path/rg").stat().st_mode & 0o111
    host["bundle"] = extracted
    host["osrelease"].write_text("5.15.0-microsoft-standard-WSL2\n")
    with with_socket(host):
        result = run(host, script=extracted / "aq-install.sh")
    assert result.returncode == 0, result.stderr
    assert worker_calls(host)[0]["stdin"] == CODE + "\n"
    assert any(c["name"] == "powershell.exe" for c in calls(host))
    assert {"name": "wslpath", "args": ["-w", str(extracted / "aq-wsl-autostart.ps1")], "stdin": ""} in calls(host)


def test_exits_4_without_sandbox_socket_or_bundle(host):
    result = run(host)
    assert result.returncode == 4
    assert "--sandbox-bundle" in result.stderr
    assert worker_calls(host) == []


def test_sandbox_bundle_installs_and_enables_the_daemon(host):
    tarball = host["tmp"] / "podman-linux-amd64.tar.gz"
    tarball.write_text("x")
    result = run(host, "--sandbox-bundle", str(tarball))
    assert result.returncode == 0, result.stderr
    assert Path(host["env"]["CALLS_SANDBOX"]).read_text().strip() == f"install {tarball}"
    systemctl = [c["args"] for c in calls(host) if c["name"] == "systemctl"]
    assert ["--user", "enable", "--now", "aq-sandbox-podman.service"] in systemctl


@pytest.mark.parametrize("profile", ["Bad", "a_b", "a.b", "-x", "a" * 33])
def test_profile_follows_the_service_config_rule(host, profile):
    with with_socket(host):
        result = run(host, "--profile", profile)
    assert result.returncode == 2
    assert worker_calls(host) == []


def test_refuses_to_replace_a_foreign_aq_worker(host):
    link = host["home"] / ".local/bin/aq-worker"
    link.parent.mkdir(parents=True)
    link.write_text("#!/bin/sh\n")
    with with_socket(host):
        result = run(host)
    assert result.returncode == 2 and "not the link" in result.stderr
    assert link.read_text() == "#!/bin/sh\n" and worker_calls(host) == []
    link.unlink()
    link.symlink_to(host["tmp"] / "elsewhere")
    with with_socket(host):
        assert run(host).returncode == 2
    link.unlink()
    with with_socket(host):
        assert run(host).returncode == 0
        assert run(host, "--reconfigure").returncode == 0, "our own link is replaced"


def test_an_active_container_worker_is_turned_off_and_its_configuration_kept(host):
    with with_socket(host):
        quiet = run(host)
        loud = run(host, env={"STUB_ACTIVE": "aq-worker@local.service aq-sandbox-podman.service"})
    assert quiet.returncode == 0 and "aq-worker@local" not in quiet.stdout + quiet.stderr
    assert not [c for c in calls(host) if c["name"] == "systemctl" and "disable" in c["args"]][:-1], "only the active one"
    assert loud.returncode == 0, loud.stderr
    assert "Turning off the container worker aq-worker@local.service" in loud.stdout
    assert "systemctl --user enable --now aq-worker@local.service" in loud.stdout
    disabled = [c["args"] for c in calls(host) if c["name"] == "systemctl" and "disable" in c["args"]]
    assert disabled == [["--user", "disable", "--now", "aq-worker@local.service"]]


def test_an_enrolled_profile_is_not_enrolled_again_without_reconfigure(host):
    profile = host["home"] / ".config/agent-q/service/local"
    profile.mkdir(parents=True)
    (profile / "service.toml").write_text("")
    with with_socket(host):
        result = run(host)
    assert result.returncode == 0, result.stderr
    assert "already enrolled" in result.stdout
    steps = [c["args"][:2] for c in worker_calls(host)]
    assert steps == [["service", "install"], ["service", "status"]]
    with with_socket(host):
        assert run(host, "--reconfigure").returncode == 0
    enroll = [c["args"] for c in worker_calls(host) if c["args"][:2] == ["service", "enroll"]]
    assert len(enroll) == 1 and "--reconfigure" in enroll[0]
    (profile / "enroll-pending.toml").write_text("")
    with with_socket(host):
        assert run(host).returncode == 0
    assert len([c for c in worker_calls(host) if c["args"][:2] == ["service", "enroll"]]) == 2, \
        "an unfinished enrollment resumes"


def test_deferred_install_enrolls_without_starting_a_service(host):
    with with_socket(host):
        result = run(host, "--defer-start")
    assert result.returncode == 0, result.stderr
    assert [call["args"][:2] for call in worker_calls(host)] == [["service", "enroll"]]
    assert worker_calls(host)[0]["stdin"] == CODE + "\n"


@pytest.mark.parametrize("manual_sessions", [False, True])
@pytest.mark.parametrize("with_token", [False, True])
def test_hosted_install_writes_manual_sessions_with_their_claude_token_file(tmp_path, manual_sessions, with_token):
    (tmp_path / "bootstrap.json").write_text(json.dumps({
        "manual_sessions": manual_sessions,
    }))
    service = tmp_path / "service.toml"
    service.write_text("slots = 1\n")
    argv = [sys.executable, str(SCRIPT.with_name("worker-install-config.py")),
            "configure", str(tmp_path), str(tmp_path), "https://worker.example",
            "/usr/bin/podman", "1", "a" * 64]
    if with_token:
        argv.append("/private/claude-token")
    for _ in range(2):
        result = subprocess.run(argv, capture_output=True, text=True, timeout=20)
        assert result.returncode == 0, result.stderr
        for name in ("host", "state"):
            directory = tmp_path / name
            assert directory.is_dir() and directory.stat().st_mode & 0o777 == 0o700
        written = tomllib.loads(service.read_text())
        assert "measurement" not in written
        if manual_sessions and with_token:
            assert written["manual"] == {
                "podman_executable": "/usr/bin/podman",
                "claude_token_file": "/private/claude-token",
            }
            assert "Use Push Claude token" not in result.stdout
        else:
            assert written == {"slots": 1}
            assert "Use Push Claude token" in result.stdout


def test_hosted_install_keeps_an_existing_manual_section_and_enrollment(tmp_path):
    (tmp_path / "bootstrap.json").write_text(json.dumps({
        "manual_sessions": True,
    }))
    service = tmp_path / "service.toml"
    original = ('slots = 1\nmachine_key = "existing-pc"\n\n[manual]\npodman_executable = "/usr/bin/podman"\n'
                'max_slots = 1\nclaude_token_file = "/private/first"\n')
    service.write_text(original)
    enrollment = tmp_path / "worker.toml"
    enrollment.write_text('credential = "existing-enrollment"\n')
    for _ in range(2):
        result = subprocess.run(
            [sys.executable, str(SCRIPT.with_name("worker-install-config.py")),
             "configure", str(tmp_path), str(tmp_path), "https://worker.example",
             "/usr/bin/podman", "1", "a" * 64, "/private/second"],
            capture_output=True, text=True, timeout=20,
        )
        assert result.returncode == 0, result.stderr
        assert service.read_text() == original
        assert enrollment.read_text() == 'credential = "existing-enrollment"\n'


def hosted_profile(tmp_path, digest):
    """A profile enrolled from the hosted installer's bundle `digest`, and that bundle's package."""
    package, config, runtime = tmp_path / ("pkg-" + digest[:4]), tmp_path / "config", tmp_path / "home/.local/share/agent-q/runtime"
    for directory in (package, config / "slots/1", runtime):
        directory.mkdir(parents=True, exist_ok=True)
    template = {
        "adapter_manifest": "/adapter.json", "inventory_definition": "/inventory.json",
        "executor": {"composite_definition": "/composite.json", "settings": {"host": {
            "root": "/bundle/host",
            "helper": {"path": "/bundle/aq-session-host"}, "tmux": {"path": "/bundle/tmux"},
            "docker_local": {"socket": "/bundle/podman.sock", "templates": [{"image": "registry.invalid/owner/image", "digest": "sha256:" + "0" * 64}]},
        }}},
    }
    (package / "native.json").write_text(json.dumps(template))
    for name in ("adapter.json", "composite.json", "inventory.json"):
        (package / name).write_text("{}")
        (package / name).chmod(0o644)
    for name in ("aq-worker", "aq-session-host", "aq-agent", "aq-git"):
        (package / name).write_text(name + digest)
    return package, config, runtime


def run_config(tmp_path, *args):
    return subprocess.run(
        [sys.executable, str(SCRIPT.with_name("worker-install-config.py")), *map(str, args)],
        capture_output=True, text=True, timeout=20, env={**os.environ, "HOME": str(tmp_path / "home")},
    )


def test_hosted_workspace_mapping_uses_the_actual_profile_state(tmp_path, monkeypatch):
    helper = login_helper()
    package, config, _ = hosted_profile(tmp_path, "a" * 64)
    source = json.loads((package / "native.json").read_text())
    source["node_git"] = {"repositories": "/bundle/node_git"}
    docker = source["executor"]["settings"]["host"]["docker_local"]
    docker["workspace_bind_paths"] = {"worker_root": "/builder", "daemon_root": "/builder"}
    (package / "native.json").write_text(json.dumps(source))
    state_home = tmp_path / "custom-state-home"
    monkeypatch.setenv("XDG_STATE_HOME", str(state_home))

    def mapping():
        template, _ = helper.prepared_template(package, config, "https://worker.example", tmp_path / "podman.sock")
        return template["executor"]["settings"]["host"]["docker_local"].get("workspace_bind_paths")

    expected = str(state_home / "agent-q/service" / config.name)
    assert mapping() == {"worker_root": expected, "daemon_root": expected}
    state = str(tmp_path / "existing-custom-state")
    (config / "service.toml").write_text(f"state_root = {json.dumps(state)}\n")
    assert mapping() == {"worker_root": state, "daemon_root": state}
    (config / "service.toml").write_text('state_root = "/"\n')
    assert mapping() is None


def test_a_newer_bundle_from_the_same_server_updates_an_enrolled_profile(tmp_path):
    origin, old, new = "https://worker.example", "a" * 64, "b" * 64
    package, config, runtime = hosted_profile(tmp_path, old)
    work = tmp_path / "work"
    work.mkdir()
    # First install: prepare, then what aq-install.sh and enrollment leave behind.
    first = run_config(tmp_path, "prepare", package, work, origin, tmp_path / "podman.sock", config, old)
    assert first.returncode == 0, first.stderr
    (config / "native.json").write_text((work / "native.json").read_text())
    (config / "service.toml").write_text("slots = 1\n")
    (config / "slots/1/worker.toml").write_text(f'server_url = "{origin}"\n')
    (config / "hosted-install.json").write_text(json.dumps({"origin": origin, "bundle_sha256": old}))
    for name in ("aq-worker", "aq-session-host", "aq-agent", "aq-git"):
        (runtime / name).write_text((package / name).read_text())
    # A newer bundle from another server is refused.
    newer, _, _ = hosted_profile(tmp_path, new)
    other = run_config(tmp_path, "prepare", newer, work, "https://other.example", tmp_path / "podman.sock", config, new)
    assert other.returncode != 0 and "another server" in other.stderr
    # From the same server it is an update: allowed although the runtime and template differ.
    update = run_config(tmp_path, "prepare", newer, work, origin, tmp_path / "podman.sock", config, new)
    assert update.returncode == 0, update.stderr
    assert str(newer) not in (config / "native.json").read_text(), "the template changes only once the binaries are in place"
    (newer / "bootstrap.json").write_text(json.dumps({"manual_sessions": False}))
    done = run_config(tmp_path, "configure", newer, config, origin, "/usr/bin/podman", "1", new)
    assert done.returncode == 0, done.stderr
    assert "updated" in done.stdout
    assert str(newer / "aq-session-host") in (config / "native.json").read_text()
    assert not (config / "native.json.update").exists()
    # What the worker checks when it loads the template: a private state directory that holds the git root.
    template = json.loads((config / "native.json").read_text())
    state = Path(template["state_dir"])
    assert state == config / "state" and state.is_dir() and state.stat().st_mode & 0o777 == 0o700
    assert Path(template["git_root"]).parent == state
    for key in (template["adapter_manifest"], template["inventory_definition"], template["executor"]["composite_definition"]):
        assert Path(key).stat().st_mode & 0o777 == 0o600, "the worker reads its definitions only as private files"
    # A machine installed by an earlier installer mends itself on the receiver's next pass.
    helper = login_helper()
    (config / "service.toml").write_text(f'slots = 1\nnative_template = "{config / "native.json"}"\n')
    Path(template["adapter_manifest"]).chmod(0o644)
    shutil.rmtree(state)
    helper.repair_native_files(config)
    assert Path(template["adapter_manifest"]).stat().st_mode & 0o777 == 0o600
    assert state.is_dir() and state.stat().st_mode & 0o777 == 0o700
    assert json.loads((config / "hosted-install.json").read_text()) == {"origin": origin, "bundle_sha256": new}
    assert (config / "slots/1/worker.toml").read_text() == f'server_url = "{origin}"\n', "the enrollment is kept"


def with_template_image(package, image):
    template = json.loads((package / "native.json").read_text())
    entry, = template["executor"]["settings"]["host"]["docker_local"]["templates"]
    entry["image"], entry["digest"] = image, image.split("@", 1)[1]
    (package / "native.json").write_text(json.dumps(template))


@pytest.mark.parametrize("enabled", [(), ("opencode",), ("antigravity",), ("opencode", "antigravity")])
@pytest.mark.parametrize("recipe_version", ["1", "2", "3"])
def test_hosted_installer_and_receiver_apply_only_selected_harnesses(tmp_path, monkeypatch, enabled, recipe_version, capsys):
    helper = login_helper()
    package, config, _ = hosted_profile(tmp_path, "a" * 64)
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    origin, socket = "https://worker.example", tmp_path / "podman.sock"
    image = "registry.invalid/owner/qualified@sha256:" + "1" * 64
    with_template_image(package, image)
    digest = image.rsplit("@", 1)[1]
    native = json.loads((package / "native.json").read_text())
    native["executor"]["settings"]["host"]["template"] = digest
    def ref(name):
        return {"id": name, "version": "1", "digest": hashlib.sha256(name.encode()).hexdigest()}
    native["runtime"] = {"runtime": ref("test-runtime"), "qualification": ref("test-runtime-qualification")}
    native["harness_qualifications"] = [ref("test-claude-qualification"), ref("test-codex-qualification")]
    (package / "native.json").write_text(json.dumps(native))
    original_path = config / "native.json"
    work = tmp_path / "work"
    work.mkdir()
    helper.prepare(package, work, origin, socket, config, "a" * 64)
    original = (work / "native.json").read_bytes()
    helper.atomic_text(original_path, original.decode())
    (config / "service.toml").write_text(f'slots = 1\nnative_template = "{original_path}"\n')
    (config / "slots/1/worker.toml").write_text(f'server_url = "{origin}"\n')
    settings = {
        "opencode": ("1.19.6", "aq.opencode-result-local-adapter", "/opt/aq/bin/opencode"),
        "antigravity": ("1.5.25", "aq.antigravity-docker-result-local-adapter", "/opt/aq/harnesses/antigravity/agy"),
    }
    allowlist = {"schema_version": 1, "entries": [{"name": "aq-tools", "version": "2",
                 "image_digest": digest, "harness_versions": {key: value[0] for key, value in settings.items()}}]}
    allowlist_path = package / "template-allowlist.json"
    allowlist_path.write_text(json.dumps(allowlist))
    policy = {"image_digest": digest, "harnesses": {}}
    definition_refs = {"contract": ref("test-result-contract")}
    for harness in enabled:
        version, adapter_id, _ = settings[harness]
        recipe = ref(f"aq.{harness}-docker-local-result-local-recipe")
        compiled = recipe
        recipe_body = {"cli_version": version}
        if recipe_version != "1":
            recipe["digest"] = hashlib.sha256(json.dumps(recipe_body, separators=(",", ":")).encode()).hexdigest()
            compiled = {**recipe, "version": "2", "digest": hashlib.sha256(harness.encode()).hexdigest()}
            recipe_body["harness_bundle"] = "node_bundle_read_only_mount_sha256_checked_else_image_v1"
        definition_refs[harness + "_recipe"] = {**compiled, "body": json.dumps(recipe_body)}
        if recipe_version == "3" and harness == "antigravity":
            recipe = {**ref("native"), "id": recipe["id"], "version": "3"}
            definition_refs["antigravity_native_recipe"] = {**recipe, "body": json.dumps(recipe_body)}
        definition = {
            "schema_version": 1, "profile": f"{harness}-docker-local-result-local-v1",
            "recipe": recipe, "contract": definition_refs["contract"],
            "environment": ref("test-environment"), "runtime": native["runtime"]["runtime"],
            "client_manifest": ref("aq.agent-result-client-installation"), "client_executable": ref("test-client"),
            "permission_digest": ref("test-plan")["digest"], "reserved_client_bytes": 64 * 1024 * 1024,
        }
        body = json.dumps(definition, separators=(",", ":"), sort_keys=True)
        definition_digest = hashlib.sha256(body.encode()).hexdigest()
        helper.atomic_text(config / f"{harness}-{definition_digest}.json", body)
        policy["harnesses"][harness] = {
            "adapter": {**ref(adapter_id), "digest": definition_digest},
            "qualification": ref(f"test-{harness}-qualification"),
        }
    policy_path = config / "template-harnesses.json"
    policy_path.write_text(json.dumps(policy))

    def definitions_command(argv, **kwargs):
        assert enabled and argv == [str(package / "aq-worker"), "ms1-definitions"]
        return subprocess.CompletedProcess(argv, 0, json.dumps(definition_refs).encode(), b"")
    monkeypatch.setattr(helper.subprocess, "run", definitions_command)
    helper.prepare(package, work, origin, socket, config, "a" * 64)
    installed = (work / "native.json").read_bytes()
    path, received, received_image, received_socket = helper.bundle_template(config, package, origin)
    assert (path, received.encode(), received_image, received_socket) == (
        original_path, installed, "worker.example/" + image.split("/", 1)[1], str(socket))
    generated = json.loads(installed)
    if not enabled:
        assert installed == original
        assert not (config / "native.json.update").exists()
        return
    assert (config / "native.json.update").read_bytes() == installed
    block = generated["template_allowlist"]
    assert block["path"] == str(allowlist_path)
    assert block["advertise"][0]["environment"] == "aq-tools@2"
    assert generated["harness_qualifications"] == native["harness_qualifications"]
    assert generated["template_harness_qualifications"] == {
        harness: policy["harnesses"][harness]["qualification"] for harness in enabled}
    for harness, (_, _, executable) in settings.items():
        assert block.get(harness, False) == (harness in enabled)
        if harness in enabled:
            adapter_digest = policy["harnesses"][harness]["adapter"]["digest"]
            path = config / f"{harness}-{adapter_digest}.json"
            assert generated["executor"]["settings"][harness] == {
                "adapter": policy["harnesses"][harness]["adapter"], "environment": ref("test-environment"),
                "composite_definition": str(path), "executable": executable}
        else:
            assert harness not in generated["executor"]["settings"]

    if "antigravity_native_recipe" in definition_refs:
        native_recipe = definition_refs["antigravity_native_recipe"]
        for mismatch in ({"digest": "a" * 64}, {"body": '{"cli_version":"9.9.9"}'}):
            definition_refs["antigravity_native_recipe"] = {**native_recipe, **mismatch}
            with pytest.raises(ValueError, match="does not match the shipping worker"):
                helper.bundle_template(config, package, origin)
        definition_refs["antigravity_native_recipe"] = native_recipe

    # Concrete releases warn. Unpinned versions and stale image digests still fail.
    for harness in enabled:
        versions = allowlist["entries"][0]["harness_versions"]
        version, versions[harness] = versions[harness], "9.9.9"
        allowlist_path.write_text(json.dumps(allowlist))
        helper.prepare(package, work, origin, socket, config, "a" * 64)
        assert f"Warning: template {harness} 9.9.9" in capsys.readouterr().err
        helper.bundle_template(config, package, origin)
        assert f"Warning: template {harness} 9.9.9" in capsys.readouterr().err
        versions[harness] = "latest"
        allowlist_path.write_text(json.dumps(allowlist))
        with pytest.raises(ValueError, match=f"allowlisted {harness} version must be"):
            helper.prepare(package, work, origin, socket, config, "a" * 64)
        with pytest.raises(ValueError, match=f"allowlisted {harness} version must be"):
            helper.bundle_template(config, package, origin)
        versions[harness] = version
    allowlist["entries"][0]["image_digest"] = "sha256:" + "2" * 64
    allowlist_path.write_text(json.dumps(allowlist))
    with pytest.raises(ValueError, match="allowlisted launch image digest"):
        helper.bundle_template(config, package, origin)
    policy_path.unlink()
    helper.atomic_text(original_path, installed.decode())
    helper.prepare(package, work, origin, socket, config, "a" * 64)
    assert (config / "native.json.update").read_bytes() == original
    assert helper.bundle_template(config, package, origin)[1].encode() == original


@pytest.mark.parametrize("provider_records", [False, True])
def test_a_receiver_update_applies_the_bundle_template_and_pulls_its_image_first(tmp_path, monkeypatch, provider_records):
    """LW2 (2026-11-28): a hosted update replaced the worker but kept the template of its first
    install, so it launched an older image than its environment names."""
    import io
    helper = login_helper()
    origin, old_image = "https://worker.example", "registry.invalid/owner/rust@sha256:" + "0" * 64
    new_image = "registry.invalid/owner/rust-node@sha256:" + "1" * 64
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path / "data"))
    monkeypatch.setenv("XDG_STATE_HOME", str(tmp_path / "state"))
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "xdg-config"))
    # The first install: its template names the old image.
    package, config, runtime = hosted_profile(tmp_path, "a" * 64)
    with_template_image(package, old_image)
    socket = tmp_path / "run/aq-sandbox/podman.sock"
    template, _ = helper.prepared_template(package, config, origin, socket)
    native = config / "native.json"
    helper.atomic_text(native, json.dumps(template, indent=2) + "\n")
    (config / "service.toml").write_text(f'profile = "local"\nslots = 1\nnative_template = "{native}"\n')
    (config / "slots/1/worker.toml").write_text(f'server_url = "{origin}"\n')
    (config / "login-sync.json").write_text(json.dumps({"podman": "/opt/podman"}))
    (config / "hosted-install.json").write_text(json.dumps({"origin": origin, "bundle_sha256": "a" * 64}))
    (runtime / "aq-worker").write_text("old worker")
    target = config / "login-sync.py"
    target.write_text("old_receiver = True\n")
    monkeypatch.setattr(helper, "__file__", str(target))
    # Two more hosted profiles on this machine run the same worker file; one is another server's.
    siblings = {}
    for name, sibling_origin in [("sibling", origin), ("elsewhere", "https://other.example")]:
        sibling = tmp_path / name
        sibling.mkdir()
        (sibling / "hosted-install.json").write_text(json.dumps({"origin": sibling_origin, "bundle_sha256": "a" * 64}))
        (sibling / "service.toml").write_text(f'profile = "{name}"\nnative_template = "{sibling / "native.json"}"\n')
        (sibling / "native.json").write_text(json.dumps({"kept": name, "executor": {"settings": {"host": {
            "root": "kept", "helper": {"path": "/old/aq-session-host", "artifact": {"digest": "0" * 64}}}}}}))
        siblings[name] = (sibling / "native.json").read_text()
    (tmp_path / "broken").mkdir()  # no service.toml: reported, and the update still completes
    (tmp_path / "broken/hosted-install.json").write_text(json.dumps({"origin": origin}))
    # The newer bundle names another image, and the installer that pins it.
    newer = tmp_path / "newer"
    shutil.copytree(package, newer)
    with_template_image(newer, new_image)
    (newer / "aq-worker").write_text("#!/bin/sh\necho aq-worker 0.6.0\n")
    (newer / "aq-worker").chmod(0o755)
    archive = tmp_path / "bundle.tar.gz"
    with tarfile.open(archive, "w:gz") as bundle:
        for item in sorted(newer.iterdir()):
            bundle.add(item, arcname=item.name)
    bundle_digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    # The installer ships this checkout's receiver: its update step is the one that runs.
    receiver = SCRIPT.with_name("worker-install-config.py").read_text()
    installer = f"digest='{bundle_digest}'\ncat > c <<'AQ_INSTALL_CONFIG'\n{receiver}AQ_INSTALL_CONFIG\n".encode()
    installer_digest = hashlib.sha256(installer).hexdigest()
    served = {f"{origin}/install/{installer_digest}.sh": installer, f"{origin}/install/{bundle_digest}.tar.gz": archive.read_bytes()}
    class Opener:
        def open(self, url, timeout):
            return io.BytesIO(served[url])
    monkeypatch.setattr(helper.urllib.request, "build_opener", lambda *_args: Opener())
    pinned = "worker.example/owner/rust-node@sha256:" + "1" * 64
    commands, images, pull_fails = [], set(), [True]
    assert not (config / "host").exists(), "legacy installs have no template host root"
    probe_fails = provider_records
    installed_worker = "old worker"
    def run(argv, **_kwargs):
        argv = [str(a) for a in argv]
        commands.append(argv)
        if argv[-1] == "--version":
            return subprocess.CompletedProcess(argv, 0, "aq-worker 0.6.0\n", "")
        if argv[-1] == "ms1-definitions":
            definitions = {"recipe": {"version": "2", "body": json.dumps({"harness_bundle": "fixture"})}} if provider_records else {}
            return subprocess.CompletedProcess(argv, 0, json.dumps(definitions), "")
        if "check-native" in argv:
            candidate = json.loads(Path(argv[-1]).read_text())
            root = Path(candidate["executor"]["settings"]["host"]["root"])
            assert root == config / "host"
            assert root.is_dir() and root.stat().st_mode & 0o777 == 0o700
            assert (config / "state").stat().st_mode & 0o777 == 0o700
        if "check-sandbox-worker" in argv:
            assert pinned in images and argv[-2:] == ["--image", pinned]
            assert (runtime / "aq-worker").read_text() == installed_worker
            assert any("check-native" in command for command in commands)
            if probe_fails:
                return subprocess.CompletedProcess(argv, 1, "", "sandbox_checkpoint_worker_command_unavailable")
        if argv[-3:-1] == ["image", "exists"]:
            return subprocess.CompletedProcess(argv, 0 if argv[-1] in images else 1, "", "")
        if argv[-2] == "pull":
            if pull_fails and pull_fails.pop():
                return subprocess.CompletedProcess(argv, 125, "", "manifest unknown")
            images.add(argv[-1])
        return subprocess.CompletedProcess(argv, 0, "", "")
    monkeypatch.setattr(helper.subprocess, "run", run)
    job = {"kind": "receiver_update_v1", "installer_sha256": installer_digest}

    # A pull that fails leaves the worker and its template as they were, and says why.
    report = helper.run_diagnostic(config, job)
    assert report["ok"] and "was not pulled: manifest unknown" in report["details"]["worker"]["error"], report
    assert (runtime / "aq-worker").read_text() == "old worker"
    assert "rust@sha256:" in native.read_text() and "rust-node" not in native.read_text()
    assert not any("restart" in c for c in commands)
    assert all((tmp_path / name / "native.json").read_text() == text for name, text in siblings.items())
    # The worker service's UMask=0022 is installed regardless: its next restart takes it.
    dropin = tmp_path / "xdg-config/systemd/user/aq-node@config.service.d/60-worktree-umask.conf"
    assert "[Service]\nUMask=0022\n" in dropin.read_text()
    assert ["systemctl", "--user", "daemon-reload"] in commands
    if provider_records:
        report = helper.run_diagnostic(config, job)
        assert "sandbox_checkpoint_worker_command_unavailable" in report["details"]["worker"]["error"]
        assert (runtime / "aq-worker").read_text() == "old worker"
        assert "rust@sha256:" in native.read_text()
        assert not any("restart" in c for c in commands)
        probe_fails = False
        images.clear()  # the next successful receipt exercises the pull path, too

    # Worktrees a worker under the login umask 0002 created (2026-11-28): group-writable.
    state = tmp_path / "state/agent-q/service/config"
    worktree = state / "slots/1/current/git/worktrees/attempt"
    worktree.mkdir(parents=True)
    # A recovery fix must install without consuming stopped source custody.
    custody = {
        state / "slots/1/held": b"copy_back_refused\n",
        state / "slots/1/current/journal.json": b'{"state":"stopped","retention":"pending"}\n',
        worktree / "source.txt": b"retained agent edits\n",
        state / "quarantine/attempt/source.txt": b"quarantined agent edits\n",
    }
    for path, content in custody.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
    for directory in (worktree, worktree.parent, worktree.parent.parent):
        directory.chmod(0o775)
    monkeypatch.setattr(helper, "__file__", str(target))
    commands.clear()
    report = helper.run_diagnostic(config, job)
    assert report["ok"], report
    worker = report["details"]["worker"]
    # The update keeps the worker service's UMask=0022 and tightens what it made before.
    assert "[Service]\nUMask=0022\n" in dropin.read_text()
    assert not worker["umask_dropin_installed"], "already installed by the failed update"
    assert worker["tightened_worktree_dirs"] == 3
    assert all(d.stat().st_mode & 0o777 == 0o755 for d in (worktree, worktree.parent, worktree.parent.parent))
    reload = commands.index(["systemctl", "--user", "daemon-reload"])
    assert worker["image"] == pinned and worker["image_pulled"] and worker["version"] == "aq-worker 0.6.0"
    assert worker.get("sandbox_checkpoint_worker") == ("passed" if provider_records else None)
    updated = json.loads(native.read_text())
    entry, = updated["executor"]["settings"]["host"]["docker_local"]["templates"]
    assert entry == {"image": pinned, "digest": "sha256:" + "1" * 64}
    unpacked = tmp_path / "data/agent-q/installer" / bundle_digest
    assert updated["executor"]["settings"]["host"]["helper"]["path"] == str(unpacked / "aq-session-host")
    # The sibling takes the replaced worker at its next restart, so it gets that worker's session
    # host now; the rest of its template, and another server's profile, are left alone.
    assert worker["repinned_session_hosts"] == ["sibling"] and worker["session_host_repin_failed"] == ["broken"]
    sibling = json.loads((tmp_path / "sibling/native.json").read_text())
    assert sibling["executor"]["settings"]["host"] == {"root": "kept", "helper": updated["executor"]["settings"]["host"]["helper"]}
    assert sibling["kept"] == "sibling"
    assert (tmp_path / "elsewhere/native.json").read_text() == siblings["elsewhere"]
    assert updated["adapter_manifest"] == str(unpacked / "adapter.json")
    assert (unpacked / "adapter.json").stat().st_mode & 0o777 == 0o600
    assert updated["executor"]["settings"]["host"]["docker_local"]["socket"] == str(socket), "the profile's socket is kept"
    assert native.stat().st_mode & 0o777 == 0o600
    assert (runtime / "aq-worker").read_text() == (newer / "aq-worker").read_text()
    # The image is pulled by its digest from AQ's sandbox daemon before the worker restarts.
    cli = ["/opt/podman", "--remote", "--url", "unix://" + str(socket)]
    pull = commands.index(cli + ["pull", pinned])
    restart = next(i for i, c in enumerate(commands) if c[:3] == ["systemctl", "--user", "restart"])
    assert pull < restart and reload < restart and commands[restart][-1] == "aq-node@config.service"
    assert json.loads((config / "hosted-install.json").read_text()) == {"origin": origin, "bundle_sha256": bundle_digest}
    assert (config / "slots/1/worker.toml").read_text() == f'server_url = "{origin}"\n', "the enrollment is kept"
    assert worker["released_slots"] == []
    assert all(path.read_bytes() == content for path, content in custody.items())
    assert not (state / "slots/1/current/server-refused").exists()
    # An image already present is not pulled again.
    monkeypatch.setattr(helper, "__file__", str(target))
    commands.clear()
    installed_worker = (newer / "aq-worker").read_text()
    # A sibling profile can be running from this inode during the second install.
    installed = (runtime / "aq-worker").stat()
    again = helper.run_diagnostic(config, job)["details"]["worker"]
    assert os.path.samestat(installed, (runtime / "aq-worker").stat())
    assert any(c[:3] == ["systemctl", "--user", "restart"] and c[-1] == "aq-node@config.service" for c in commands)
    assert again["image_pulled"] is False and "repinned_session_hosts" not in again
    assert not again["umask_dropin_installed"] and again["tightened_worktree_dirs"] == 0
    assert not any("pull" in c for c in commands)

    # A timer installed before the upgrade still passes the original package.
    # On its next tick the newly installed helper must use the committed bundle
    # for queued terminals, even on a machine without a manual Claude login.
    installed = helper.installed_receiver(target)
    monkeypatch.setattr(installed, "poll_slots", lambda *_: False)
    commands.clear()
    installed.sync_logins(package, config)
    unit = tmp_path / "xdg-config/systemd/user/aq-terminal-relay-local.service"
    assert str(unpacked / "aq-worker") in unit.read_text()
    assert str(package / "aq-worker") not in unit.read_text()
    assert [c for c in commands if "restart" in c] == [
        ["systemctl", "--user", "restart", "aq-terminal-relay-local.service"]
    ]


def test_relay_reconciles_stale_process_without_restarting_a_matching_relay(tmp_path, monkeypatch):
    helper = login_helper()
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path / "data"))
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "xdg"))
    config = tmp_path / "local"
    config.mkdir()
    (config / "service.toml").write_text('profile = "local"\nnative_template = "/fixture/native.json"\n')
    marker = config / "hosted-install.json"
    digest = "d" * 64
    marker.write_text(json.dumps({"bundle_sha256": digest}))
    worker = helper.bundle_directory(digest) / "aq-worker"
    worker.parent.mkdir(parents=True)
    # A copied multi-call coreutils binary refuses to run as aq-worker.
    shutil.copy2(shutil.which("bash"), worker)
    calls = []
    process = subprocess.Popen([worker, "-c", "echo ready; read -r -t 30"],
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def run(args, **kwargs):
        calls.append(args)
        return subprocess.CompletedProcess(args, 0, str(process.pid), "")

    monkeypatch.setattr(helper.subprocess, "run", run)
    try:
        assert process.stdout.readline().strip() == "ready"
        for expected in (True, False):
            calls.clear()
            helper.ensure_terminal_relay(tmp_path, config)
            assert any("restart" in c for c in calls) == expected
            assert helper.terminal_relay_report(config) == "current"
        # Simulate an interrupted rollout with the old process still alive.
        worker.unlink()
        shutil.copy2(shutil.which("bash"), worker)
        assert helper.terminal_relay_report(config) == "stale"
        calls.clear()
        helper.ensure_terminal_relay(tmp_path, config)
        assert calls[-1] == ["systemctl", "--user", "restart", "aq-terminal-relay-local.service"]
    finally:
        process.stdin.close()
        process.stdout.close()
        process.wait(timeout=5)
    # Invalid metadata and missing binaries cannot select an earlier package.
    calls.clear()
    worker.unlink()
    for bad in [digest, "../outside", None, ["invalid"]]:
        marker.write_text(json.dumps({"bundle_sha256": bad}))
        with pytest.raises(ValueError):
            helper.ensure_terminal_relay(tmp_path, config)
    assert not calls

    marker.write_text(json.dumps({"bundle_sha256": digest}))
    worker.symlink_to(shutil.which("bash"))
    host_checks = []
    monkeypatch.setattr(helper, "poll_slots", lambda *_: False)
    monkeypatch.setattr(helper, "ensure_host_terminal", host_checks.append)
    with pytest.raises(ValueError, match="Worker controls"):
        helper.sync_logins(tmp_path, config)
    assert host_checks == [config]
    assert not calls


def test_worker_umask_dropin_makes_new_worktrees_pass_the_result_source_check(tmp_path, monkeypatch):
    """2026-11-28: under the login umask 0002 Git made group-writable worktrees and every attempt
    failed the result source owner/mode check (aq-worker native/result/roots.rs open())."""
    helper = login_helper()
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "xdg-config"))
    monkeypatch.setenv("XDG_STATE_HOME", str(tmp_path / "state"))
    config = tmp_path / "local"
    config.mkdir()
    commands = []
    monkeypatch.setattr(helper.subprocess, "run", lambda argv, **_: commands.append(list(argv)) or subprocess.CompletedProcess(argv, 0, "", ""))
    previous = os.umask(0o002)  # The install runs under Ubuntu's default user umask.
    try:
        assert helper.install_worker_umask(config)
        assert not helper.install_worker_umask(config), "an unchanged drop-in is not rewritten"
    finally:
        os.umask(previous)
    assert commands == [["systemctl", "--user", "daemon-reload"]] * 2
    dropin = tmp_path / "xdg-config/systemd/user/aq-node@local.service.d/60-worktree-umask.conf"
    service = dropin.read_text().split("[Service]\n", 1)[1]
    value, = [line.split("=", 1)[1] for line in service.splitlines() if line.startswith("UMask=")]
    assert value == "0022"

    def passes_result_source_check(path):
        info = path.lstat()
        return path.is_dir() and not path.is_symlink() and info.st_uid == os.geteuid() and info.st_mode & 0o022 == 0

    # What the restarted worker's Git does: the unit's umask replaces the login umask 0002.
    git = tmp_path / "state/agent-q/service/local/slots/1/current/git"
    git.mkdir(parents=True, mode=0o700)
    def git_run(*args):
        subprocess.check_call(["git", *args], cwd=git, preexec_fn=lambda: os.umask(int(value, 8)),
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                              env={**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"})
    git_run("init", "-q", "repo")
    git_run("-C", "repo", "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x")
    git_run("-C", "repo", "worktree", "add", "-q", str(git / "worktrees/attempt"))
    assert passes_result_source_check(git) and passes_result_source_check(git / "worktrees/attempt")

    # Earlier worktrees, made under 0002, are tightened; symlinks and other users' paths are not.
    old = tmp_path / "state/agent-q/service/local/nodes/2/slots/2/current/git/worktrees/old"
    old.mkdir(parents=True)
    old.chmod(0o777)
    old.parent.chmod(0o775)
    outside = tmp_path / "outside"
    outside.mkdir()
    outside.chmod(0o777)
    (old / "link").symlink_to(outside, target_is_directory=True)
    archived = tmp_path / "state/agent-q/service/local/slots/1/archive/20261128T000000Z-abcd"
    archived.mkdir(parents=True)
    archived.chmod(0o775)
    assert not passes_result_source_check(old)
    assert helper.tighten_slot_worktrees(config) == 2
    assert passes_result_source_check(old) and passes_result_source_check(old.parent)
    assert old.stat().st_mode & 0o777 == 0o755
    assert outside.stat().st_mode & 0o777 == 0o777, "a symlinked directory is not followed"
    assert archived.stat().st_mode & 0o777 == 0o775, "only the slots' current Git roots change"
    assert helper.tighten_slot_worktrees(config) == 0


def test_an_update_stops_the_running_workers_before_replacing_their_files(host):
    profile = host["home"] / ".config/agent-q/service/local"
    profile.mkdir(parents=True)
    (profile / "service.toml").write_text("")
    runtime = host["home"] / ".local/share/agent-q/runtime"
    runtime.mkdir(parents=True)
    for name in ("aq-worker", "aq-session-host", "aq-agent", "aq-git"):
        (runtime / name).write_text("an older build of " + name)
    active = "aq-node@local.service aq-node@other.service"
    with with_socket(host):
        result = run(host, env={"STUB_ACTIVE": active})
    assert result.returncode == 0, result.stderr
    assert (runtime / "aq-agent").read_bytes() == (host["bundle"] / "aq-agent").read_bytes()
    systemd = [c["args"] for c in calls(host) if c["name"] == "systemctl"]
    stops = [a[-1] for a in systemd if "stop" in a]
    starts = [a[-1] for a in systemd if "start" in a]
    assert stops == ["aq-node@local.service", "aq-node@other.service"], result.stdout
    assert starts == ["aq-node@other.service"], "this profile's service is started by `service install`"
    order = [c["name"] + " " + " ".join(c["args"][:2]) for c in calls(host)]
    assert order.index("systemctl --user stop") < order.index("aq-worker service install")
    # The same bundle again changes nothing, so nothing is stopped.
    with with_socket(host):
        again = run(host, env={"STUB_ACTIVE": active})
    assert again.returncode == 0, again.stderr
    assert len([c for c in calls(host) if c["name"] == "systemctl" and "stop" in c["args"]]) == 2



def test_the_remote_check_reports_what_the_worker_service_says_without_secrets(tmp_path, monkeypatch):
    helper = login_helper()
    config = tmp_path / "local"
    (config / "state").mkdir(parents=True, mode=0o700)
    present = tmp_path / "present"
    present.write_text("")
    native = {"state_dir": str(config / "state"), "git_root": str(config / "state/git"), "adapter_manifest": str(present),
              "inventory_definition": str(tmp_path / "absent.json"),
              "executor": {"composite_definition": str(present), "settings": {"host": {
                  "docker_local": {"socket": str(present)},
                  "helper": {"path": str(present)}, "tmux": {"path": str(present)}}}}}
    (config / "native.json").write_text(json.dumps(native))
    (config / "service.toml").write_text(f'slots = 1\nnative_template = "{config / "native.json"}"\n')
    log = "attempt failed: No such file or directory\ntoken " + "".join(("sk-", "ant-", "oat01-", "abcDEF_123")) + " seen\n" + "x" * 500 + "\n"
    def fake_run(argv, **_):
        out = {"systemctl": "active\n", "journalctl": log}.get(Path(argv[0]).name, "aq-worker 0.5.1+abc\n")
        return subprocess.CompletedProcess(argv, 0, stdout=out, stderr="")
    monkeypatch.setattr(helper.subprocess, "run", fake_run)
    report = helper.worker_service_report(config)
    assert report["umask"] is None, "systemctl named no umask"
    assert report["active"] == "active" and report["version"] == "aq-worker 0.5.1+abc"
    assert "measurement" not in report
    assert report["missing"] == ["inventory_definition"]
    assert report["state_dir"] == {"mode": "0o700", "holds_git_root": True}
    assert report["log"][0] == "attempt failed: No such file or directory"
    assert report["log"][1] == "token [redacted] seen" and len(report["log"][2]) == 240
    assert len(json.dumps(report)) < 12000



def test_the_startup_check_reports_a_umask_that_makes_writable_worktrees(tmp_path, monkeypatch):
    """2026-11-28: a worker service under umask 0002 fails every attempt's result source check;
    the remote startup check says so instead of passing."""
    helper = login_helper()
    config = tmp_path / "local"
    config.mkdir()
    status = tmp_path / "status"
    replies = {}
    def fake_run(argv, **_):
        prop = next((a for a in argv if a.startswith("--property=")), "")
        return subprocess.CompletedProcess(argv, 0, stdout=replies.get(prop, ""), stderr="")
    monkeypatch.setattr(helper.subprocess, "run", fake_run)
    real_path = helper.Path
    monkeypatch.setattr(helper, "Path", lambda p, *rest: status if str(p) == "/proc/42/status" else real_path(p, *rest))
    run = lambda *argv: fake_run(argv).stdout
    # The running worker's own umask is what counts.
    replies.update({"--property=MainPID": "42\n", "--property=UMask": "0022\n"})
    status.write_text("Name:\taq-worker\nUmask:\t0002\n")
    assert helper.service_umask("aq-node@local.service", run) == {"value": "0002", "source": "process", "too_permissive": True}
    # A stopped worker: the unit's, drop-ins included.
    replies["--property=MainPID"] = "0\n"
    assert helper.service_umask("aq-node@local.service", run) == {"value": "0022", "source": "unit", "too_permissive": False}
    replies["--property=UMask"] = "0002\n"
    assert helper.service_umask("aq-node@local.service", run)["too_permissive"]
    # sandbox_startup_v1: a passing sandbox check fails on the worker's umask.
    monkeypatch.setattr(helper, "sandbox_diagnostics", lambda _config: {"ok": True, "phase": "complete", "details": {}})
    monkeypatch.setattr(helper, "worker_service_report", lambda _config: {"umask": {"value": "0002", "source": "process", "too_permissive": True}})
    report = helper.run_diagnostic(config, {"kind": "sandbox_startup_v1"})
    assert not report["ok"] and report["phase"] == "worker_umask"
    assert "umask 0002" in report["error"] and "owner/mode" in report["error"] and "UMask=0022" in report["error"]
    monkeypatch.setattr(helper, "worker_service_report", lambda _config: {"umask": {"value": "0022", "source": "process", "too_permissive": False}})
    assert helper.run_diagnostic(config, {"kind": "sandbox_startup_v1"})["ok"]


@pytest.mark.parametrize("key", ["nodes", "slots"])
def test_hosted_install_node_count_preserves_each_enrollment(tmp_path, key):
    (tmp_path / "bootstrap.json").write_text(json.dumps({"manual_sessions": False}))
    (tmp_path / "service.toml").write_text(f"{key} = 2\n")
    for node in (1, 2):
        path = tmp_path / f"slots/{node}/worker.toml"
        path.parent.mkdir(parents=True)
        path.write_text(f"credential = 'node-{node}'\n")
    argv = [sys.executable, str(SCRIPT.with_name("worker-install-config.py")),
            "configure", str(tmp_path), str(tmp_path), "https://worker.example",
            "/usr/bin/podman", "2", "a" * 64]
    result = subprocess.run(argv, capture_output=True, text=True, timeout=20)
    assert result.returncode == 0, result.stderr
    assert tomllib.loads((tmp_path / "service.toml").read_text()) == {key: 2}
    for node in (1, 2):
        assert (tmp_path / f"slots/{node}/worker.toml").read_text() == f"credential = 'node-{node}'\n"


def test_a_node_git_section_gets_one_repository_directory_per_profile(tmp_path, monkeypatch):
    """Spec 0016 §5.3: a node_git template keeps node_git and gets the profile's
    node-wide repository directory; a template without it gets none."""
    module = login_helper()
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    for node_git in (None, {"repositories": "/bundle/node_git", "git": "/usr/bin/git"}):
        root = tmp_path / ("with" if node_git else "without")
        package, work, config = (root / name for name in ("package", "work", "config"))
        for directory in (package, work, config):
            directory.mkdir(parents=True)
        for name in ("adapter.json", "composite.json", "inventory.json"):
            (package / name).write_text("{}")
        native = {"executor": {"settings": {"host": {
            "docker_local": {"templates": [{"image": "registry.example/aq/sandbox"}]}, "helper": {}, "tmux": {},
        }}}}
        if node_git:
            native["node_git"] = dict(node_git)
        (package / "native.json").write_text(json.dumps(native))
        module.prepare(package, work, "https://worker.example", tmp_path / "podman.sock", config, "a" * 64)
        written = json.loads((work / "native.json").read_text())
        if node_git:
            assert written["node_git"] == {"repositories": str(config / "state/node-git"), "git": "/usr/bin/git"}
        else:
            assert "node_git" not in written


def test_installer_waits_for_a_fresh_inventory_report(monkeypatch, tmp_path):
    spec = importlib.util.spec_from_file_location(
        "worker_install_config", SCRIPT.with_name("worker-install-config.py")
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    stale = {"recorded_at_ms": 80, "expires_at_ms": 110}
    fresh = {"recorded_at_ms": 95, "expires_at_ms": 110}
    expired = {"recorded_at_ms": 95, "expires_at_ms": 100}
    future = {"recorded_at_ms": 101, "expires_at_ms": 110}
    reports = iter([None, stale, expired, future, fresh])
    monkeypatch.setattr(
        module, "inventory_status",
        lambda *_: {"server_time_ms": 100, "accepted": next(reports)},
    )
    import time

    monkeypatch.setattr(time, "sleep", lambda _: None)
    module.wait_for_inventory(tmp_path, 90)
    assert next(reports, None) is None


def test_inventory_wait_reports_only_rejections_since_startup(monkeypatch, tmp_path):
    helper = login_helper()
    import time

    clock = [0]
    monkeypatch.setattr(time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(time, "sleep", lambda seconds: clock.__setitem__(0, clock[0] + seconds))
    rejections = iter([95, 80])
    def status(*_):
        return {"server_time_ms": 100, "rejection": {
            "observed_at_ms": next(rejections, 80), "stage": "publish_inventory",
            "status": 409, "code": "inventory_refused", "request_id": "test-request",
        }}
    monkeypatch.setattr(helper, "inventory_status", status)
    with pytest.raises(ValueError, match=r"^AQ rejected inventory at publish inventory \(HTTP 409, inventory_refused, request test-request\)\.$"):
        helper.wait_for_inventory(tmp_path, 90)


def test_restaged_bundle_keeps_host_pins_and_takes_worker_and_installer_files(host, monkeypatch):
    base, original, _ = downloadable_bundle(host, monkeypatch)
    spec = importlib.util.spec_from_file_location("prepare_restage", SCRIPT.with_name("prepare-worker-install.py"))
    prepare = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(prepare)
    (original / "worker-install-config.py").write_text("# an older receiver\n")
    (original / "sandbox-daemon/stale").write_text("removed upstream")
    template = json.loads((original / "native.json").read_text())  # a node_git base with the old 30 s limit
    template["node_git"] = {"repositories": "/bundle/node_git", "command_timeout_ms": 30000}
    (original / "native.json").write_text(json.dumps(template))
    with tarfile.open(base, "w:gz") as archive:  # the base as an older revision published it
        for item in sorted(original.iterdir()):
            archive.add(item, arcname=item.name)
    worker = host["tmp"] / "new-aq-worker"
    worker.write_text("#!/bin/sh\necho 'aq-worker 0.5.1+" + "c" * 40 + "'\n")
    worker.chmod(0o755)
    output, manifest = host["tmp"] / "gateway", host["tmp"] / "install-manifest.json"
    published = prepare.restage(argparse.Namespace(
        base_bundle=base, worker=worker, output=output, manifest=manifest, max_workspace_bytes=402653184,
        git_command_timeout_ms=1800000))
    assert json.loads(manifest.read_text()) == published and published["worker_revision"] == "c" * 40
    assert not (output / "nginx.conf").exists()
    bundle = output / "install" / (published["bundle_sha256"] + ".tar.gz")
    installer = (output / "install" / (published["installer_sha256"] + ".sh")).read_text()
    assert hashlib.sha256(bundle.read_bytes()).hexdigest() == published["bundle_sha256"]
    assert f"digest='{published['bundle_sha256']}'" in installer
    restaged = host["tmp"] / "restaged"
    with tarfile.open(bundle) as archive:
        archive.extractall(restaged, filter="data")
    kept = sorted(p.relative_to(original) for p in original.rglob("*") if p.is_file())
    now = sorted(p.relative_to(restaged) for p in restaged.rglob("*") if p.is_file())
    assert now == [p for p in kept if p != Path("sandbox-daemon/stale")]
    for rel in now:
        if rel.parts[0] in prepare.CHECKOUT_FILES:
            source = ROOT / ("packaging/windows" if rel.name.endswith(".ps1") else "scripts" if rel.parts[0] == "sandbox-daemon" else "packaging/service") / rel
            assert (restaged / rel).read_bytes() == source.read_bytes(), rel
        elif rel.name == "aq-worker":
            assert (restaged / rel).read_bytes() == worker.read_bytes() and (restaged / rel).stat().st_mode & 0o111
        elif rel.name == "native.json":
            native = json.loads((restaged / rel).read_text())
            assert native["executor"]["settings"]["host"]["max_workspace_bytes"] == 402653184
            del native["executor"]["settings"]["host"]["max_workspace_bytes"]
            base_native = json.loads((original / rel).read_text())
            assert native["node_git"]["command_timeout_ms"] == 1800000
            native["node_git"]["command_timeout_ms"] = base_native["node_git"]["command_timeout_ms"]
            assert native == base_native
        else:
            assert (restaged / rel).read_bytes() == (original / rel).read_bytes(), rel

    plain = prepare.restage(argparse.Namespace(
        base_bundle=base, worker=worker, output=output, manifest=manifest, max_workspace_bytes=None))
    with tarfile.open(output / "install" / (plain["bundle_sha256"] + ".tar.gz")) as archive:
        assert archive.extractfile("native.json").read() == (original / "native.json").read_bytes()

    # R3 (2026-12-20): the session host built with the worker replaces the base's and is pinned.
    session_host = host["tmp"] / "new-aq-session-host"
    session_host.write_text("a session host built with the new worker")
    rolled = prepare.restage(argparse.Namespace(
        base_bundle=base, worker=worker, session_host=session_host, output=output, manifest=manifest))
    with tarfile.open(output / "install" / (rolled["bundle_sha256"] + ".tar.gz")) as archive:
        shipped = archive.extractfile("aq-session-host").read()
        assert archive.getmember("aq-session-host").mode & 0o111
        native = json.loads(archive.extractfile("native.json").read())
    assert shipped == session_host.read_bytes() != (original / "aq-session-host").read_bytes()
    helper_pin = native["executor"]["settings"]["host"]["helper"]
    assert helper_pin["artifact"]["digest"].removeprefix("sha256:") == hashlib.sha256(shipped).hexdigest()
    base_native = json.loads((original / "native.json").read_text())
    base_pin = base_native["executor"]["settings"]["host"]["helper"]
    assert helper_pin["path"] == base_pin["path"] and helper_pin["artifact"]["digest"] != base_pin["artifact"]["digest"]
    helper_pin["artifact"]["digest"] = base_pin["artifact"]["digest"]
    assert native == base_native, "nothing else of the template changes"



class ImageRegistry:
    """A loopback source registry, and a gateway in front of it that serves only the paths its
    nginx.conf allowlists, re-read when nginx is reloaded (as a running nginx does)."""

    def __init__(self, tmp_path):
        import http.server
        import threading
        self.content = {"/v2/": b"{}"}
        self.unserved_at_gateway = set()
        self.calls = tmp_path / "nginx-calls"
        self.calls.write_text("")
        self.conf = tmp_path / "gateway/nginx.conf"
        self.reloads, self.allowed = None, set()
        self.servers = [http.server.ThreadingHTTPServer(("127.0.0.1", 0), self.handler(gateway)) for gateway in (False, True)]
        for server in self.servers:
            threading.Thread(target=server.serve_forever, daemon=True).start()
        self.registry, gateway = (f"127.0.0.1:{s.server_address[1]}" for s in self.servers)
        self.gateway_url = "http://" + gateway

    def add_image(self, repo, blobs, served=True):
        """The image `repo` with `blobs` (its config first); the registry lacks them unless `served`."""
        layers = {"sha256:" + hashlib.sha256(blob).hexdigest(): blob for blob in blobs}
        config, *rest = layers
        raw = json.dumps({"schemaVersion": 2, "config": {"digest": config, "size": len(layers[config])},
                          "layers": [{"digest": d, "size": len(layers[d])} for d in rest]}).encode()
        digest = "sha256:" + hashlib.sha256(raw).hexdigest()
        image = {f"/v2/{repo}/manifests/{digest}": raw, **{f"/v2/{repo}/blobs/{d}": blob for d, blob in layers.items()}}
        self.content.update(image if served else dict(list(image.items())[:1]))
        return f"{self.registry}/{repo}@{digest}", digest, sorted(["/v2/", *image])

    def handler(self, gateway):
        import http.server
        import re
        registry = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                if gateway:
                    seen = registry.calls.read_text().count("-s reload")
                    if registry.reloads != seen:
                        registry.reloads = seen
                        registry.allowed = set(re.findall(r"location = (/v2/\S*) \{", registry.conf.read_text()))
                served = self.path in registry.allowed and self.path not in registry.unserved_at_gateway
                body = registry.content.get(self.path) if not gateway or served else None
                self.send_response(200 if body is not None else 404)
                if body is not None and "/blobs/" in self.path:
                    self.send_header("Docker-Content-Digest", self.path.rsplit("/", 1)[1])
                self.send_header("Content-Length", str(len(body or b"")))
                self.end_headers()
                self.wfile.write(body or b"")
        return Handler


def gateway_base_bundle(tmp_path, image, digest):
    """A published bundle whose native template names `image`, with the files a restage replaces."""
    base = tmp_path / ("base-" + digest[-8:])
    (base / "sandbox-daemon").mkdir(parents=True, exist_ok=True)
    for name in ("aq-install.sh", "worker-install-config.py", "aq-wsl-autostart.ps1", "aq-worker"):
        (base / name).write_text("older " + name)
    native = {"executor": {"settings": {"host": {"docker_local": {"templates": [{"image": image, "digest": digest}]}}}}}
    (base / "native.json").write_text(json.dumps(native))
    archive = base.with_suffix(".tar.gz")
    with tarfile.open(archive, "w:gz") as bundle:
        for item in sorted(base.iterdir()):
            bundle.add(item, arcname=item.name)
    return archive


def test_bundles_declare_the_environment_requirements_of_aq_ms1_docker_local_claude(host, monkeypatch):
    """--environment-requirements sets docker_local.environment_requirements (the field the worker
    reads on main) for the environments it names, in a full build and in a restage; the template's
    other environments keep theirs, and a restage without it keeps native.json byte for byte."""
    declaration = SCRIPT.with_name("environment-requirements.json")
    # No container_runtime: an attempt sandbox gets none (docs/operations/environment-requirements.md).
    claude = [{"requirement": "toolchain", "path": "/opt/aq-rust"},
              {"requirement": "toolchain", "path": "/opt/aq-rust/public-crates.tar"}]
    assert json.loads(declaration.read_text()) == {"aq-ms1-docker-local-claude": claude}
    other = {"other-env": [{"requirement": "toolchain", "path": "/opt/other"}]}
    _, original, _ = downloadable_bundle(host, monkeypatch)
    spec = importlib.util.spec_from_file_location("prepare_requirements", SCRIPT.with_name("prepare-worker-install.py"))
    prepare = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(prepare)
    monkeypatch.setattr(prepare, "registry_paths", lambda *_: ("127.0.0.1:5000", ["/v2/"]))
    assert prepare.environment_requirements(declaration) == {"aq-ms1-docker-local-claude": claude}

    # A full build: the host native template declares another environment; the bundle adds claude's.
    bundle, service = host["bundle"], host["tmp"] / "service.toml"
    source = json.loads((bundle / "native.json").read_text())
    source["executor"]["settings"]["host"]["docker_local"]["environment_requirements"] = other
    (bundle / "native.json").write_text(json.dumps(source))
    output = host["tmp"] / "download-with-requirements"
    prepare.build(argparse.Namespace(
        runtime=bundle, worker=bundle / "aq-worker", service=service, podman=host["tmp"] / "podman",
        output=output, codex_helpers=bundle / "helpers", listen="127.0.0.1:28443", worker_port=28081,
        tls_cert=None, tls_key=None, environment_requirements=declaration))
    built, = (output / "install").glob("*.tar.gz")
    with tarfile.open(built) as archive:
        native = json.loads(archive.extractfile("native.json").read())
    docker = native["executor"]["settings"]["host"]["docker_local"]
    assert docker["environment_requirements"] == {**other, "aq-ms1-docker-local-claude": claude}
    without = json.loads((original / "native.json").read_text())
    del docker["environment_requirements"]
    assert native == without, "nothing else of the template changes"

    # A restage of a base that already declares another environment and an older claude entry.
    worker = host["tmp"] / "restage-aq-worker"
    worker.write_text("#!/bin/sh\necho 'aq-worker 0.5.1+" + "d" * 40 + "'\n")
    worker.chmod(0o755)
    base = gateway_base_bundle(host["tmp"], "127.0.0.1:5000/aq/sandbox@sha256:" + "b" * 64, "sha256:" + "b" * 64)
    unpacked = host["tmp"] / "requirements-base"
    with tarfile.open(base) as archive:
        archive.extractall(unpacked, filter="data")
    base_native = json.loads((unpacked / "native.json").read_text())
    base_native["executor"]["settings"]["host"]["docker_local"]["environment_requirements"] = {
        **other, "aq-ms1-docker-local-claude": [{"requirement": "toolchain", "path": "/opt/old-rust"}]}
    (unpacked / "native.json").write_text(json.dumps(base_native, separators=(",", ":")))
    with tarfile.open(base, "w:gz") as archive:
        for item in sorted(unpacked.iterdir()):
            archive.add(item, arcname=item.name)
    restaged_output = host["tmp"] / "restage-with-requirements"

    def restage(**options):
        published = prepare.restage(argparse.Namespace(
            base_bundle=base, worker=worker, output=restaged_output, manifest=None, **options))
        with tarfile.open(restaged_output / "install" / (published["bundle_sha256"] + ".tar.gz")) as archive:
            return archive.extractfile("native.json").read()

    assert restage() == (unpacked / "native.json").read_bytes()
    native = json.loads(restage(environment_requirements=declaration))
    assert native["executor"]["settings"]["host"]["docker_local"]["environment_requirements"] == {
        **other, "aq-ms1-docker-local-claude": claude}
    native["executor"]["settings"]["host"]["docker_local"]["environment_requirements"] = \
        base_native["executor"]["settings"]["host"]["docker_local"]["environment_requirements"]
    assert native == base_native

    # A declaration the worker would refuse when it loads the template publishes nothing.
    published = sorted((restaged_output / "install").iterdir())
    invalid = host["tmp"] / "invalid-requirements.json"
    for declared in (
        {},
        {"aq-ms1-docker-local-claude": []},
        {"aq-ms1-docker-local-claude": [{"requirement": "cargo_cache", "path": "/opt/aq-rust"}]},
        {"aq-ms1-docker-local-claude": [{"requirement": "toolchain", "path": "opt/aq-rust"}]},
        {"aq-ms1-docker-local-claude": [{"requirement": "toolchain", "path": "/opt/../aq-rust"}]},
        {"aq-ms1-docker-local-claude": [{"requirement": "toolchain", "path": "/opt/aq-rust/"}]},
        {"aq-ms1-docker-local-claude": [{"requirement": "toolchain", "path": "/" + "a" * 255}]},
        {"aq-ms1-docker-local-claude": [{"requirement": "toolchain", "path": "/opt/aq-rust", "mode": "ro"}]},
        {"aq-ms1-docker-local-claude": [{"requirement": "toolchain", "path": "/opt"}] * 17},
        {"": claude},
        {f"env-{n}": claude for n in range(16)},  # 18 with the base's two environments
    ):
        invalid.write_text(json.dumps(declared))
        with pytest.raises(ValueError):
            restage(environment_requirements=invalid)
    assert sorted((restaged_output / "install").iterdir()) == published


def test_publishing_a_bundle_makes_the_gateway_serve_its_template_image_first(tmp_path, monkeypatch):
    """2026-11-28: the gateway allowlisted only an older template's manifest and blobs, so every
    machine told to update answered 404 pulling the bundle's template image."""
    import re
    import urllib.error
    import urllib.request
    spec = importlib.util.spec_from_file_location("prepare_gateway", SCRIPT.with_name("prepare-worker-install.py"))
    prepare = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(prepare)
    monkeypatch.setattr(prepare, "GATEWAY_RETRY_SECS", 0)
    gateway = tmp_path / "gateway"
    gateway.mkdir()
    source = ImageRegistry(tmp_path)
    try:
        old_image, old_digest, old_paths = source.add_image("owner/claude-rust", [b"old config", b"shared layer"])
        image, digest, paths = source.add_image("owner/rust-node", [b"new config", b"shared layer", b"node layer"])
        # The running gateway was configured for the older template.
        listener = argparse.Namespace(listen="127.0.0.1:28443", worker_port=28081, tls_cert=None, tls_key=None, output=gateway)
        (gateway / "nginx.conf").write_text(prepare.nginx_config(listener, source.registry, old_paths))
        nginx = tmp_path / "nginx"
        nginx.write_text(f'#!/bin/sh\necho "$@" >> {source.calls}\ncase "$*" in *" -t "*) exit "${{FAKE_NGINX_T:-0}}";; esac\n')
        nginx.chmod(0o755)
        with pytest.raises(urllib.error.HTTPError, match="404"):
            urllib.request.urlopen(source.gateway_url + paths[-1], timeout=5)
        worker = tmp_path / "aq-worker"
        worker.write_text("#!/bin/sh\necho 'aq-worker 0.6.0+" + "d" * 40 + "'\n")
        worker.chmod(0o755)
        manifest = tmp_path / "install-manifest.json"

        def restage(image, digest):
            return prepare.restage(argparse.Namespace(
                base_bundle=gateway_base_bundle(tmp_path, image, digest), worker=worker, output=gateway,
                manifest=manifest, max_workspace_bytes=None, gateway_url=source.gateway_url, nginx=nginx))

        published = restage(image, digest)
        assert json.loads(manifest.read_text()) == published
        # The gateway serves exactly the new template's manifest and all its blobs; the rest of its
        # configuration is kept.
        conf = (gateway / "nginx.conf").read_text()
        assert conf == prepare.nginx_config(listener, source.registry, paths)
        assert re.findall(r"location = (/v2/\S*) \{ limit_except GET", conf) == paths and len(paths) == 5
        assert source.calls.read_text().splitlines() == [f"-p {gateway}/ -c nginx.conf -t -q", f"-p {gateway}/ -c nginx.conf -s reload"]
        for path in paths:
            with urllib.request.urlopen(source.gateway_url + path, timeout=5) as response:
                assert response.read() == source.content[path]

        # A template image whose blobs cannot be served is refused before anything is published.
        missing, missing_digest, _ = source.add_image("owner/rust-gpu", [b"gpu config", b"gpu layer"], served=False)
        before = sorted((gateway / "install").iterdir())
        manifest.write_text("kept")
        with pytest.raises(ValueError, match="does not serve 2 of the 4 paths"):
            restage(missing, missing_digest)
        assert (gateway / "nginx.conf").read_text() == conf
        with urllib.request.urlopen(source.gateway_url + paths[-1], timeout=5) as response:
            assert response.read() == source.content[paths[-1]]
        assert sorted((gateway / "install").iterdir()) == before and manifest.read_text() == "kept"
        # A configuration nginx refuses is put back, and nothing is published.
        monkeypatch.setenv("FAKE_NGINX_T", "1")
        with pytest.raises(ValueError, match="did not take its new image routes"):
            restage(old_image, old_digest)
        assert (gateway / "nginx.conf").read_text() == conf
        assert sorted((gateway / "install").iterdir()) == before and manifest.read_text() == "kept"
    finally:
        for server in source.servers:
            server.shutdown()


def test_restage_replaces_the_template_with_an_allowlisted_build_the_gateway_serves(tmp_path, monkeypatch):
    """A release ships a template built from a runtime bundle that pins OpenCode and Antigravity:
    the restaged native template names it, and the gateway must serve its manifest and blobs."""
    import re
    spec = importlib.util.spec_from_file_location("prepare_template", SCRIPT.with_name("prepare-worker-install.py"))
    prepare = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(prepare)
    monkeypatch.setattr(prepare, "GATEWAY_RETRY_SECS", 0)
    import runpy
    resolve = runpy.run_path(str(ROOT / "packaging/sandbox/catalog_pins.py"))["resolve"]
    pins = resolve(json.loads((ROOT / "packaging/sandbox/pins.json").read_text()), json.loads((ROOT / "crates/aq-harness-catalog/harness-catalog.json").read_text()))["inputs"]
    gateway = tmp_path / "gateway"
    gateway.mkdir()
    source = ImageRegistry(tmp_path)
    try:
        old, old_digest, old_paths = source.add_image("aq/template", [b"old config", b"shared layer"])
        new, new_digest, new_paths = source.add_image("aq/template", [b"new config", b"shared layer", b"harness layer"])
        no_blob, no_blob_digest, _ = source.add_image("aq/template", [b"unserved config", b"unserved layer"], served=False)
        no_manifest, no_manifest_digest, _ = source.add_image("aq/template", [b"orphan config", b"orphan layer"])
        manifest_path = f"/v2/aq/template/manifests/{no_manifest_digest}"
        source.unserved_at_gateway.add(manifest_path)
        listener = argparse.Namespace(listen="127.0.0.1:28443", worker_port=28081, tls_cert=None, tls_key=None, output=gateway)
        (gateway / "nginx.conf").write_text(prepare.nginx_config(listener, source.registry, old_paths))
        nginx = tmp_path / "nginx"
        nginx.write_text(f'#!/bin/sh\necho "$@" >> {source.calls}\n')
        nginx.chmod(0o755)
        harnesses = {name: pins[name]["version"] for name in ("codex", "claude", "opencode", "antigravity")}
        allowlist = tmp_path / "allowlist.json"
        allowlist.write_text(json.dumps({"schema_version": 1, "entries": [
            {"name": "aq-tools", "version": "1", "image_digest": old_digest, "harness_versions": {"codex": harnesses["codex"]}},
            {"name": "aq-tools", "version": "2", "image_digest": new_digest, "harness_versions": harnesses},
            {"name": "aq-tools", "version": "3", "image_digest": new_digest, "harness_versions": {**harnesses, "antigravity": "mismatched-version"}},
            {"name": "aq-tools", "version": "4", "image_digest": no_blob_digest, "harness_versions": harnesses},
            {"name": "aq-tools", "version": "5", "image_digest": no_manifest_digest, "harness_versions": harnesses},
            {"name": "aq-tools", "version": "6", "image_digest": old_digest, "harness_versions": harnesses},
        ]}))
        worker = tmp_path / "aq-worker"
        worker.write_text("#!/bin/sh\necho 'aq-worker 0.6.0+" + "e" * 40 + "'\n")
        worker.chmod(0o755)
        manifest = tmp_path / "install-manifest.json"
        base = gateway_base_bundle(tmp_path, old, old_digest)

        def restage(template, image, gateway_url=source.gateway_url):
            return prepare.restage(argparse.Namespace(
                base_bundle=base, worker=worker, output=gateway, manifest=manifest, max_workspace_bytes=None,
                gateway_url=gateway_url, nginx=nginx, template=template, template_allowlist=allowlist,
                template_image=image))

        with pytest.raises(ValueError, match="requires --gateway-url"):
            restage("aq-tools@2", new, gateway_url=None)
        assert not (gateway / "install").exists() and not manifest.exists()

        published = restage("aq-tools@2", new)
        with tarfile.open(gateway / "install" / (published["bundle_sha256"] + ".tar.gz")) as archive:
            native = json.load(archive.extractfile("native.json"))
            bundled_allowlist = json.load(archive.extractfile("template-allowlist.json"))
        assert bundled_allowlist == {"schema_version": 1, "entries": [
            {"name": "aq-tools", "version": "2", "image_digest": new_digest, "harness_versions": harnesses},
        ]}
        host = native["executor"]["settings"]["host"]
        assert host["docker_local"]["templates"] == [{"image": new, "digest": new_digest}]
        assert host["template"] == new_digest and new.endswith("@" + new_digest)
        conf = (gateway / "nginx.conf").read_text()
        assert re.findall(r"location = (/v2/\S*) \{ limit_except GET", conf) == new_paths

        before = sorted((gateway / "install").iterdir())
        manifest.write_text("kept")
        refusals = [
            ("aq-tools@3", new, re.escape(f'does not carry antigravity {harnesses["antigravity"]}')),
            ("aq-tools@1", old, re.escape(f'does not carry opencode {harnesses["opencode"]}')),
            ("aq-tools@6", old, "already names"),
            ("aq-tools@2", old, "by its allowlisted digest"),
            ("aq-tools@9", new, "no single entry aq-tools@9"),
            ("aq-tools@4", no_blob, "does not serve 2 of the 4 paths"),  # its blobs are missing
            ("aq-tools@5", no_manifest, "does not serve 1 of the 4 paths"),
        ]
        for template, image, refusal in refusals:
            with pytest.raises(ValueError, match=refusal):
                restage(template, image)
            assert sorted((gateway / "install").iterdir()) == before and manifest.read_text() == "kept"
            assert (gateway / "nginx.conf").read_text() == conf
        del source.content[manifest_path]
        with pytest.raises(ValueError, match="does not serve the image manifest"):
            restage("aq-tools@5", no_manifest)
        with pytest.raises(ValueError, match="together"):
            restage("aq-tools@2", None)

        base = gateway / "install" / (published["bundle_sha256"] + ".tar.gz")
        carried = prepare.restage(argparse.Namespace(base_bundle=base, worker=worker, output=gateway,
                                  manifest=manifest, gateway_url=source.gateway_url, nginx=nginx))
        with tarfile.open(gateway / "install" / (carried["bundle_sha256"] + ".tar.gz")) as archive:
            assert json.load(archive.extractfile("template-allowlist.json")) == bundled_allowlist
        allowlist.write_text(json.dumps({"schema_version": 1, "entries": [
            {"name": "aq-tools", "version": "2", "image_digest": old_digest, "harness_versions": harnesses},
        ]}))
        with pytest.raises(ValueError, match="bump the template version"):
            restage("aq-tools@2", old)
    finally:
        for server in source.servers:
            server.shutdown()


@pytest.mark.parametrize("state", ["stopped", "running", "unknown"])
@pytest.mark.parametrize("reused", [False, True])
def test_available_slot_diagnosis_preserves_scoped_evidence(held_slot_receiver, state, reused):
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    evidence = {
        "state": state, "reason": "physical_stop_missing" if state == "unknown" else None,
        "launched": True, "boot_id": job["boot_id"], "generation": job["expected_generation"],
        "journal_revision": 18, "stop_proof_digest": "b" * 64 if state == "stopped" else None,
        "reused_by_attempt_id": str(uuid.uuid4()) if reused else None,
        "inventory_stale": True if state == "running" else None,
    }
    diagnosis.update(hold_code=None, hold_attempt_id=None, journal_attempt=None,
                     available_slot=evidence, missing_evidence=evidence["reason"])
    result = poll(diagnosis)["report"]["details"]
    assert result == {"status": "observed", "diagnosis": diagnosis}
    assert len(calls()) == 1


@pytest.mark.parametrize("case", ["boot", "generation", "no_proof", "unknown_with_proof", "historical_start"])
def test_available_slot_diagnosis_refuses_unproven_stop(held_slot_receiver, case):
    _, job, diagnosis, _, poll, _ = held_slot_receiver
    evidence = {
        "state": "stopped", "reason": None, "launched": True,
        "boot_id": job["boot_id"], "generation": job["expected_generation"],
        "journal_revision": 18, "stop_proof_digest": "b" * 64,
        "reused_by_attempt_id": None, "inventory_stale": None,
    }
    if case == "boot":
        evidence["boot_id"] = str(uuid.uuid4())
    elif case == "generation":
        evidence["generation"] += 1
    elif case == "no_proof":
        evidence["stop_proof_digest"] = None
    elif case == "unknown_with_proof":
        evidence.update(state="unknown", reason="physical_stop_missing")
    else:
        evidence.update(state="running", stop_proof_digest=None, inventory_stale=None)
    diagnosis.update(hold_code=None, hold_attempt_id=None, journal_attempt=None,
                     available_slot=evidence, missing_evidence=evidence["reason"])
    assert poll(diagnosis)["report"]["details"] == {
        "status": "unavailable", "missing_evidence": "diagnosis_evidence_invalid",
    }


def test_receiver_capabilities_are_distinct_for_the_same_enrollment(tmp_path, monkeypatch):
    helper = login_helper()
    requests = []

    class Opener:
        def open(self, request, timeout):
            requests.append(request)
            return io.BytesIO(b'{}')

    monkeypatch.setattr(helper.urllib.request, "build_opener", lambda *_args: Opener())
    enrollment = {"credential": "node-1"}
    for local in (True, False, True):
        helper.enrolled_request(enrollment, "https://worker.example", {}, helper.DIAGNOSTICS_ENDPOINT,
                                announce_receiver=True, local_diagnostics=local)
    headers = [{k.lower(): v for k, v in r.header_items()} for r in requests]
    assert headers[0] == headers[2]
    assert headers[0]["authorization"] == headers[1]["authorization"]
    assert headers[0]["x-aq-receiver-id"] != headers[1]["x-aq-receiver-id"]
    assert headers[0]["x-aq-receiver-features"] .split(",") == list(helper.LOCAL_RECEIVER_KINDS)
    assert set(headers[1]["x-aq-receiver-features"].split(",")) == set(helper.HOSTED_RECEIVER_KINDS)
    assert all(json.loads(r.data) == {} for r in requests)  # v1 poll compatibility


def test_receipt_identifies_the_receiver_that_polled(tmp_path, monkeypatch):
    helper = login_helper()
    origin = "https://worker.example"
    (tmp_path / "hosted-install.json").write_text(json.dumps({"origin": origin}))
    monkeypatch.setattr(helper, "read_toml", lambda _: {"server_url": origin})
    sent = []

    def send(enrollment, url, body, endpoint, timeout=12, *, announce_receiver,
             local_diagnostics=False):
        sent.append((body, announce_receiver, local_diagnostics))
        return {}

    monkeypatch.setattr(helper, "enrolled_request", send)
    receipt = {"operation_id": str(uuid.uuid4()), "report": {"ok": True}}
    for body in ({}, receipt):
        helper.diagnostic_request(tmp_path, body)
    monkeypatch.setattr(helper, "local_hold_profile", lambda _: ("local", [1]))
    monkeypatch.setattr(helper, "supported_service_worker", lambda *_: os.open(os.devnull, os.O_RDONLY))

    def sync(config, slot, request, worker_fd):
        request({})
        request(receipt)

    monkeypatch.setattr(helper, "sync_diagnostic", sync)
    helper.sync_hold_receiver(tmp_path)
    assert sent == [({}, True, False), (receipt, True, False),
                    ({}, True, True), (receipt, True, True)]


def test_unknown_hosted_delivery_is_not_acknowledged_or_cached(tmp_path):
    helper = login_helper()
    bodies = []

    def request(body):
        bodies.append(body)
        return {"operation_id": str(uuid.uuid4()), "kind": "future_check_v9"}

    with pytest.raises(ValueError, match="Unsupported diagnostic delivery"):
        helper.sync_diagnostic(tmp_path, 1, request)
    assert bodies == [{}] and not list(tmp_path.iterdir())

@pytest.mark.parametrize(("case", "reason"), [
    ("configuration", "service_configuration_unavailable"),
    ("profile", "profile_scope_invalid"),
    ("spawn", "diagnosis_command_unavailable"),
    ("timeout", "diagnosis_command_timed_out"),
    ("exit", "diagnosis_command_failed"),
    ("large", "diagnosis_output_too_large"),
    ("json", "diagnosis_output_invalid"),
    ("fields", "diagnosis_output_invalid"),
    ("scope", "diagnosis_evidence_invalid"),
    ("failures", "recovery_failures_invalid"),
    ("available", "diagnosis_evidence_invalid"),
])
def test_hold_diagnosis_failure_paths_keep_nonempty_reasons(monkeypatch, tmp_path, case, reason):
    spec = importlib.util.spec_from_file_location(
        "hold_diagnosis_errors", SCRIPT.with_name("worker-install-config.py"),
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    scope = {"node_id": str(uuid.uuid4()), "boot_id": str(uuid.uuid4()), "slot": 1,
             "expected_attempt_id": str(uuid.uuid4()), "expected_generation": 1}
    diagnosis = {"schema_version": 1, "node_id": scope["node_id"], "slot": 1,
                 "expected_attempt_id": scope["expected_attempt_id"], "expected_generation": 1,
                 "observed_at_ms": 1, "hold_code": None, "hold_attempt_id": None,
                 "journal_attempt": None, "missing_evidence": "journal_missing",
                 "recovery_owner": "aq_owner"}
    config = tmp_path / "agent-q/service/test"
    monkeypatch.setattr(module, "read_toml", lambda _: {"profile": "test"})
    if case == "configuration":
        def missing(_):
            raise FileNotFoundError("private path")
        monkeypatch.setattr(module, "read_toml", missing)
    elif case == "profile":
        config = tmp_path / "wrong-profile"
    elif case == "scope":
        diagnosis["slot"] = 2
    elif case == "failures":
        diagnosis["recovery_failures"] = {"count": -1, "last_cause": "private cause"}
    elif case == "available":
        diagnosis["available_slot"] = dict.fromkeys(
            ("state", "reason", "launched", "boot_id", "generation", "journal_revision",
             "stop_proof_digest", "reused_by_attempt_id", "inventory_stale"))
    output = json.dumps(diagnosis).encode()
    if case == "large":
        output = b"x" * 4097
    elif case == "json":
        output = b"private non-json output"
    elif case == "fields":
        output = b"{}"
    def command(*_):
        if case == "spawn":
            raise OSError("private executable path")
        if case == "timeout":
            raise subprocess.TimeoutExpired("private command", 10)
        return SimpleNamespace(returncode=1 if case == "exit" else 0,
                               stderr=b"private command cause", stdout=output)
    monkeypatch.setattr(module, "run_hold_command", command)
    details = module.diagnose_held_slot(config, scope, 1)["details"]
    assert details["status"] == "unavailable"
    assert details["missing_evidence"] == reason
    assert details["missing_evidence"]
    assert "private" not in json.dumps(details)


def test_held_slot_legacy_unavailable_receipt_gets_a_reason(held_slot_receiver):
    server, job, diagnosis, worker, poll, calls = held_slot_receiver
    diagnosis.update(journal_attempt=None, missing_evidence="journal_missing", recovery_owner="aq_owner")
    poll(diagnosis)
    prefix = "hold-diagnostic" if server["config"].name == "ms1" else "diagnostic"
    receipt = server["config"] / f"{prefix}-receipt-2.json"
    prior = json.loads(receipt.read_text())
    prior["report"]["details"].pop("missing_evidence")
    receipt.write_text(json.dumps(prior))
    details = poll({"invalid": "must reuse the saved observation"})["report"]["details"]
    assert details["status"] == "unavailable"
    assert details["missing_evidence"] == "legacy_diagnosis_unavailable"
    assert len(calls()) == 1


def test_held_slot_missing_enrollment_has_a_reason(tmp_path):
    spec = importlib.util.spec_from_file_location(
        "hold_diagnosis_enrollment", SCRIPT.with_name("worker-install-config.py"),
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    job = {"kind": "held_slot_diagnosis_v1", "operation_id": str(uuid.uuid4()),
           "node_id": str(uuid.uuid4()), "boot_id": str(uuid.uuid4()), "slot": 1,
           "expected_attempt_id": str(uuid.uuid4()), "expected_generation": 1}
    answers = []
    def request(value):
        if not value:
            return job
        answers.append(value)
    module.sync_diagnostic(tmp_path, 1, request)
    assert answers[0]["report"]["details"] == {
        "status": "unavailable", "missing_evidence": "node_enrollment_unavailable",
    }


def test_slim_template_ignores_obsolete_opt_in_file(tmp_path):
    helper = login_helper()
    package = tmp_path / "package"
    config = tmp_path / "config"
    package.mkdir()
    config.mkdir()
    (package / "template-allowlist.json").write_text(json.dumps({
        "schema_version": 1, "entries": [{"name": "slim", "version": "1", "image_digest": "sha256:" + "a" * 64}]}))
    # A stale, even malformed opt-in cannot enable legacy routes on a slim template.
    (config / "template-harnesses.json").write_text("obsolete invalid JSON")
    native = {"executor": {"settings": {}}}
    helper.configure_template_harnesses(package, config, native, {})
    assert native == {"executor": {"settings": {}}}


def test_slim_template_replacement_needs_no_baked_harness_versions(tmp_path):
    spec = importlib.util.spec_from_file_location("prepare_slim", SCRIPT.with_name("prepare-worker-install.py"))
    prepare = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(prepare)
    digest = "sha256:" + "b" * 64
    entry = {"name": "slim", "version": "1", "image_digest": digest}
    allowlist = tmp_path / "allowlist.json"
    allowlist.write_text(json.dumps({"schema_version": 1, "entries": [entry]}))
    image = "127.0.0.1:28081/owner/slim@" + digest
    native = {"executor": {"settings": {"host": {"docker_local": {"templates": [
        {"digest": "sha256:" + "a" * 64}]}}}}}
    args = argparse.Namespace(template="slim@1", template_allowlist=allowlist, template_image=image)
    selected, bundled = prepare.replacement_template(args, native)
    assert selected == {"image": image, "digest": digest}
    assert bundled == {"schema_version": 1, "entries": [entry]}


def test_lfs_runtime_is_installed_and_selected_without_checkout_lookup(host):
    runtime = host['bundle'] / 'git-runtime/bin'
    runtime.mkdir(parents=True)
    for name in ('git', 'git-lfs'):
        (runtime / name).write_text('#!/bin/sh\nexit 0\n')
        (runtime / name).chmod(0o755)
    with with_socket(host):
        result = run(host)
    assert result.returncode == 0, result.stderr
    installed = Path(host['env']['HOME']) / '.local/share/agent-q/runtime/git-runtime/bin'
    enroll = worker_calls(host)[0]['args']
    assert enroll[enroll.index('--git-executable') + 1] == str(installed / 'git')
    assert (installed / 'git-lfs').read_bytes() == (runtime / 'git-lfs').read_bytes()


def test_lfs_bundle_builder_verifies_before_copying(tmp_path, monkeypatch):
    spec = importlib.util.spec_from_file_location('prepare_lfs', SCRIPT.with_name('prepare-worker-install.py'))
    builder = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(builder)
    runtime = tmp_path / 'git-runtime'
    runtime.mkdir()
    (runtime / 'git-runtime.json').write_text(json.dumps({'programs': [
        {'name': name, 'path': '/opt/aq-git-runtime/bin/' + name} for name in ('git', 'git-lfs')]}))
    podman = tmp_path / 'podman'
    podman.mkdir()
    args = SimpleNamespace(git_runtime=runtime, runtime=tmp_path, podman=podman, codex_helpers=None)
    stage = tmp_path / 'stage'
    stage.mkdir()
    monkeypatch.setattr(builder, 'stage_scripts', lambda _: None)
    seen = []
    def verify(record, root):
        assert root == runtime
        assert record['programs'][0]['path'] == str(runtime / 'bin/git')
        seen.append('verified')
    def probe(pins, git, lfs):
        assert seen == ['verified']
        assert git == runtime / 'bin/git' and lfs == runtime / 'bin/git-lfs'
        seen.append('probed')
    monkeypatch.setattr(builder.runpy, 'run_path', lambda _: {'verify_git_runtime': verify, 'probe_node_git_binaries': probe})
    builder.stage_runtime(args, stage)
    assert seen == ['verified', 'probed']
    assert (stage / 'git-runtime/git-runtime.json').is_file()
    def reject(*_):
        raise ValueError('git runtime binary mismatch or tampered')
    monkeypatch.setattr(builder.runpy, 'run_path', lambda _: {'verify_git_runtime': reject})
    refused = tmp_path / 'refused'
    refused.mkdir()
    with pytest.raises(ValueError, match='tampered'):
        builder.stage_runtime(args, refused)
    assert not (refused / 'git-runtime').exists()


def test_lfs_hosted_update_selects_bundled_git_and_keeps_enrollment(tmp_path):
    helper = login_helper()
    package, config, _ = hosted_profile(tmp_path, 'a' * 64)
    (package / 'git-runtime/bin').mkdir(parents=True)
    (package / 'git-runtime/bin/git').write_text('fixture')
    (package / 'bootstrap.json').write_text(json.dumps({'manual_sessions': False}))
    source = json.loads((package / 'native.json').read_text())
    source['node_git'] = {'repositories': '/bundle/node_git', 'git': '/usr/bin/git'}
    (package / 'native.json').write_text(json.dumps(source))
    template, _ = helper.prepared_template(package, config, 'https://worker.example', tmp_path / 'podman.sock')
    assert template['node_git']['git'] == str(package / 'git-runtime/bin/git')
    original = 'nodes = 1\nmachine_key = "kept"\n\n[aq_git]\nbinary = "/trusted/aq-git"\ngit_executable = "/usr/bin/git"\n'
    service = config / 'service.toml'
    service.write_text(original)
    helper.configure(package, config, 'https://worker.example', '/usr/bin/podman', 1, 'a' * 64)
    updated = tomllib.loads(service.read_text())
    assert updated['machine_key'] == 'kept' and updated['aq_git']['binary'] == '/trusted/aq-git'
    assert updated['aq_git']['git_executable'] == str(package / 'git-runtime/bin/git')
    once = service.read_bytes()
    helper.configure(package, config, 'https://worker.example', '/usr/bin/podman', 1, 'a' * 64)
    assert service.read_bytes() == once


@pytest.mark.parametrize("mismatch", ["attempt", "generation", "boot", "unknown"])
def test_held_slot_reported_identity_can_retry_assignment_mismatch(held_slot_receiver, mismatch):
    _, job, diagnosis, _, poll, _ = held_slot_receiver
    journal = diagnosis["journal_attempt"].copy()
    identity = {"status": "known", "attempt_id": journal["attempt_id"],
                "assignment_generation": journal["generation"], "boot_id": journal["boot_id"]}
    if mismatch in ("attempt", "unknown"):
        job["expected_attempt_id"] = diagnosis["expected_attempt_id"] = str(uuid.uuid4())
    elif mismatch == "generation":
        job["expected_generation"] = diagnosis["expected_generation"] = journal["generation"] + 1
    else:
        job["boot_id"] = str(uuid.uuid4())
    if mismatch == "unknown":
        diagnosis["journal_attempt"] = None
        diagnosis["missing_evidence"] = "journal_missing"
    details = poll(diagnosis)["report"]["details"]
    assert details == {"status": "assignment_mismatch", "expected_identity": (
        {"status": "unknown", "missing_evidence": "journal_missing"}
        if mismatch == "unknown" else identity
    )}
    # A later observation of a previously unknown journal uses the same wire identity.
    diagnosis["journal_attempt"] = journal
    job["operation_id"] = str(uuid.uuid4())
    job["expected_attempt_id"] = diagnosis["expected_attempt_id"] = identity["attempt_id"]
    job["expected_generation"] = diagnosis["expected_generation"] = identity["assignment_generation"]
    job["boot_id"] = identity["boot_id"]
    diagnosis["missing_evidence"] = None
    assert poll(diagnosis)["report"]["details"]["status"] == "observed"


def test_hold_diagnosis_projects_only_scoped_completion_receipts():
    helper = login_helper()
    attempt, boot, node, task = (str(uuid.uuid4()) for _ in range(4))
    scope = {"node_id": node, "boot_id": boot, "slot": 1,
             "expected_attempt_id": attempt, "expected_generation": 1}
    journal = dict(boot_id=boot, journal_revision=1, attempt_id=attempt,
                   generation=1, task_id=task, physical_stop_recorded=True,
                   stopped_receipt_digest=None, result_scope_recorded=True,
                   result_receipt_recorded=False)
    journal.update(report_intent_recorded=True, result_failure="report_upload_pending")
    entry = dict(attempt_id=attempt, wait="source_retention", state="bound_exceeded",
                 observed_at_ms=1, private_path="must not escape")
    diagnosis = dict(schema_version=1, node_id=node, slot=1, observed_at_ms=1,
                     expected_attempt_id=attempt, expected_generation=1,
                     hold_code="result_source_retention_failed", hold_attempt_id=attempt,
                     journal_attempt=journal, missing_evidence="recovery_in_progress",
                     recovery_owner="aq_owner", completion_waits=[entry])
    report = helper.report_hold_evidence(json.dumps(diagnosis), scope, ["post_stop_v1"])
    assert report["ok"]
    assert report["details"]["diagnosis"]["journal_attempt"]["report_intent_recorded"] is True
    assert report["details"]["diagnosis"]["journal_attempt"]["result_failure"] == "report_upload_pending"
    projected = report["details"]["diagnosis"]["completion_waits"]
    assert projected == [{key: entry[key] for key in
                          ("attempt_id", "wait", "state", "observed_at_ms")}]
    for field, invalid in (("attempt_id", str(uuid.uuid4())), ("wait", "private text"),
                           ("state", "private text"), ("observed_at_ms", -1),
                           ("observed_at_ms", True), ("observed_at_ms", 2**64)):
        diagnosis["completion_waits"] = [{**entry, field: invalid}]
        assert not helper.report_hold_evidence(json.dumps(diagnosis), scope, ["post_stop_v1"])["ok"]
    for waits in (None, {}, [entry] * 8):
        diagnosis["completion_waits"] = waits
        assert not helper.report_hold_evidence(json.dumps(diagnosis), scope, ["post_stop_v1"])["ok"]
    for waits in ([], [{**entry, "observed_at_ms": 0}],
                  [{**entry, "observed_at_ms": 2**64 - 1}]):
        diagnosis["completion_waits"] = waits
        assert helper.report_hold_evidence(json.dumps(diagnosis), scope, ["post_stop_v1"])["ok"]


@pytest.mark.parametrize("sections", [None, [], ["future_section"], ["post_stop_v1"]])
def test_held_slot_post_stop_sections_follow_server_acceptance(held_slot_receiver, sections):
    server, job, diagnosis, _, poll, calls = held_slot_receiver
    if sections is not None:
        job["accepted_sections"] = sections
    # Capture the legacy main projection before adding the locally recorded fields.
    legacy = json.dumps({"operation_id": job["operation_id"], "report": {
        "ok": True, "phase": "held_slot_diagnosis",
        "details": {"status": "observed", "diagnosis": diagnosis},
    }}).encode()
    diagnosis["journal_attempt"].update(report_intent_recorded=True,
                                        result_failure="report_upload_pending")
    diagnosis["completion_waits"] = [{
        "attempt_id": job["expected_attempt_id"], "wait": "native_upload",
        "state": "bound_exceeded", "observed_at_ms": 123,
    }]
    report = poll(diagnosis)
    if sections == ["post_stop_v1"]:
        assert report["report"]["details"]["diagnosis"] == diagnosis
    else:
        assert server["report_bytes"][-1] == legacy
    # Replays must use the same projection as a fresh observation.
    assert poll({"not": "read on duplicate"}) == report
    assert len(calls()) == 1
    # An operation replay after the server changes its acceptance must reprobe.
    job["accepted_sections"] = [] if sections == ["post_stop_v1"] else ["post_stop_v1"]
    changed = poll(diagnosis)
    if not job["accepted_sections"]:
        assert server["report_bytes"][-1] == legacy
    else:
        assert changed["report"]["details"]["diagnosis"] == diagnosis
    assert len(calls()) == 2


def test_held_slot_legacy_cached_receipt_drops_unnegotiated_fields(held_slot_receiver):
    server, job, diagnosis, _, poll, calls = held_slot_receiver
    expected = poll(diagnosis)
    legacy = server["report_bytes"][-1]
    prefix = "hold-diagnostic" if server["config"].name == "ms1" else "diagnostic"
    path = server["config"] / f"{prefix}-receipt-2.json"
    cached = json.loads(path.read_text())
    cached.pop("accepted_sections")
    evidence = cached["report"]["details"]["diagnosis"]
    evidence["completion_waits"] = []
    evidence["journal_attempt"].update(report_intent_recorded=True, result_failure=None)
    path.write_text(json.dumps(cached))
    assert poll({"not": "read on duplicate"}) == expected
    assert server["report_bytes"][-1] == legacy
    assert len(calls()) == 1
    # Acceptance cannot authorize reusing this operation under another identity.
    job["accepted_sections"] = ["post_stop_v1"]
    job["slot"] += 1
    assert poll(diagnosis)["report"]["details"] == {"status": "invalid_scope"}
    assert len(calls()) == 1


@pytest.mark.parametrize("field,value", [
    ("report_intent_recorded", None), ("report_intent_recorded", 1),
    ("result_failure", "unknown_failure"),
])
def test_hold_diagnosis_validates_only_accepted_post_stop_journal_fields(
    held_slot_receiver, field, value,
):
    _, job, diagnosis, _, poll, _ = held_slot_receiver
    diagnosis["journal_attempt"][field] = value
    assert poll(diagnosis)["report"]["ok"]
    job["accepted_sections"] = ["post_stop_v1"]
    assert poll(diagnosis)["report"]["details"] == {
        "status": "unavailable", "missing_evidence": "diagnosis_output_invalid",
    }


@pytest.mark.parametrize("sections", [None, "post_stop_v1", [1], True])
def test_held_slot_refuses_malformed_acceptance(held_slot_receiver, sections):
    _, job, diagnosis, _, poll, calls = held_slot_receiver
    job["accepted_sections"] = sections
    assert poll(diagnosis)["report"]["details"] == {"status": "invalid_scope"}
    assert not calls()


def test_hold_receiver_polls_nodes_independently(monkeypatch, tmp_path):
    import threading
    helper = login_helper()
    monkeypatch.setattr(helper, "local_hold_profile", lambda _: ("local", [1, 2]))
    monkeypatch.setattr(helper, "supported_service_worker",
                        lambda *_: os.open(os.devnull, os.O_RDONLY))
    monkeypatch.setattr(helper, "read_toml", lambda _: {"server_url": "https://worker.example"})
    both = threading.Barrier(2)
    observed = set()
    lock = threading.Lock()

    def sync(config, node, request, worker_fd):
        # Neither receiver can finish until both have begun. A serial receiver
        # fails at the barrier; no elapsed-time performance assertion is used.
        both.wait(5)
        with lock:
            observed.add(node)

    monkeypatch.setattr(helper, "sync_diagnostic", sync)
    helper.sync_hold_receiver(tmp_path)
    assert observed == {1, 2}
