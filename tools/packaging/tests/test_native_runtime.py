"""Credential-free packaging boundaries; actual image smoke is a separate check."""
import hashlib
import importlib.util
import json
from pathlib import Path
import struct
import subprocess
import tarfile

import pytest

ROOT = Path(__file__).resolve().parents[3]


def module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


packager = module('packager', ROOT / 'scripts/package-native-runtime.py')
smoke = module('smoke', ROOT / 'packaging/native-runtime/smoke.py')


def test_copied_input_requires_exact_pin_and_regular_file(tmp_path):
    source = tmp_path / 'input'
    source.write_bytes(b'public input')
    pin = {'sha256': hashlib.sha256(source.read_bytes()).hexdigest(), 'bytes': 12}
    packager.checked_copy(source, tmp_path / 'good', pin)
    with pytest.raises(ValueError, match='checksum mismatch'):
        packager.checked_copy(source, tmp_path / 'bad', dict(pin, sha256='0' * 64))
    with pytest.raises(ValueError, match='size mismatch'):
        packager.checked_copy(source, tmp_path / 'size', dict(pin, bytes=10))
    link = tmp_path / 'link'
    link.symlink_to(source)
    with pytest.raises(ValueError, match='regular input'):
        packager.checked_copy(link, tmp_path / 'linked', pin)


@pytest.fixture
def package_repo(tmp_path, monkeypatch):
    repo = tmp_path / 'repo'
    repo.mkdir()
    subprocess.run(['git', 'init', '-q', str(repo)], check=True)
    (repo / 'Cargo.toml').write_text('[workspace]\n')
    (repo / 'Cargo.lock').write_text('version = 4\n')
    for crate in ('aq-worker', 'aq-agent-client', 'aq-session-host'):
        directory = repo / 'crates' / crate
        directory.mkdir(parents=True)
        (directory / 'Cargo.toml').write_text('[package]\nversion = "1.2.3"\n')
    (repo / 'vendor').mkdir()
    (repo / 'vendor/public').write_text('public')
    protocol = repo / 'protocol/aq-admission'
    protocol.mkdir(parents=True)
    (protocol / 'Cargo.toml').write_text('[package]\nname = "aq-admission"\nversion = "0.3.2"\n')
    embedded = repo / 'packaging/sandbox'
    embedded.mkdir(parents=True)
    for name in ('template_tool.py', 'credential_scan.py'):
        (embedded / name).write_text('# committed embedded tool\n')
    packaging = repo / packager.PACKAGE
    packaging.mkdir(parents=True)
    inputs = tmp_path / 'inputs'
    inputs.mkdir()
    (inputs / 'asset').write_bytes(b'public')
    (inputs / 'auth.json').write_text('INPUT SECRET')
    names = ('asset', *smoke.CODEX_COMPANIONS)
    for name in smoke.CODEX_COMPANIONS:
        path = inputs / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b'public')
    (inputs / 'codex-resources/auth.json').write_text('NESTED SECRET')
    pins = {'inputs': {name: {'sha256': hashlib.sha256(b'public').hexdigest()} for name in names}}
    (packaging / 'pins.json').write_text(json.dumps(pins))
    for name in ('Dockerfile', 'smoke.py'):
        (packaging / name).write_text('public')
    # Even tracked secrets outside the build allowlist must never enter context.
    (repo / '.aq').mkdir()
    (repo / '.aq/private-token').write_text('TRACKED SECRET')
    (repo / 'auth.json').write_text('TRACKED AUTH')
    subprocess.run(['git', '-C', str(repo), 'add', '.'], check=True)
    subprocess.run(['git', '-C', str(repo), 'commit', '-qm', 'fixture'], check=True)
    (repo / 'crates/aq-worker/auth.json').write_text('UNTRACKED SECRET')
    (repo / 'Cargo.toml').write_text('DIRTY SECRET')
    monkeypatch.setattr(packager, 'ROOT', repo)
    return repo, inputs, names


def test_context_uses_committed_allowlist_and_never_walks_input_or_worktree(tmp_path, package_repo):
    repo, inputs, names = package_repo
    protocol = repo / 'protocol/aq-admission'
    embedded = repo / 'packaging/sandbox'
    output = tmp_path / 'context'
    result = packager.package('HEAD', inputs, output)
    assert result['versions'] == {name: '1.2.3' for name in ('aq-worker', 'aq-agent', 'aq-session-host')}
    files = [path for path in output.rglob('*') if path.is_file()]
    assert {str(path.relative_to(output)) for path in files} == {
        'worker-source.tar', 'Dockerfile', 'smoke.py', 'pins.json', 'build.json', 'SHA256SUMS', *names}
    assert all(b'SECRET' not in path.read_bytes() and b'TRACKED AUTH' not in path.read_bytes()
               for path in files)
    subprocess.run(['sha256sum', '-c', 'SHA256SUMS'], cwd=output, check=True, capture_output=True)
    with tarfile.open(output / 'worker-source.tar') as archive:
        assert archive.extractfile('protocol/aq-admission/Cargo.toml').read() == (protocol / 'Cargo.toml').read_bytes()
        for name in ('template_tool.py', 'credential_scan.py'):
            assert archive.extractfile(f'packaging/sandbox/{name}').read() == (embedded / name).read_bytes()
    with pytest.raises(ValueError, match='already exists'):
        packager.package('HEAD', inputs, output)
    (inputs / 'codex-code-mode-host').unlink()
    with pytest.raises(FileNotFoundError, match='codex-code-mode-host'):
        packager.package('HEAD', inputs, tmp_path / 'incomplete')
    assert not (tmp_path / 'incomplete').exists()


def test_context_carries_the_pinned_tmux_patch_from_the_revision(tmp_path, package_repo):
    repo, inputs, names = package_repo
    patch = repo / 'packaging/tmux/fix.patch'
    patch.parent.mkdir(parents=True)
    patch.write_bytes(b'committed patch')
    pins_path = repo / packager.PACKAGE / 'pins.json'
    pins = json.loads(pins_path.read_text())
    pins['patches'] = {'fix.patch': {'path': 'packaging/tmux/fix.patch', 'applies_to': 'asset',
                                     'sha256': hashlib.sha256(b'committed patch').hexdigest()}}
    pins_path.write_text(json.dumps(pins))
    subprocess.run(['git', '-C', str(repo), 'add', '.'], check=True)
    subprocess.run(['git', '-C', str(repo), 'commit', '-qm', 'patch'], check=True)
    patch.write_bytes(b'dirty worktree patch')
    output = tmp_path / 'context'
    packager.package('HEAD', inputs, output)
    assert (output / 'fix.patch').read_bytes() == b'committed patch'
    assert any(line.endswith('  fix.patch') for line in (output / 'SHA256SUMS').read_text().splitlines())
    subprocess.run(['sha256sum', '-c', 'SHA256SUMS'], cwd=output, check=True, capture_output=True)
    pins['patches']['fix.patch']['sha256'] = '0' * 64
    pins_path.write_text(json.dumps(pins))
    subprocess.run(['git', '-C', str(repo), 'commit', '-qam', 'wrong pin'], check=True)
    with pytest.raises(ValueError, match='checksum mismatch: fix.patch'):
        packager.package('HEAD', inputs, tmp_path / 'refused')
    assert not (tmp_path / 'refused').exists()


def test_native_tmux_build_applies_the_pinned_vs16_patch():
    packaging = ROOT / 'packaging/native-runtime'
    pins = json.loads((packaging / 'pins.json').read_text())
    pin = pins['patches']['tmux-3.4-vs16-padding.patch']
    assert pin['applies_to'] in pins['inputs']
    assert hashlib.sha256((ROOT / pin['path']).read_bytes()).hexdigest() == pin['sha256']
    dockerfile = (packaging / 'Dockerfile').read_text()
    assert 'patch -d /tmux -p1 --forward --fuzz=0 < /inputs/tmux-3.4-vs16-padding.patch' in dockerfile
    assert dockerfile.index('--fuzz=0') < dockerfile.index('./configure --prefix=/opt/tmux')


@pytest.fixture
def codex_layout(tmp_path, monkeypatch):
    monkeypatch.setattr(smoke, 'IMAGE', tmp_path)
    header = bytearray(64)
    header[:6] = b'\x7fELF\x02\x01'
    struct.pack_into('<H', header, 18, 62)
    struct.pack_into('<HH', header, 54, 56, 0)
    pins = {'inputs': {}}
    for name in ('codex', *smoke.CODEX_COMPANIONS):
        path = tmp_path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(header)
        path.chmod(0o755)
        pins['inputs'][name] = {'sha256': hashlib.sha256(header).hexdigest(), 'bytes': len(header)}
    return pins


def test_codex_preflight_accepts_complete_pinned_layout(codex_layout):
    smoke.check_codex_layout(codex_layout)


@pytest.mark.parametrize('name', smoke.CODEX_COMPANIONS)
@pytest.mark.parametrize('damage', ['missing', 'modified', 'not_executable'])
def test_codex_preflight_refuses_incomplete_or_changed_companions(codex_layout, name, damage):
    path = smoke.IMAGE / name
    if damage == 'missing':
        path.unlink()
    elif damage == 'modified':
        path.write_bytes(b'wrong release')
    else:
        path.chmod(0o644)
    with pytest.raises(ValueError, match=name):
        smoke.check_codex_layout(codex_layout)


def test_image_copies_and_pins_the_codex_tool_closure():
    packaging = ROOT / 'packaging/native-runtime'
    pins = json.loads((packaging / 'pins.json').read_text())
    dockerfile = (packaging / 'Dockerfile').read_text()
    for name in smoke.CODEX_COMPANIONS:
        assert f'COPY --from=build /inputs/{name} /opt/aq-runtime/{name}\n' in dockerfile
        assert pins['inputs'][name]['version'] == pins['inputs']['codex']['version']
        assert len(pins['inputs'][name]['sha256']) == 64
        assert pins['inputs'][name]['bytes'] > 0
    assert 'ENV PATH="/opt/aq-runtime/codex-path:' in dockerfile


def test_wrong_architecture_or_wrapper_is_not_an_elf(tmp_path):
    path = tmp_path / 'codex'
    for data in (b'#!/bin/sh\n', b'\x7fELF\x02\x01' + bytes(58)):
        path.write_bytes(data)
        with pytest.raises(ValueError, match='not ELF64|not x86-64'):
            smoke.elf_interpreter(path)


def test_smoke_refuses_missing_library_even_if_ldd_exits_zero(tmp_path, monkeypatch):
    # Regression: tmux -V failed with libevent_core missing in I0's first image.
    result = subprocess.CompletedProcess(['ldd'], 0, 'libevent_core-2.1.so.7 => not found', '')
    monkeypatch.setattr(smoke, 'elf_interpreter', lambda path: True)
    monkeypatch.setattr(smoke.subprocess, 'run', lambda *args, **kwargs: result)
    with pytest.raises(ValueError, match='missing shared library'):
        smoke.check_dependencies(tmp_path / 'tmux', {})


@pytest.fixture
def git_layout(tmp_path, monkeypatch):
    root = tmp_path / 'runtime'
    (root / 'bin').mkdir(parents=True)
    monkeypatch.setattr(smoke, 'GIT_RUNTIME', root)
    header = bytearray(64)
    header[:6] = b'\x7fELF\x02\x01'
    struct.pack_into('<H', header, 18, 62)
    struct.pack_into('<HH', header, 54, 56, 0)
    for name in smoke.GIT_RUNTIME_PROGRAMS:
        path = root / 'bin' / name
        path.write_bytes(header)
        path.chmod(0o755)
    return root


@pytest.mark.parametrize('name', smoke.GIT_RUNTIME_PROGRAMS)
@pytest.mark.parametrize('damage', ['modified', 'missing', 'not_executable'])
def test_git_runtime_refuses_damaged_binary(git_layout, name, damage):
    record = smoke.git_runtime_installation()
    smoke.verify_git_runtime(record)
    path = git_layout / 'bin' / name
    if damage == 'modified':
        path.write_bytes(path.read_bytes() + b'changed')
    elif damage == 'missing':
        path.unlink()
    else:
        path.chmod(0o644)
    with pytest.raises((ValueError, FileNotFoundError)):
        smoke.verify_git_runtime(record)


def test_image_tamper_driver_exercises_both_binaries(git_layout):
    assert smoke.verify_tamper_rejection() == {'tampered_binaries_rejected': 2}


def test_stripped_env_has_only_trusted_paths_and_no_inherited_credentials(tmp_path, monkeypatch):
    monkeypatch.setenv('GITHUB_TOKEN', 'must-not-inherit')
    monkeypatch.setenv('PATH', '.')
    git = tmp_path / 'bin/git'
    env = smoke.node_git_stripped_env(git, tmp_path / 'checkout/git-lfs')
    assert env['PATH'] == f'{git.parent}:/usr/bin:/bin'
    assert len(env) == 13
    assert env['GIT_LFS_SKIP_SMUDGE'] == env['GIT_LFS_SKIP_PUSH'] == '1'
    assert env['HOME'] == env['NETRC'] == '/dev/null'
    assert 'GITHUB_TOKEN' not in env


def test_probe_rejects_missing_lfs(tmp_path):
    import shutil
    git = shutil.which('git')
    version = subprocess.check_output([git, '--version'], text=True).strip().split()[-1]
    pins = {'inputs': {'git.tar.xz': {'version': version}, 'git-lfs': {'version': '3'}}}
    with pytest.raises(FileNotFoundError):
        smoke.probe_node_git_binaries(pins, git, tmp_path / 'missing-lfs')


def test_pinned_download_rejects_tampering(tmp_path, monkeypatch):
    import io
    downloader = module('git_inputs', ROOT / 'scripts/prepare-git-runtime.py')
    monkeypatch.setattr(downloader, 'urlopen', lambda _: io.BytesIO(b'tampered archive'))
    pins = {'inputs': {'git-lfs-test': {'url': 'https://example.invalid/public', 'sha256': '0' * 64}}}
    with pytest.raises(ValueError, match='checksum mismatch'):
        downloader.prepare(pins, tmp_path)
    assert not (tmp_path / 'git-lfs-test').exists()


@pytest.mark.parametrize('which', ['git', 'lfs', 'via_git'])
def test_probe_rejects_version_prefix_match(tmp_path, monkeypatch, which):
    pins = {'inputs': {'git.tar.xz': {'version': '2.56.0'}, 'git-lfs': {'version': '3.8.1'}}}
    outputs = ['git version 2.56.0', 'git-lfs/3.8.1 (fixture)', 'git-lfs/3.8.1 (fixture)']
    index = ['git', 'lfs', 'via_git'].index(which)
    outputs[index] = outputs[index].replace('2.56.0', '2.56.00').replace('3.8.1 ', '3.8.10 ')
    sequence = iter(outputs)
    monkeypatch.setattr(smoke, 'command', lambda *args, **kwargs: next(sequence))
    with pytest.raises(ValueError, match='version differs from pin'):
        smoke.probe_node_git_binaries(pins, tmp_path / 'git', tmp_path / 'git-lfs')


FIXTURES = Path(__file__).resolve().parent / 'fixtures'
PINS = json.loads((ROOT / 'packaging/native-runtime/pins.json').read_text())


def recorded_capabilities(name):
    return json.loads((FIXTURES / name).read_text())['reply']


def test_aq_git_contract_accepts_the_pinned_release_recording():
    recorded = json.loads((FIXTURES / 'aq-git-capabilities-71a9f7b.json').read_text())
    pin = PINS['inputs'][smoke.AQ_GIT_PIN]
    # The recording comes from the exact pinned source archive.
    assert recorded['recorded_from']['source_revision'] == pin['source_revision']
    assert recorded['recorded_from']['source_archive_sha256'] == pin['sha256']
    evidence = smoke.verify_aq_git_contract(recorded['reply']['result'], PINS)
    assert evidence['version'] == pin['version'] == '0.2.0'
    assert evidence['git']['direct_submodules'] == 'committed_declarations_v1'
    assert evidence['git']['gitlink_protection'] == 'authorized_pin_update_v1'
    assert evidence['lfs']['source_exchange'] == 'verified_range_v1'
    assert 'lfs_v1' in evidence['feature_profiles']


def test_aq_git_contract_refuses_the_stale_release_with_the_same_version():
    # v0.2.0 reports the pinned version string but lacks the source contract.
    stale = recorded_capabilities('aq-git-capabilities-v0.2.0.json')['result']
    assert stale['version'] == PINS['inputs'][smoke.AQ_GIT_PIN]['version']
    with pytest.raises(ValueError, match='stale aq-git|unsupported aq-git source contract'):
        smoke.verify_aq_git_contract(stale, PINS)


@pytest.mark.parametrize('path, value, message', [
    (('version',), '0.1.0', 'differs from pin'),
    (('protocol_version',), 2, 'protocol_version unsupported'),
    (('artifact_format_version',), None, 'artifact_format_version unsupported'),
    (('git', 'feature_profiles'), ['no_attributes_v1'], 'feature_profiles'),
    (('git', 'lfs', 'source_exchange'), 'raw_v0', 'git.lfs.source_exchange'),
    (('git', 'lfs', 'smudge'), True, 'git.lfs.smudge'),
    (('git', 'lfs'), None, 'git.lfs absent'),
    (('git', 'direct_submodules'), None, 'git.direct_submodules'),
    (('git', 'gitlink_protection'), 'none', 'git.gitlink_protection'),
    (('git', 'historical_child_retention'), None, 'git.historical_child_retention'),
    (('git', 'checkout_profile'), 'all_attributes', 'git.checkout_profile'),
    (('operations',), ['capabilities'], 'missing source operations'),
])
def test_aq_git_contract_refuses_each_unsupported_source_field(path, value, message):
    capabilities = recorded_capabilities('aq-git-capabilities-71a9f7b.json')['result']
    target = capabilities
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    with pytest.raises(ValueError, match=message):
        smoke.verify_aq_git_contract(capabilities, PINS)


def fake_aq_git(tmp_path, reply):
    script = tmp_path / 'aq-git'
    payload = tmp_path / 'reply.json'
    payload.write_text(reply if isinstance(reply, str) else json.dumps(reply))
    script.write_text(f'#!/bin/sh\n[ "$4" = --git-executable ] && [ "$6" = capabilities ] || exit 9\n'
                      f'cat "{payload}"\n')
    script.chmod(0o755)
    return script


def test_aq_git_contract_probe_runs_the_installed_binary_offline(tmp_path):
    reply = recorded_capabilities('aq-git-capabilities-71a9f7b.json')
    evidence = smoke.probe_aq_git_contract(PINS, fake_aq_git(tmp_path, reply), '/usr/bin/git')
    assert evidence['version'] == '0.2.0'
    refused = dict(reply, ok=False)
    with pytest.raises(ValueError, match='capabilities refused'):
        smoke.probe_aq_git_contract(PINS, fake_aq_git(tmp_path, refused), '/usr/bin/git')
    with pytest.raises(ValueError, match='invalid JSON'):
        smoke.probe_aq_git_contract(PINS, fake_aq_git(tmp_path, 'not json'), '/usr/bin/git')
    stale = recorded_capabilities('aq-git-capabilities-v0.2.0.json')
    with pytest.raises(ValueError, match='stale aq-git|unsupported aq-git source contract'):
        smoke.probe_aq_git_contract(PINS, fake_aq_git(tmp_path, stale), '/usr/bin/git')


def test_aq_git_contract_evidence_records_source_commit_digest_and_probes(tmp_path):
    import shutil
    binary = tmp_path / 'aq-git'
    shutil.copyfile('/usr/bin/true', binary)
    binary.chmod(0o755)
    contract = smoke.verify_aq_git_contract(
        recorded_capabilities('aq-git-capabilities-71a9f7b.json')['result'], PINS)
    probes = {'git': 'git version 2.56.0', 'git-lfs': 'git-lfs/3.8.1 (fixture)'}
    evidence = smoke.git_capability_evidence(PINS, contract, probes, binary)
    pin = PINS['inputs'][smoke.AQ_GIT_PIN]
    assert evidence['aq_git']['source_revision'] == pin['source_revision']
    assert evidence['aq_git']['source_archive_sha256'] == pin['sha256']
    assert evidence['aq_git']['binary']['sha256'] == hashlib.sha256(binary.read_bytes()).hexdigest()
    assert evidence['runtime_probes'] == probes
    assert set(evidence['features']) == {'lfs_v1', 'submodule_v1'}
    # A changed binary changes the recorded evidence the final smoke compares.
    binary.write_bytes(binary.read_bytes() + b'changed')
    assert smoke.git_capability_evidence(PINS, contract, probes, binary) != evidence


def test_real_aq_git_contract(tmp_path):
    """The actually built pinned binary (CI or AQ_TEST_AQ_GIT=/path/to/aq-git)."""
    import os
    import shutil
    binary = os.environ.get('AQ_TEST_AQ_GIT')
    if not binary:
        pytest.skip('set AQ_TEST_AQ_GIT to a binary built from the pinned aq-git archive')
    evidence = smoke.probe_aq_git_contract(PINS, binary, shutil.which('git'))
    assert evidence['version'] == PINS['inputs'][smoke.AQ_GIT_PIN]['version']


def git_archive(tmp_path):
    repo = tmp_path / 'aq-git'
    repo.mkdir()
    env = {'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1', 'PATH': '/usr/bin:/bin:/usr/local/bin'}
    run = lambda *args: subprocess.check_output(['git', '-C', str(repo), '-c', 'user.name=t',
                                                 '-c', 'user.email=t@invalid', *args], env=env, text=True)
    run('init', '-q')
    (repo / 'Cargo.toml').write_text('[workspace]\n')
    run('add', '--all')
    run('commit', '-q', '-m', 'source')
    commit = run('rev-parse', 'HEAD').strip()
    archive = tmp_path / 'aq-git-source.tar.gz'
    run('archive', '--format=tar.gz', '--output', str(archive), commit)
    return archive, commit


def test_aq_git_source_archive_is_bound_to_its_pinned_commit(tmp_path):
    archive, commit = git_archive(tmp_path)
    pin = {'source_revision': commit, 'sha256': hashlib.sha256(archive.read_bytes()).hexdigest(),
           'version': '0.2.0'}
    assert packager.aq_git_source(archive, pin) == {
        'source_revision': commit, 'source_archive_sha256': pin['sha256'], 'version': '0.2.0'}
    with pytest.raises(ValueError, match='not pinned'):
        packager.aq_git_source(archive, dict(pin, source_revision='0' * 40))
    plain = tmp_path / 'plain.tar.gz'
    with tarfile.open(plain, 'w:gz') as output:
        output.add(tmp_path / 'aq-git' / 'Cargo.toml', 'Cargo.toml')
    with pytest.raises(ValueError, match='not pinned'):
        packager.aq_git_source(plain, pin)


def test_aq_git_source_pin_is_the_verified_protected_release():
    pin = PINS['inputs'][smoke.AQ_GIT_PIN]
    assert pin == {
        'version': '0.2.0',
        'repository': 'https://github.com/aq-platform/aq-git',
        'source_revision': '71a9f7bd3edf807403d548492361b75c4c70a89e',
        'sha256': '711d850f9fd1b60f2f65351f369ca15dfeac2b8a27af5e245e28813bfc979225',
    }
    readme = (ROOT / 'packaging/native-runtime/README.md').read_text()
    assert pin['source_revision'] in readme and pin['sha256'] in readme


def test_aq_git_image_manifest_refuses_a_worker_built_from_a_different_commit(monkeypatch):
    build = {'versions': {'aq-worker': '0.5.1', 'aq-agent': '0.1.0'},
             'source_revision': '1' * 40}
    monkeypatch.setattr(smoke, 'command', lambda *_a, **_kw: 'aq-worker 0.5.1+' + '2' * 40)
    with pytest.raises(ValueError, match='worker binary revision differs'):
        smoke.installed_versions({}, build, PINS)
