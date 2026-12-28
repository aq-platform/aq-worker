"""Hosted installer login delivery, service diagnostics, and control repair scenarios."""
import json
from pathlib import Path

import pytest

from install_fixtures import SCRIPT


def login_helper():
    import importlib.util
    spec = importlib.util.spec_from_file_location("aq_login_config", SCRIPT.parent / "worker-install-config.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def login_profile(tmp_path):
    package, config = tmp_path / "package", tmp_path / "config"
    package.mkdir(); config.mkdir()
    (package / "codex-bundle").mkdir()
    (package / "bootstrap.json").write_text(json.dumps({"manual_sessions": True}))
    (config / "login-sync.json").write_text(json.dumps({"podman": "/opt/podman"}))
    (config / "service.toml").write_text('profile = "local"\nslots = 1\n')
    return package, config


def test_server_login_enables_manual_sessions_and_remains_private(tmp_path):
    helper = login_helper()
    package, config = login_profile(tmp_path)
    logins = [{"provider": "anthropic", "material": "synthetic-claude"}]
    assert helper.apply_logins(package, config, logins)
    parsed = helper.read_toml(config / "service.toml")
    assert "source_slugs" not in parsed["manual"] and "repositories" not in parsed
    assert "measurement" not in parsed
    assert parsed["manual"]["claude_token_file"] == str(config / "provider-auth/claude-token")
    # Codex is installed without a login file: its login is leased from the server.
    assert parsed["manual"]["codex"] == {"executable": "/opt/aq/bin/codex", "runtime_bundle": str(package / "codex-bundle")}
    for path in (config / "provider-auth").iterdir():
        assert path.stat().st_mode & 0o777 == 0o600
    assert (config / "provider-auth").stat().st_mode & 0o777 == 0o700
    assert not helper.apply_logins(package, config, logins)


def test_invalid_delivery_writes_no_secrets(tmp_path):
    helper = login_helper(); package, config = login_profile(tmp_path)
    codex = json.dumps({"auth_mode": "chatgpt", "tokens": {"access_token": "a", "refresh_token": "r", "id_token": "i", "account_id": "acct"}})
    # A Codex login is never installed on a machine, with or without the Claude token.
    for logins in ([], [{"provider": "anthropic", "material": "bad\nvalue"}], [{"provider": "openai", "material": codex}], [{"provider": "anthropic", "material": "synthetic"}, {"provider": "openai", "material": codex}]):
        with pytest.raises(ValueError):
            helper.apply_logins(package, config, logins)
        assert not (config / "provider-auth").exists()


def test_receipt_retry_does_not_restart_twice(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    import uuid
    generation = str(uuid.uuid4()); requests = []; commands = []
    def request(_config, body, _slot=1):
        requests.append(body)
        if not body:
            return {"generation": generation, "logins": [{"provider": "anthropic", "material": "synthetic"}]}
        if len(requests) == 2:
            raise OSError("simulated lost acknowledgement")
        return {"generation": None, "logins": []}
    monkeypatch.setattr(helper, "login_request", request)
    monkeypatch.setattr(helper, "sync_diagnostics_slot", lambda *_args: None)
    monkeypatch.setattr(helper, "ensure_terminal_relay", lambda *_args: None)
    monkeypatch.setattr(helper.subprocess, "run", lambda argv, **_kw: commands.append(argv))
    with pytest.raises(ValueError):
        helper.sync_logins(package, config)
    helper.sync_logins(package, config)
    assert len(commands) == 1
    assert requests[1] == requests[3] == {"generation": generation, "applied": True}


def test_manual_terminal_companion_is_installed_and_kept_alive_without_restarting_worker(tmp_path, monkeypatch):
    from types import SimpleNamespace
    helper = login_helper(); package, config = login_profile(tmp_path)
    worker = package / 'aq-worker'; worker.write_text('fixture'); worker.chmod(0o755)
    original = (config / 'service.toml').read_text()
    original = 'state_root = ' + json.dumps(str(config / 'state')) + '\n' + original + '\n[manual]\nmax_slots = 2\n'
    (config / 'service.toml').write_text(original)
    monkeypatch.setenv('XDG_CONFIG_HOME', str(tmp_path / 'xdg'))
    commands = []
    active = False
    def run(args, **_kwargs):
        commands.append(args)
        return SimpleNamespace(returncode=0 if active or 'is-active' not in args else 3, stdout='0')
    monkeypatch.setattr(helper.subprocess, 'run', run)
    helper.ensure_terminal_relay(package, config)
    unit = (tmp_path / 'xdg/systemd/user/aq-terminal-relay-local.service').read_text()
    assert '"' + str(worker) + '" "terminal-relay" "--service-config" "' + str(config / 'service.toml') + '"' in unit
    assert 'Restart=always' in unit and 'UMask=0077' in unit
    assert (config / 'state/manual-agents').is_dir()
    assert commands[-1] == ['systemctl', '--user', 'restart', 'aq-terminal-relay-local.service']
    assert not any('aq-node@local.service' in args for args in commands)
    assert (config / 'service.toml').read_text() == original
    active = True; commands.clear()
    helper.ensure_terminal_relay(package, config)
    assert [args[2] for args in commands] == ['is-active', 'show']
    active = False; commands.clear()
    helper.ensure_terminal_relay(package, config)
    assert commands[-1] == ['systemctl', '--user', 'start', 'aq-terminal-relay-local.service']


def test_unconfigured_provider_does_not_start_terminal_companion(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    monkeypatch.setattr(helper.subprocess, 'run', lambda *_args, **_kwargs: pytest.fail('No manual configuration'))
    helper.ensure_terminal_relay(package, config)


def test_connected_receiver_repairs_missing_terminal_companion_even_without_a_new_login(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    seen = []
    monkeypatch.setattr(helper, 'sync_slot', lambda *_args: None)
    monkeypatch.setattr(helper, 'sync_diagnostics_slot', lambda *_args: None)
    monkeypatch.setattr(helper, 'ensure_terminal_relay', lambda p, c: seen.append((p, c)))
    helper.sync_logins(package, config)
    assert seen == [(package, config)]


def test_login_unit_uses_profile_and_persistent_helper(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "xdg"))
    commands = []
    monkeypatch.setattr(helper.subprocess, "run", lambda argv, **_kw: commands.append(argv))
    helper.install_sync(package, config)
    unit = (tmp_path / "xdg/systemd/user/aq-login-sync-local.service").read_text()
    assert str(config / "login-sync.py") in unit
    assert "UMask=0077" in unit
    assert commands[-1][-1] == "aq-login-sync-local.timer"


def test_retired_primary_does_not_prevent_sibling_delivery(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    (config / 'service.toml').write_text('profile = "local"\nslots = 2\n')
    seen = []
    def sync(_package, _config, slot):
        seen.append(slot)
        if slot == 1:
            raise OSError('revoked primary')
    monkeypatch.setattr(helper, 'sync_slot', sync)
    monkeypatch.setattr(helper, 'sync_diagnostics_slot', lambda *_args: None)
    with pytest.raises(ValueError):
        helper.sync_logins(package, config)
    assert seen == [1, 2]


def preflight_profile(tmp_path, monkeypatch, info=None, failure=None):
    from types import SimpleNamespace
    helper = login_helper(); package, config = login_profile(tmp_path)
    (config / 'native.json').write_text(json.dumps({'executor': {'settings': {'host': {'docker_local': {
        'socket': '/run/aq-test/podman.sock', 'templates': [{'image': 'registry.example/template@sha256:fixture'}],
    }}}}}))
    data = info if info is not None else {'SecurityOptions': ['name=rootless'], 'CgroupVersion': '2', 'CgroupDriver': 'systemd'}
    class Connection:
        def __init__(self, *_args, **_kwargs):
            pass
        def request(self, *args):
            assert args == ('GET', '/v1.44/info')
        def getresponse(self):
            return SimpleNamespace(status=200, read=lambda _size: json.dumps(data).encode())
        def close(self):
            pass
    commands = []
    monkeypatch.setattr(helper.http.client, 'HTTPConnection', Connection)
    def execute(args, **_kwargs):
        commands.append(args)
        return SimpleNamespace(returncode=1 if failure and 'run' in args else 0, stderr=failure or '')
    monkeypatch.setattr(helper.subprocess, 'run', execute)
    return helper, package, config, commands


def test_preflight_exercises_real_launch_limits_bridge_and_tmux(tmp_path, monkeypatch):
    helper, package, config, commands = preflight_profile(tmp_path, monkeypatch)
    helper.sandbox_preflight(package, config, Path('/opt/podman'))
    launch, cleanup = commands
    assert launch[launch.index('--network') + 1] == 'bridge'
    assert launch[launch.index('--memory') + 1] == '4g'
    assert launch[launch.index('--memory-swap') + 1] == '4g'
    assert 'tmux -S /tmp/aq-install.sock new-session' in launch[-1]
    assert cleanup[-1] == launch[launch.index('--name') + 1]
    assert not any('auth.json' in arg or 'claude-token' in arg for arg in launch)


def test_preflight_keeps_useful_engine_error_and_cleans_its_probe(tmp_path, monkeypatch):
    helper, package, config, commands = preflight_profile(tmp_path, monkeypatch, failure='Error: network helper is missing')
    with pytest.raises(ValueError, match='network helper is missing'):
        helper.sandbox_preflight(package, config, Path('/opt/podman'))
    assert commands[-1][-3:-1] == ['rm', '--force']


def test_preflight_refuses_missing_resource_controller_before_launch(tmp_path, monkeypatch):
    info = {'SecurityOptions': ['name=rootless'], 'CgroupVersion': '1', 'CgroupDriver': 'none'}
    helper, package, config, commands = preflight_profile(tmp_path, monkeypatch, info=info)
    with pytest.raises(ValueError, match='cgroup v2'):
        helper.sandbox_preflight(package, config, Path('/opt/podman'))
    assert not commands


def test_diagnostic_acknowledgement_retry_reuses_report(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    import uuid
    operation = str(uuid.uuid4()); requests = []; probes = []
    def request(_config, body, slot):
        assert slot == 2
        requests.append(body)
        if not body:
            return {'operation_id': operation, 'kind': 'sandbox_startup_v1'}
        if len(requests) == 2:
            raise OSError('simulated lost acknowledgement')
        return {'operation_id': None}
    def probe(_config):
        probes.append(True)
        return {'ok': False, 'phase': 'container_create', 'error': 'Synthetic engine refusal'}
    monkeypatch.setattr(helper, 'diagnostic_request', request)
    monkeypatch.setattr(helper, 'sandbox_diagnostics', probe)
    with pytest.raises(OSError):
        helper.sync_diagnostics_slot(package, config, 2)
    helper.sync_diagnostics_slot(package, config, 2)
    assert len(probes) == 1
    assert requests[1] == requests[3]


def test_receiver_update_checks_digest_and_updates_only_its_installed_helper(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    import hashlib
    import io
    target = config / 'login-sync.py'; target.write_text('old_receiver = True\n')
    monkeypatch.setattr(helper, '__file__', str(target))
    (config / 'hosted-install.json').write_text(json.dumps({'origin': 'https://worker.example'}))
    # The new receiver's own update step records its call where the test can read it.
    record = tmp_path / 'new-receiver-ran.json'
    new_receiver = (
        'import json\nnew_receiver = True\n'
        'def worker_binary_update(config, installer, origin):\n'
        f'    open({str(record)!r}, "w").write(json.dumps([str(config), origin, installer]))\n'
        '    return {"version": "new", "ran": __file__}'
    )
    content = f"cat > temp <<'AQ_INSTALL_CONFIG'\n{new_receiver}\nAQ_INSTALL_CONFIG\n".encode()
    class Opener:
        def open(self, url, timeout):
            assert url.startswith('https://worker.example/install/')
            return io.BytesIO(content)
    monkeypatch.setattr(helper.urllib.request, 'build_opener', lambda *_args: Opener())
    with pytest.raises(ValueError, match='checksum'):
        helper.receiver_update(config, '0' * 64)
    assert target.read_text() == 'old_receiver = True\n'
    old_ran = []
    monkeypatch.setattr(helper, 'worker_binary_update', lambda *args: old_ran.append(args) or {'version': 'old'})
    report = helper.receiver_update(config, hashlib.sha256(content).hexdigest())
    # 2026-11-28: the update step ran the old receiver's code, so a change to the update
    # procedure took effect only on the update after the one that shipped it.
    assert report['ok'] and report['details']['worker'] == {'version': 'new', 'ran': str(target)}
    assert not old_ran, "the receiver that fetched the update does not run its own update step"
    assert json.loads(record.read_text()) == [str(config), 'https://worker.example', content.decode()]
    assert target.read_text() == new_receiver + '\n'
    assert target.stat().st_mode & 0o777 == 0o600
    # A worker update that fails is reported; the receiver update itself stands.
    receiver = (SCRIPT.parent / 'worker-install-config.py').read_text()
    content = f"cat > temp <<'AQ_INSTALL_CONFIG'\n{receiver}AQ_INSTALL_CONFIG\n".encode()
    report = helper.receiver_update(config, hashlib.sha256(content).hexdigest())
    assert report['ok'] and 'names no worker bundle' in report['details']['worker']['error']
    assert not old_ran and target.read_text() == receiver


def restart_receiver(tmp_path, monkeypatch, sessions=()):
    """A receiver with a fake AQ server (its worker endpoints) and a fake systemd."""
    import subprocess
    import uuid
    helper = login_helper(); package, config = login_profile(tmp_path)
    state = tmp_path / 'state'
    (config / 'service.toml').write_text(f'profile = "local"\nslots = 2\nstate_root = "{state}"\n')
    for status in sessions:
        session = state / 'manual-agents' / str(uuid.uuid4())
        session.mkdir(parents=True)
        (session / 'state.json').write_text(json.dumps({'id': session.name, 'status': status, 'spec': {'provider': 'anthropic'}}))
    server = {'clock': 1000, 'inventory': {'recorded_at_ms': 900, 'expires_at_ms': 5000}, 'jobs': [], 'reports': [], 'slots': set()}
    def worker_request(_config, body, slot=1, endpoint='/v1/worker/logins', timeout=12, **_kwargs):
        server['slots'].add((endpoint, slot))
        if endpoint == '/v1/worker/profiled/inventory-status':
            server['clock'] += 10
            return {'server_time_ms': server['clock'], 'accepted': dict(server['inventory'])}
        assert endpoint == '/v1/worker/diagnostics'
        if body:
            server['reports'].append(body)
            return {'operation_id': None}
        return server['jobs'][-1] if server['jobs'] else {'operation_id': None}
    monkeypatch.setattr(helper, 'worker_request', worker_request)
    systemd = {'started': 'Sat 2026-11-28 20:00:00 UTC', 'monotonic': '100', 'pid': '41', 'restarts': True}
    commands = []
    def run(argv, **_kwargs):
        argv = [str(a) for a in argv]
        commands.append(argv)
        if argv[:3] == ['systemctl', '--user', 'show']:
            out = f"ActiveState=active\nActiveEnterTimestamp={systemd['started']}\nActiveEnterTimestampMonotonic={systemd['monotonic']}\nMainPID={systemd['pid']}\n"
            return subprocess.CompletedProcess(argv, 0, out, '')
        if argv[:3] == ['systemctl', '--user', 'restart'] and systemd['restarts']:
            systemd.update(started='Sat 2026-11-28 21:40:00 UTC', monotonic='200', pid='97')
            # The restarted worker reports a fresh inventory, which AQ accepts.
            server['inventory'] = {'recorded_at_ms': server['clock'] + 5, 'expires_at_ms': server['clock'] + 60000, 'nodes': 2}
        return subprocess.CompletedProcess(argv, 0, 'active\n' if 'is-active' in argv else '', '')
    monkeypatch.setattr(helper.subprocess, 'run', run)
    monkeypatch.setattr(__import__('time'), 'sleep', lambda _: None)
    return helper, package, config, server, systemd, commands


def test_service_restart_restarts_only_the_worker_unit_and_reports_its_new_start_and_inventory(tmp_path, monkeypatch):
    """2026-11-28: restarting a hosted worker needed a shell on its machine."""
    import uuid
    helper, package, config, server, systemd, commands = restart_receiver(tmp_path, monkeypatch, sessions=['stopped', 'failed'])
    operation = str(uuid.uuid4())
    # The job names only its kind: no unit, command or argument is taken from the server.
    server['jobs'].append({'operation_id': operation, 'kind': 'service_restart_v1', 'unit': 'sshd.service', 'command': 'rm -rf /'})
    helper.sync_diagnostics_slot(package, config, 2)
    restarts = [c for c in commands if c[:3] == ['systemctl', '--user', 'restart']]
    assert restarts == [['systemctl', '--user', 'restart', 'aq-node@config.service']]
    assert not any('sshd.service' in c or 'rm -rf /' in c for c in commands)
    report, = server['reports']
    assert report['operation_id'] == operation
    result = report['report']
    assert result['ok'] and result['phase'] == 'service_restart', result
    details = result['details']
    assert details['previous']['started_at'] == 'Sat 2026-11-28 20:00:00 UTC'
    assert details['service'] == {'active': 'active', 'started_at': 'Sat 2026-11-28 21:40:00 UTC', 'started_monotonic_us': '200', 'main_pid': '97'}
    # The inventory is the one AQ accepted from the restarted worker, read over the job's own node.
    assert details['inventory']['nodes'] == 2 and details['inventory']['recorded_at_ms'] > 1000
    assert ('/v1/worker/profiled/inventory-status', 2) in server['slots'] and ('/v1/worker/profiled/inventory-status', 1) not in server['slots']
    assert details['forced'] is False and details['worker']['active'] == 'active'
    # A lost acknowledgement re-sends the recorded report; the service is not restarted twice.
    helper.sync_diagnostics_slot(package, config, 2)
    assert len([c for c in commands if c[:3] == ['systemctl', '--user', 'restart']]) == 1
    assert server['reports'][1] == server['reports'][0]


def test_service_restart_refuses_running_agents_unless_forced(tmp_path, monkeypatch):
    helper, package, config, server, systemd, commands = restart_receiver(tmp_path, monkeypatch, sessions=['running'])
    refused = helper.run_diagnostic(config, {'kind': 'service_restart_v1'}, 2)
    assert not refused['ok'] and refused['phase'] == 'service_restart_busy' and len(refused['details']['busy_sessions']) == 1
    assert not any(c[:3] == ['systemctl', '--user', 'restart'] for c in commands)
    # Only a real boolean forces it.
    assert helper.run_diagnostic(config, {'kind': 'service_restart_v1', 'force': 'yes'}, 2)['phase'] == 'receiver'
    assert not any(c[:3] == ['systemctl', '--user', 'restart'] for c in commands)
    forced = helper.run_diagnostic(config, {'kind': 'service_restart_v1', 'force': True}, 2)
    assert forced['ok'] and forced['details']['forced'] and forced['details']['service']['main_pid'] == '97'
    # A service that systemd did not start again is reported as a failed restart.
    commands.clear(); systemd['restarts'] = False
    stuck = helper.run_diagnostic(config, {'kind': 'service_restart_v1', 'force': True}, 2)
    assert not stuck['ok'] and stuck['phase'] == 'service_restart' and 'not running after its restart' in stuck['error']


def test_remote_diagnostic_rejects_main_container_socket(tmp_path):
    helper = login_helper(); package, config = login_profile(tmp_path)
    (config / 'native.json').write_text(json.dumps({'executor': {'settings': {'host': {'docker_local': {'socket': '/run/podman/podman.sock'}}}}}))
    text = (config / 'service.toml').read_text()
    (config / 'service.toml').write_text('native_template = ' + json.dumps(str(config / 'native.json')) + '\n' + text)
    with pytest.raises(ValueError, match='sandbox socket'):
        helper.sandbox_diagnostics(config)


def test_control_only_update_preserves_native_and_runtime_files(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    (config / 'hosted-install.json').write_text(json.dumps({'origin': 'https://worker.example', 'bundle_sha256': 'older-bundle'}))
    (config / 'slots/1').mkdir(parents=True)
    (config / 'slots/1/worker.toml').write_text('server_url = "https://worker.example"\ncredential = "synthetic-private"\n')
    (config / 'native.json').write_text('{"custom_existing_native":true}')
    (config / 'login-sync.py').write_text('old_receiver=True\n')
    before = {name: (config / name).read_bytes() for name in ('service.toml', 'native.json', 'slots/1/worker.toml', 'hosted-install.json')}
    commands = []
    monkeypatch.setattr(helper.subprocess, 'run', lambda args, **_kwargs: commands.append(args))
    helper.upgrade_controls(config, 'https://worker.example')
    assert (config / 'login-sync.py').read_text() == Path(helper.__file__).read_text()
    assert all((config / name).read_bytes() == raw for name, raw in before.items())
    assert commands[-1][2:4] == ['start', '--no-block']
    assert not any('aq-node@' in str(arg) for command in commands for arg in command)


def test_control_bootstrap_failure_reports_to_queued_diagnostic(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    (config / 'hosted-install.json').write_text(json.dumps({'origin': 'https://worker.example'}))
    (config / 'slots/1').mkdir(parents=True)
    (config / 'slots/1/worker.toml').write_text('server_url = "https://worker.example"\n')
    requests = []
    job = {'operation_id': 'fixture-operation'}
    def report(_config, body, *, advertise=True):
        if body == {}:
            assert not advertise
        requests.append(body)
        return job
    monkeypatch.setattr(helper, 'diagnostic_request', report)
    with pytest.raises(ValueError, match='receiver was not found'):
        helper.upgrade_controls(config, 'https://worker.example')
    assert requests[1]['report']['phase'] == 'controls_upgrade'
    assert requests[1]['report']['ok'] is False

    requests.clear()
    job['kind'] = 'held_slot_diagnosis_v1'
    helper.report_upgrade_failure(config, 'fixture failure')
    assert requests == [{}]


def test_diagnostics_poll_survives_a_broken_service_configuration(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    (config / 'service.toml').write_text('not valid TOML')
    (config / 'slots/1').mkdir(parents=True)
    (config / 'slots/1/worker.toml').write_text('server_url="https://worker.example"\n')
    seen = []
    monkeypatch.setattr(helper, 'sync_slot', lambda *_args: None)
    monkeypatch.setattr(helper, 'sync_diagnostics_slot', lambda _package, _config, slot: seen.append(slot))
    helper.sync_logins(package, config)
    assert seen == [1]


def test_missing_iptables_is_restored_only_for_its_specific_startup_failure(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    reports = iter([{'ok': False, 'phase': 'container_start', 'error': 'Sandbox API 500: netavark: iptables: No such file or directory (os error 2)'}, {'ok': True, 'phase': 'complete', 'details': {}}])
    repaired = []
    monkeypatch.setattr(helper, 'sandbox_probe', lambda _config: next(reports))
    monkeypatch.setattr(helper, 'install_network_tools', lambda _config: repaired.append(True) or 'pinned-support')
    result = helper.sandbox_diagnostics(config)
    assert result['ok'] and result['details']['network_tools_restored'] == 'pinned-support'
    assert len(repaired) == 1


def test_unrelated_sandbox_failure_does_not_change_network_configuration(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    failure = {'ok': False, 'phase': 'image', 'error': 'Image unavailable'}
    monkeypatch.setattr(helper, 'sandbox_probe', lambda _config: failure)
    monkeypatch.setattr(helper, 'install_network_tools', lambda _config: pytest.fail('Unrelated failure must not trigger repair'))
    assert helper.sandbox_diagnostics(config) == failure


def test_network_tools_install_is_private_pinned_and_restarts_only_aq_daemon(tmp_path, monkeypatch):
    import hashlib
    import io
    import tarfile
    from types import SimpleNamespace
    helper = login_helper(); package, config = login_profile(tmp_path)
    prefix = tmp_path / '.local/opt/aq-sandbox-podman'
    executable = prefix / 'podman-linux-amd64/usr/local/bin/podman'
    executable.parent.mkdir(parents=True); executable.write_text('fixture podman')
    text = (config / 'service.toml').read_text() + '\n[manual]\npodman_executable = ' + json.dumps(str(executable)) + '\n'
    (config / 'service.toml').write_text(text)
    (config / 'hosted-install.json').write_text(json.dumps({'origin': 'https://worker.example'}))
    files = {'bin/iptables': b'#!/bin/sh\nexit 0\n'}
    manifest = {'files': {'bin/iptables': {'sha256': hashlib.sha256(files['bin/iptables']).hexdigest()}}}
    files['manifest.json'] = json.dumps(manifest).encode()
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode='w:gz') as archive:
        for name, contents in files.items():
            entry = tarfile.TarInfo(name); entry.size = len(contents); entry.mode = 0o755 if name.startswith('bin/') else 0o644
            archive.addfile(entry, io.BytesIO(contents))
    body = stream.getvalue(); pin = hashlib.sha256(body).hexdigest()
    monkeypatch.setattr(helper, 'NETWORK_TOOLS_SHA256', pin)
    class Opener:
        def open(self, url, timeout):
            assert url == 'https://worker.example/install/' + pin + '.tar.gz'
            return io.BytesIO(body)
    monkeypatch.setattr(helper.urllib.request, 'build_opener', lambda *_args: Opener())
    commands = []
    def command(args, **_kwargs):
        commands.append(args)
        return SimpleNamespace(stdout='process\n')
    monkeypatch.setattr(helper.subprocess, 'run', command)
    monkeypatch.setenv('XDG_CONFIG_HOME', str(tmp_path / 'xdg'))
    original = Path.__dict__['home']; Path.home = classmethod(lambda _cls: tmp_path)
    try:
        assert helper.install_network_tools(config) == pin
    finally:
        Path.home = original
    assert (prefix / 'network-tools' / pin / 'bin/iptables').read_bytes() == files['bin/iptables']
    override = tmp_path / 'xdg/systemd/user/aq-sandbox-podman.service.d/30-aq-network-tools.conf'
    assert str(prefix / 'network-tools' / pin / 'bin') in override.read_text()
    assert commands[-1][-2:] == ['restart', 'aq-sandbox-podman.service']
    assert not any('sudo' in c or 'apt-get' in c or any('aq-node@' in a for a in c) for c in commands)


def test_host_companion_extracts_only_regular_allowlisted_files(tmp_path):
    import io
    import tarfile
    helper = login_helper()
    archive = tmp_path / 'bundle.tar.gz'
    def bundle(entries):
        with tarfile.open(archive, 'w:gz') as tar:
            for name, data, symlink in entries:
                info = tarfile.TarInfo(name)
                info.size = len(data)
                if symlink:
                    info.type = tarfile.SYMTYPE
                    info.linkname = '/bin/sh'
                tar.addfile(info, io.BytesIO(data) if not symlink else None)
    bundle([('aq-worker', b'worker', False), ('tmux', b'tmux', False), ('service.toml', b'secret', False), ('../../escape', b'bad', False)])
    destination = tmp_path / 'safe'; destination.mkdir()
    helper.host_bundle_files(archive, destination)
    assert sorted(p.name for p in destination.iterdir()) == ['aq-worker', 'tmux']
    assert not (tmp_path / 'escape').exists()
    bundle([('aq-worker', b'', True), ('tmux', b'tmux', False)])
    rejected = tmp_path / 'rejected'; rejected.mkdir()
    with pytest.raises(ValueError, match='Invalid host terminal'):
        helper.host_bundle_files(archive, rejected)
    bundle([('aq-worker', b'first', False), ('aq-worker', b'second', False), ('tmux', b'tmux', False)])
    duplicate = tmp_path / 'duplicate'; duplicate.mkdir()
    with pytest.raises(ValueError, match='Invalid host terminal'):
        helper.host_bundle_files(archive, duplicate)


def test_slot_release_leaves_the_order_for_the_worker(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    state = tmp_path / 'state'
    monkeypatch.setattr(helper, 'profile_state_root', lambda _: state)
    job = {'kind': 'slot_release_v1', 'operation_id': 'op', 'slot': 3}
    # Nothing held: refused, nothing written.
    assert not helper.run_diagnostic(config, job, 2)['ok']
    for directory in (state / 'nodes/2/slots/3', state / 'slots/2'):
        (directory / 'current').mkdir(parents=True)
        (directory / 'held').write_text('recovery_exhausted: attempt x: 404')
    assert helper.run_diagnostic(config, job, 2) is None, 'nothing is answered before the worker acts'
    assert (state / 'nodes/2/slots/3/current/server-released').read_text() == 'op'
    # The node's first slot lives at slots/<node>; another slot's order never reaches it.
    assert not (state / 'slots/2/current/server-released').exists()
    assert helper.run_diagnostic(config, {**job, 'slot': 1}, 2) is None
    assert (state / 'slots/2/current/server-released').exists()
    assert helper.run_diagnostic(config, {**job, 'slot': 0}, 2)['phase'] == 'receiver'


def test_archive_recovery_queues_only_the_named_generation(tmp_path, monkeypatch):
    config = tmp_path / "config"
    helper = login_helper()
    state = tmp_path / "state"
    monkeypatch.setattr(helper, "profile_state_root", lambda _: state)
    archive = "e1d71380-4b83-4877-801d-21a1dea48aae"
    slot = state / "nodes" / "2" / "slots" / "3"
    retained = slot / "reconciliation" / archive
    retained.mkdir(parents=True)
    (retained / "reconciliation.json").write_text(json.dumps({"id": archive}))
    current = slot / "current"
    current.mkdir()
    (current / "journal").write_text("new assignment")
    job = {"kind": "slot_recover_archive_v1", "slot": 3, "archive_id": archive}

    for _ in range(2):
        assert helper.run_diagnostic(config, job, 2) == {
            "ok": True, "phase": "archive_recovery_queued",
            "details": {"slot": 3, "archive_id": archive},
        }
    assert (retained / "reconciliation-retry").is_file()
    assert (current / "journal").read_text() == "new assignment"
    assert not helper.run_diagnostic(config, {**job, "slot": 1}, 2)["ok"]
    assert not helper.run_diagnostic(config, {**job, "archive_id": ".."}, 2)["ok"]


def test_slot_release_is_ok_only_once_the_slot_is_archived(tmp_path, monkeypatch):
    import uuid
    helper = login_helper(); package, config = login_profile(tmp_path)
    state = tmp_path / 'state'; slot = state / 'nodes/2/slots/3'; current = slot / 'current'
    monkeypatch.setattr(helper, 'profile_state_root', lambda _: state)
    stopped = []
    monkeypatch.setattr(helper, 'worker_stopped', lambda _: bool(stopped))
    current.mkdir(parents=True)
    (slot / 'held').write_text('result_source_retention_failed: attempt x: 403')
    first, second, third = (str(uuid.UUID(int=n)) for n in (1, 2, 3))
    jobs, receipts = [], []
    def request(_config, body, _slot):
        if body:
            receipts.append(body)
            return {'operation_id': None}
        return jobs.pop(0) if jobs else {'operation_id': None}
    monkeypatch.setattr(helper, 'diagnostic_request', request)
    poll = lambda: helper.sync_diagnostics_slot(package, config, 2)
    order = lambda operation: jobs.append({'kind': 'slot_release_v1', 'operation_id': operation, 'slot': 3, 'installer_sha256': None})

    order(first)
    poll()
    assert (current / 'server-released').read_text() == first
    order(first)  # The server hands a running order out again.
    poll()
    assert receipts == [], 'the worker has not acted on the order'
    # The worker's pass kept the slot: the order failed, with the reason.
    (current / 'server-release-held').write_text(first + '\nterminal_detach_failed: attempt x: disk')
    poll()
    assert [(r['operation_id'], r['report']['ok']) for r in receipts] == [(first, False)]
    assert 'terminal_detach_failed' in receipts[0]['report']['error']
    # A new order is not answered by the old pass; a stopped worker answers it.
    order(second)
    poll()
    assert len(receipts) == 1
    stopped.append(True)
    poll()
    assert (receipts[1]['operation_id'], receipts[1]['report']['ok']) == (second, False)
    stopped.clear()
    # Archived: ok, although the server hands nothing out any more.
    order(third)
    poll()
    (slot / 'archive').mkdir()
    current.rename(slot / 'archive/20261224T000000Z-abcd')
    (slot / 'held').unlink()
    poll()
    assert (receipts[2]['operation_id'], receipts[2]['report']) == (
        third, {'ok': True, 'phase': 'slot_release', 'details': {'slot': 3}})
    poll()
    assert len(receipts) == 3


def test_capabilities_refresh_leaves_the_order_and_reports_the_worker_outcome(tmp_path, monkeypatch):
    helper = login_helper(); package, config = login_profile(tmp_path)
    state = tmp_path / 'state'
    monkeypatch.setattr(helper, 'profile_state_root', lambda _: state)
    stopped = []
    monkeypatch.setattr(helper, 'worker_stopped', lambda _: bool(stopped))
    order = '3f1c0a52-6d8e-4b1f-9a70-2c4b5d6e7f80'
    job = {'kind': 'capabilities_refresh_v1', 'operation_id': order}
    first, other = state / 'slots/2/current', state / 'nodes/2/slots/3/current'
    for current in (first, other):
        current.mkdir(parents=True)
    # Every polling slot of the node gets the order; nothing is answered before the worker acts.
    assert helper.run_diagnostic(config, job, 2) is None
    assert (first / 'capabilities-refresh').read_text() == order
    assert (other / 'capabilities-refresh').read_text() == order
    # A slot that acted on an older order does not answer this one.
    (first / 'capabilities-refreshed').write_text('00000000-0000-4000-8000-000000000001\n')
    assert helper.run_diagnostic(config, job, 2) is None
    # The worker reprobed and still defers: ok, with the typed deferral code.
    code = 'environment_container_runtime_missing_usr_bin_podman'
    (other / 'capabilities-refreshed').write_text(order + '\n' + code)
    assert helper.run_diagnostic(config, job, 2) == {
        'ok': True, 'phase': 'capabilities_refresh', 'details': {'admission_deferral': code}}
    (other / 'capabilities-refreshed').write_text(order + '\n')
    assert helper.run_diagnostic(config, job, 2)['details'] == {'admission_deferral': None}
    # A stopped worker cannot act on a new order.
    stopped.append(True)
    report = helper.run_diagnostic(config, {**job, 'operation_id': '3f1c0a52-6d8e-4b1f-9a70-2c4b5d6e7f81'}, 2)
    assert not report['ok'] and report['phase'] == 'capabilities_refresh'
    assert helper.run_diagnostic(config, {**job, 'operation_id': 'op'}, 2)['phase'] == 'receiver'
