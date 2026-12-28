#!/usr/bin/env python3
"""Offline installation smoke only. Grants no runtime/provider qualification."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import struct
import subprocess
import tempfile
import time

IMAGE = Path('/opt/aq-runtime')
GIT_RUNTIME = Path('/opt/aq-git-runtime')
GIT_RUNTIME_PROGRAMS = ('git', 'git-lfs')
METADATA = Path('/usr/share/agent-q')
PROGRAMS = ('aq-worker', 'aq-session-host', 'aq-agent', 'aq-git', 'codex', 'tmux')
CODEX_COMPANIONS = ('codex-code-mode-host', 'codex-path/rg', 'codex-resources/bwrap')
AQ_GIT_PIN = 'aq-git-source.tar.gz'
# The workspace source contract the worker needs from its embedded aq-git, as
# reported by the binary itself (`aq-git --json capabilities`). aq-git v0.2.0
# reports the same version string without it, so a version match alone is
# never accepted: a stale or substituted aq-git fails qualification here.
AQ_GIT_SOURCE_CONTRACT = {
    'protocol_version': 1,
    'artifact_format_version': 1,
    'operations': ('repo.show', 'artifact.import', 'artifact.export', 'workspace.create',
                   'workspace.inspect', 'workspace.checkpoint', 'workspace.retire',
                   'workspace.snapshot', 'retention.inspect', 'retention.release',
                   'repo.cache-evict', 'submodules', 'lfs.inventory', 'lfs.read',
                   'repo.retain_commit'),
    'git': {'checkout_profile': 'no_attributes_v1', 'checkpoint_author': True,
            'direct_submodules': 'committed_declarations_v1',
            'gitlink_protection': 'authorized_pin_update_v1',
            'historical_child_retention': 'authorized_commit_v1'},
    'feature_profiles': ('lfs_v1',),
    'lfs': {'pointer_discovery': True, 'smudge': False, 'read': 'verified_raw_v1',
            'source_exchange': 'verified_range_v1'},
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def elf_interpreter(path):
    """Require Linux x86-64 ELF and detect PT_INTERP without binutils at runtime."""
    with path.open('rb') as stream:
        header = stream.read(64)
        require(len(header) == 64 and header[:6] == b'\x7fELF\x02\x01', f'{path}: not ELF64 little endian')
        require(struct.unpack_from('<H', header, 18)[0] == 62, f'{path}: not x86-64')
        offset = struct.unpack_from('<Q', header, 32)[0]
        size, count = struct.unpack_from('<HH', header, 54)
        require(size >= 56 and count <= 1024, f'{path}: invalid ELF program table')
        for index in range(count):
            stream.seek(offset + index * size)
            entry = stream.read(size)
            require(len(entry) == size, f'{path}: short ELF program header')
            if struct.unpack_from('<I', entry)[0] == 3:
                return True
    return False


def checked_executable_entry(path, name, single_link=True):
    metadata = path.lstat()
    require(stat.S_ISREG(metadata.st_mode) and metadata.st_mode & 0o111
            and not metadata.st_mode & 0o022 and (not single_link or metadata.st_nlink == 1),
            f'{name}: unsafe installed executable')
    elf_interpreter(path)
    return {'name': name, 'path': str(path), 'sha256': digest(path), 'bytes': metadata.st_size}


def installation():
    rows = [checked_executable_entry(IMAGE / name, name) for name in PROGRAMS]
    return {'schema_version': 1, 'programs': rows}


def git_runtime_installation(root=None):
    root = root or GIT_RUNTIME
    rows = [checked_executable_entry(root / 'bin' / name, name, single_link=False) for name in GIT_RUNTIME_PROGRAMS]
    return {'schema_version': 1, 'programs': rows}


def verify_git_runtime(expected_record, root=None):
    observed = git_runtime_installation(root)
    require(observed == expected_record, 'git runtime binary mismatch or tampered')
    return observed


def verify_tamper_rejection():
    import shutil
    with tempfile.TemporaryDirectory(prefix='aq-git-tamper-') as work:
        root = Path(work)
        (root / 'bin').mkdir()
        for name in GIT_RUNTIME_PROGRAMS:
            shutil.copyfile(GIT_RUNTIME / 'bin' / name, root / 'bin' / name)
            (root / 'bin' / name).chmod(0o755)
        expected = git_runtime_installation(root)
        for name in GIT_RUNTIME_PROGRAMS:
            path = root / 'bin' / name
            original = path.read_bytes()
            path.write_bytes(original + b'tampered')
            try:
                verify_git_runtime(expected, root)
            except ValueError as error:
                require('tampered' in str(error), 'unexpected integrity failure')
            else:
                raise ValueError(f'{name}: accepted tampered binary')
            path.write_bytes(original)
    return {'tampered_binaries_rejected': len(GIT_RUNTIME_PROGRAMS)}


def command(argv, env, expected=None, code=0, cwd=None):
    result = subprocess.run(argv, env=env, cwd=cwd, capture_output=True, text=True, timeout=30)
    require(result.returncode == code, f'{argv[0]}: exit {result.returncode}: {result.stderr[:1024]}')
    if expected is not None:
        require(expected in result.stdout + result.stderr, f'{argv[0]}: missing {expected!r}')
    return result.stdout.strip()


def raw_command(argv, env, cwd=None):
    result = subprocess.run(argv, env=env, cwd=cwd, capture_output=True, timeout=30)
    require(result.returncode == 0,
            f'{argv!r}: exit {result.returncode}: {result.stderr.decode("utf-8", "replace")[:1024]}')
    return result.stdout


def check_dependencies(path, env):
    if elf_interpreter(path):
        output = command(['/usr/bin/ldd', str(path)], env)
        require('not found' not in output, f'{path}: missing shared library')


VS16_ROW = '\u26a0\ufe0fX'  # WARNING SIGN, VARIATION SELECTOR-16, X


def check_vs16_width(tmux, socket, env):
    """Require the pinned VS16 padding patch: U+26A0 U+FE0F is two columns with X right after it.

    Unpatched tmux 3.4 also reports cursor_x 3 but keeps a stray blank (`capture-pane`
    shows a space before X), and tmux 3.3a gives the sequence one column (cursor_x 2).
    """
    command([str(tmux), '-u', '-S', socket, '-f', '/dev/null', 'new-session', '-d', '-s', 'vs16',
             '-x', '20', '-y', '2', "printf '\\342\\232\\240\\357\\270\\217X'; exec /bin/sleep 30"], env)
    cursor = ''
    for _ in range(50):
        cursor = command([str(tmux), '-S', socket, 'display-message', '-p', '-t', 'vs16', '#{cursor_x}'], env)
        if cursor != '0':
            break
        time.sleep(0.1)
    row = command([str(tmux), '-u', '-S', socket, 'capture-pane', '-p', '-t', 'vs16'], env).split('\n')[0]
    require(cursor == '3' and row == VS16_ROW,
            f'{tmux}: VS16 width model not patched (cursor_x {cursor}, row {row!r})')


def check_codex_layout(pins):
    """Refuse the version-only installation that cannot execute any tool calls."""
    for name in ('codex', *CODEX_COMPANIONS):
        path = IMAGE / name
        require(path.is_file() and not path.is_symlink(), f'{name}: missing regular Codex executable')
        metadata = path.stat()
        require(metadata.st_mode & 0o111 and not metadata.st_mode & 0o022,
                f'{name}: unsafe installed executable')
        pin = pins['inputs'][name]
        require(digest(path) == pin['sha256'] and metadata.st_size == pin['bytes'],
                f'{name}: Codex pin mismatch')
        elf_interpreter(path)


def installed_executables():
    # Check Git's installed helper ELFs too; version alone misses lazy helper dependencies.
    paths = [IMAGE / name for name in (*PROGRAMS, *CODEX_COMPANIONS)]
    for path in GIT_RUNTIME.rglob('*'):
        if path.is_symlink() or not path.is_file():
            continue
        with path.open('rb') as stream:
            if stream.read(4) == b'\x7fELF':
                paths.append(path)
    return paths


def node_git_stripped_env(git_exe, lfs_exe):
    """Exact stripped environment used by aq-node-git, including trusted PATH."""
    parents = []
    for candidate in (Path(git_exe),):
        for parent in (candidate.parent, candidate.resolve().parent):
            if parent.is_absolute() and str(parent) not in parents:
                parents.append(str(parent))
    for fallback in ('/usr/bin', '/bin'):
        if fallback not in parents:
            parents.append(fallback)
    return {
        'PATH': ':'.join(parents),
        'LC_ALL': 'C',
        'HOME': '/dev/null',
        'NETRC': '/dev/null',
        'GIT_CONFIG_NOSYSTEM': '1',
        'GIT_CONFIG_GLOBAL': '/dev/null',
        'GIT_TERMINAL_PROMPT': '0',
        'GIT_LFS_SKIP_SMUDGE': '1',
        'GIT_LFS_SKIP_PUSH': '1',
        'GIT_AUTHOR_NAME': 'AQ Worker',
        'GIT_AUTHOR_EMAIL': 'worker@invalid',
        'GIT_COMMITTER_NAME': 'AQ Worker',
        'GIT_COMMITTER_EMAIL': 'worker@invalid',
    }


def git_pin_version(pins):
    for key in ('git-2.56.0.tar.xz', 'git.tar.xz'):
        if key in pins['inputs']:
            return pins['inputs'][key]['version']
    raise ValueError('missing pinned git input')


def git_lfs_pin_version(pins):
    for key, value in pins['inputs'].items():
        if key.startswith('git-lfs'):
            return value['version']
    raise ValueError('missing pinned git-lfs input')


def probe_node_git_binaries(pins, git_exe=None, lfs_exe=None):
    git_path = Path(git_exe or (GIT_RUNTIME / 'bin/git'))
    lfs_path = Path(lfs_exe or (GIT_RUNTIME / 'bin/git-lfs'))
    require(git_path.is_absolute() and lfs_path.is_absolute(), 'trusted git paths must be absolute')
    env = node_git_stripped_env(git_path, lfs_path)
    expected_git = f'git version {git_pin_version(pins)}'
    expected_lfs = f'git-lfs/{git_lfs_pin_version(pins)}'
    git_out = command([str(git_path), '--version'], env, expected_git, cwd='/')
    lfs_out = command([str(lfs_path), 'version'], env, expected_lfs, cwd='/')
    via_git = command([str(git_path), 'lfs', 'version'], env, expected_lfs, cwd='/')
    require(git_out == expected_git, 'Git version differs from pin')
    require(lfs_out.split()[0] == expected_lfs and via_git.split()[0] == expected_lfs,
            'Git LFS version differs from pin')
    with tempfile.TemporaryDirectory(prefix='aq-shadow-') as work:
        checkout = Path(work) / 'checkout'
        checkout.mkdir()
        sentinel = Path(work) / 'shadow-executed'
        for shadow in ('git', 'git-lfs'):
            script = checkout / shadow
            script.write_text(f'#!/bin/sh\necho "{shadow}" >> "{sentinel}"\nexit 99\n')
            script.chmod(0o755)
        command([str(git_path), '--version'], env, expected_git, cwd=checkout)
        command([str(git_path), 'lfs', 'version'], env, expected_lfs, cwd=checkout)
        command([str(lfs_path), 'version'], env, expected_lfs, cwd=checkout)
        require(not sentinel.exists(), 'shadow binary in checkout was executed')
    return {'git': git_out, 'git-lfs': lfs_out, 'git-lfs-via-git': via_git}


def verify_offline_lfs_clean_filters(git_exe=None, lfs_exe=None):
    git_path = str(git_exe or (GIT_RUNTIME / 'bin/git'))
    lfs_path = Path(lfs_exe or (GIT_RUNTIME / 'bin/git-lfs'))
    env = node_git_stripped_env(git_path, lfs_path)
    git_flags = [
        '-c', 'credential.helper=',
        '-c', 'core.hooksPath=/dev/null',
        '-c', 'http.followRedirects=false',
        '-c', 'protocol.allow=never',
        '-c', 'protocol.http.allow=always',
        '-c', 'protocol.https.allow=always',
        '-c', 'commit.gpgSign=false',
        '-c', 'gc.autoDetach=false',
        '-c', 'lfs.locksverify=false',
        '-c', 'lfs.url=',
        '-c', 'lfs.fetchexclude=*',
        '-c', 'lfs.standalonetransferagent=',
        '-c', 'lfs.concurrenttransfers=0',
        '-c', 'filter.lfs.required=true',
        '-c', 'filter.lfs.clean=git-lfs clean -- %f',
        '-c', 'filter.lfs.smudge=git-lfs smudge --skip -- %f',
        '-c', 'filter.lfs.process=git-lfs filter-process --skip',
    ]
    def run_git(repo, *args):
        return command([git_path, '-C', str(repo), *git_flags, *args], env)

    with tempfile.TemporaryDirectory(prefix='aq-lfs-smoke-') as tmp:
        root = Path(tmp)
        shared = root / 'shared.git'
        shared.mkdir()
        run_git(shared, 'init', '--bare', '--quiet', '--initial-branch=main')
        run_git(shared, 'lfs', 'install', '--local', '--skip-repo', '--skip-smudge')
        hooks = shared / 'hooks'
        if hooks.exists():
            non_samples = [p.name for p in hooks.iterdir() if not p.name.endswith('.sample')]
            require(not non_samples, f'LFS hooks installed in shared repo: {non_samples}')
        require(run_git(shared, 'config', '--local', '--get', 'filter.lfs.clean') ==
                'git-lfs clean -- %f', 'shared clean filter not installed')
        # A real hook must never run, even for ordinary commits without --no-verify.
        hook_sentinel = root / 'hook-executed'
        hooks.mkdir(exist_ok=True)
        hook = hooks / 'pre-commit'
        hook.write_text(f'#!/bin/sh\ntouch "{hook_sentinel}"\nexit 99\n')
        hook.chmod(0o755)
        wt1 = root / 'wt1'
        wt2 = root / 'wt2'
        run_git(shared, 'worktree', 'add', '--quiet', '--orphan', '-b', 'wt1', str(wt1))
        payload = bytes(range(256)) * 4096
        expected_sha1 = hashlib.sha256(payload).hexdigest()
        expected_ptr1 = f'version https://git-lfs.github.com/spec/v1\noid sha256:{expected_sha1}\nsize {len(payload)}\n'.encode()
        (wt1 / 'design').mkdir()
        (wt1 / 'design/.gitattributes').write_text('*.bin filter=lfs diff=lfs merge=lfs -text\n')
        (wt1 / 'design/brand logo.bin').write_bytes(payload)
        (wt1 / 'code.txt').write_text('v1\n')
        (wt1 / '.lfsconfig').write_text('[lfs]\nurl = http://127.0.0.1:1/never-download\n')
        run_git(wt1, 'add', '--all')
        run_git(wt1, 'commit', '--quiet', '-m', 'track asset')
        commit1 = run_git(wt1, 'rev-parse', 'HEAD')
        blob1 = raw_command([git_path, '-C', str(wt1), *git_flags, 'cat-file', 'blob', f'{commit1}:design/brand logo.bin'], env)
        require(blob1 == expected_ptr1, f'unexpected LFS pointer v1: {blob1!r}')

        # Second simultaneous linked worktree checks out offline without downloading.
        run_git(shared, 'worktree', 'add', '--quiet', '--detach', str(wt2), commit1)
        require((wt2 / 'design/brand logo.bin').read_bytes() == expected_ptr1, 'offline checkout smudged/downloaded')
        # Code-only edit in wt2 leaves the pointer byte-identical.
        (wt2 / 'code.txt').write_text('v2 code\n')
        run_git(wt2, 'add', '--all')
        run_git(wt2, 'commit', '--quiet', '-m', 'code only')
        blob_code = raw_command([git_path, '-C', str(wt2), *git_flags, 'cat-file', 'blob', 'HEAD:design/brand logo.bin'], env)
        require(blob_code == expected_ptr1, 'code-only edit changed LFS pointer')

        # Asset history test: append 'revision 2', commit, then revert in another commit.
        payload2 = payload + b'revision 2'
        expected_sha2 = hashlib.sha256(payload2).hexdigest()
        expected_ptr2 = f'version https://git-lfs.github.com/spec/v1\noid sha256:{expected_sha2}\nsize {len(payload2)}\n'.encode()
        (wt1 / 'design/brand logo.bin').write_bytes(payload2)
        run_git(wt1, 'add', '--all')
        run_git(wt1, 'commit', '--quiet', '-m', 'revision 2')
        blob2 = raw_command([git_path, '-C', str(wt1), *git_flags, 'cat-file', 'blob', 'HEAD:design/brand logo.bin'], env)
        require(blob2 == expected_ptr2, f'unexpected LFS pointer v2: {blob2!r}')
        run_git(wt1, 'revert', '--no-edit', 'HEAD')
        blob3 = raw_command([git_path, '-C', str(wt1), *git_flags, 'cat-file', 'blob', 'HEAD:design/brand logo.bin'], env)
        require(blob3 == expected_ptr1, f'revert did not restore original pointer: {blob3!r}')
        # Both linked worktrees can clean at the same time using the shared LFS store.
        from concurrent.futures import ThreadPoolExecutor
        for worktree in (wt1, wt2):
            (worktree / 'design/brand logo.bin').write_bytes(payload2)
        with ThreadPoolExecutor(max_workers=2) as pool:
            list(pool.map(lambda wt: run_git(wt, 'add', '--all'), (wt1, wt2)))
        for worktree in (wt1, wt2):
            staged = raw_command([git_path, '-C', str(worktree), *git_flags,
                                  'show', ':design/brand logo.bin'], env)
            require(staged == expected_ptr2, 'concurrent clean pointer mismatch')
        require(not hook_sentinel.exists(), 'repository hook executed')
        return {'linked_worktrees': 2, 'history_commits': 3,
                'original': {'bytes': len(payload), 'sha256': expected_sha1},
                'revision_2': {'bytes': len(payload2), 'sha256': expected_sha2}}



def verify_aq_git_contract(capabilities, pins):
    """Return the contract evidence, or refuse a stale aq-git or unsupported source contract."""
    pin = pins['inputs'][AQ_GIT_PIN]
    require(isinstance(capabilities, dict), 'aq-git capabilities: not an object')
    require(capabilities.get('version') == pin['version'],
            f"aq-git version {capabilities.get('version')!r} differs from pin {pin['version']!r}")
    contract = AQ_GIT_SOURCE_CONTRACT
    for key in ('protocol_version', 'artifact_format_version'):
        require(capabilities.get(key) == contract[key], f'aq-git {key} unsupported')
    operations = capabilities.get('operations')
    require(isinstance(operations, list), 'aq-git operations absent')
    missing = [op for op in contract['operations'] if op not in operations]
    require(not missing, f'stale aq-git: missing source operations {missing}')
    git = capabilities.get('git')
    require(isinstance(git, dict), 'aq-git git capabilities absent')
    for key, value in contract['git'].items():
        require(git.get(key) == value, f'unsupported aq-git source contract: git.{key}={git.get(key)!r}')
    profiles = git.get('feature_profiles')
    require(isinstance(profiles, list) and all(p in profiles for p in contract['feature_profiles']),
            f'unsupported aq-git source contract: feature_profiles={profiles!r}')
    lfs = git.get('lfs')
    require(isinstance(lfs, dict), 'unsupported aq-git source contract: git.lfs absent')
    for key, value in contract['lfs'].items():
        require(lfs.get(key) == value, f'unsupported aq-git source contract: git.lfs.{key}={lfs.get(key)!r}')
    return {'version': capabilities['version'],
            'protocol_version': capabilities['protocol_version'],
            'operations': sorted(contract['operations']),
            'git': {key: git[key] for key in contract['git']},
            'feature_profiles': sorted(profiles),
            'lfs': {key: lfs[key] for key in contract['lfs']}}


def probe_aq_git_contract(pins, aq_git=None, git=None):
    """Run the installed aq-git offline against a new private state root."""
    aq_git = Path(aq_git or (IMAGE / 'aq-git'))
    git = Path(git or (GIT_RUNTIME / 'bin/git'))
    with tempfile.TemporaryDirectory(prefix='aq-git-contract-') as state:
        env = {'PATH': '/usr/bin:/bin', 'LC_ALL': 'C', 'HOME': state}
        output = command([str(aq_git), '--state-dir', str(Path(state) / 'root'), '--json',
                          '--git-executable', str(git), 'capabilities'], env)
    try:
        reply = json.loads(output)
    except json.JSONDecodeError as error:
        raise ValueError(f'aq-git capabilities: invalid JSON: {error}') from None
    require(isinstance(reply, dict) and reply.get('ok') is True, 'aq-git capabilities refused')
    return verify_aq_git_contract(reply.get('result'), pins)


def git_capability_evidence(pins, contract, probes, aq_git=None):
    """Immutable worker-manifest record: verified Git source and runtime probes.

    Feature support is still reprobed by each worker registration
    (`aq-worker git-features`); submodule_v1 also needs the installation's
    worker-to-daemon mount mapping, which an image cannot prove.
    """
    pin = pins['inputs'][AQ_GIT_PIN]
    return {'schema_version': 1,
            'aq_git': {'source_revision': pin['source_revision'],
                       'source_archive_sha256': pin['sha256'],
                       'version': pin['version'],
                       'binary': checked_executable_entry(Path(aq_git or (IMAGE / 'aq-git')), 'aq-git'),
                       'contract': contract},
            'runtime_probes': probes,
            'features': {'lfs_v1': 'image_proven_reprobed_at_registration',
                         'submodule_v1': 'requires_installation_mount_mapping'}}


def installed_versions(env, build, pins):

    versions = {}
    for name in ('aq-worker', 'aq-agent'):
        versions[name] = command([str(IMAGE / name), '--version'], env,
                                 f'{name} {build["versions"][name]}')
    require(versions['aq-worker'] == f'aq-worker {build["versions"]["aq-worker"]}+{build["source_revision"]}',
            'worker binary revision differs from build manifest')
    versions['aq-git'] = command([str(IMAGE / 'aq-git'), '--version'], env,
                                 'aq-git ' + pins['inputs']['aq-git-source.tar.gz']['version'])
    versions['codex'] = command([str(IMAGE / 'codex'), '--version'], env,
                                'codex-cli ' + pins['inputs']['codex']['version'])
    versions['tmux'] = command([str(IMAGE / 'tmux'), '-V'], env, 'tmux 3.4')
    versions['git'] = command([str(GIT_RUNTIME / 'bin/git'), '--version'], env,
                              'git version ' + git_pin_version(pins))
    versions['git-lfs'] = command([str(GIT_RUNTIME / 'bin/git-lfs'), 'version'], env,
                                  'git-lfs/' + git_lfs_pin_version(pins))
    return versions


def smoke():
    pins = json.loads((METADATA / 'pins.json').read_text())
    check_codex_layout(pins)
    build = json.loads((METADATA / 'build.json').read_text())
    observed = installation()
    require(observed == json.loads((METADATA / 'images.json').read_text()), 'installed bytes changed')
    verify_git_runtime(json.loads((METADATA / 'git-runtime.json').read_text()))
    executables = installed_executables()
    with tempfile.TemporaryDirectory(prefix='aq-smoke-', dir=os.environ['HOME']) as home:
        env = {'PATH': os.environ['PATH'], 'HOME': home, 'CODEX_HOME': home,
               'LANG': 'C.UTF-8', 'TERM': 'xterm-256color'}
        for path in executables:
            check_dependencies(path, env)
        versions = installed_versions(env, build, pins)
        probes = probe_node_git_binaries(pins)
        verify_offline_lfs_clean_filters()
        contract = probe_aq_git_contract(pins)
        evidence = git_capability_evidence(pins, contract, probes)
        require(evidence == json.loads((METADATA / 'git-capabilities.json').read_text()),
                'aq-git source evidence changed since the installation was recorded')
        require(build.get('aq_git') == {key: evidence['aq_git'][key] for key in
                                        ('source_revision', 'source_archive_sha256', 'version')},
                'build manifest names a different aq-git source')
        for subcommand in ('run-native', 'check-native', 'git-features'):
            command([str(IMAGE / 'aq-worker'), subcommand, '--help'], env, '--native-config')
        for subcommand in ('submit', 'status'):
            command([str(IMAGE / 'aq-agent'), 'result', subcommand, '--help'], env, subcommand)
        # Host deliberately has no public version CLI. Check loader/entrypoint and
        # retain its exact source/package version and ELF hash in the manifests.
        command([str(IMAGE / 'aq-session-host')], env, 'helper needs mode and launch directory', code=1)
        command([str(IMAGE / 'codex'), '--help'], env, 'Codex CLI')
        command([str(IMAGE / 'codex-code-mode-host'), '--help'], env, '--listen')
        command([str(IMAGE / 'codex-path/rg'), '--version'], env, 'ripgrep')
        command([str(IMAGE / 'codex-resources/bwrap'), '--version'], env, 'bubblewrap')
        command(['/usr/bin/curl', '--version'], env, 'curl')
        command(['/usr/bin/bwrap', '--version'], env, 'bubblewrap')
        command(['/usr/bin/rg', '--version'], env, 'ripgrep')
        command(['/usr/bin/tini', '--version'], env, 'tini')
        # Start and stop a private tmux server. No provider or runtime admission.
        socket = str(Path(home) / 'tmux.sock')
        try:
            command([str(IMAGE / 'tmux'), '-S', socket, '-f', '/dev/null',
                     'new-session', '-d', '-s', 'smoke', '/bin/sleep', '30'], env)
            check_vs16_width(IMAGE / 'tmux', socket, env)
        finally:
            subprocess.run([str(IMAGE / 'tmux'), '-S', socket, 'kill-server'], env=env,
                           capture_output=True, timeout=5)
    print(json.dumps({'schema_version': 1, 'kind': 'native_runtime_installation_smoke',
                      'source_revision': build['source_revision'], 'versions': versions,
                      'aq_git': evidence['aq_git'],
                      'elf_dependency_checks': len(executables),
                      'authority': 'installation only; runtime, model, sandbox and end-to-end qualifications separate'}))


def check_git_lfs_only():
    pins = json.loads((METADATA / 'pins.json').read_text())
    expected_record = json.loads((METADATA / 'git-runtime.json').read_text())
    verify_git_runtime(expected_record)
    env = node_git_stripped_env(GIT_RUNTIME / 'bin/git', GIT_RUNTIME / 'bin/git-lfs')
    git_elves = [p for p in GIT_RUNTIME.rglob('*') if not p.is_symlink() and p.is_file()
                 and p.open('rb').read(4) == b'\x7fELF']
    for path in git_elves:
        check_dependencies(path, env)
    versions = probe_node_git_binaries(pins)
    fixture = verify_offline_lfs_clean_filters()
    negative = verify_tamper_rejection()
    print(json.dumps({'schema_version': 1, 'kind': 'native_runtime_git_lfs_check',
                      'versions': versions, 'elf_checks': len(git_elves), 'fixture': fixture, 'negative': negative}))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--git-runtime', type=Path, default=GIT_RUNTIME)
    parser.add_argument('--metadata', type=Path, default=METADATA)
    parser.add_argument('--record', action='store_true')
    parser.add_argument('--record-git-runtime', action='store_true')
    parser.add_argument('--check-git-lfs', action='store_true')
    args = parser.parse_args()
    GIT_RUNTIME, METADATA = args.git_runtime, args.metadata
    if args.record:
        check_codex_layout(json.loads((METADATA / 'pins.json').read_text()))
        (METADATA / 'images.json').write_text(json.dumps(installation(), indent=2) + '\n')
        (METADATA / 'git-runtime.json').write_text(json.dumps(git_runtime_installation(), indent=2) + '\n')
        pins = json.loads((METADATA / 'pins.json').read_text())
        evidence = git_capability_evidence(pins, probe_aq_git_contract(pins),
                                           probe_node_git_binaries(pins))
        (METADATA / 'git-capabilities.json').write_text(json.dumps(evidence, indent=2) + '\n')
    elif args.record_git_runtime:
        (METADATA / 'git-runtime.json').write_text(json.dumps(git_runtime_installation(), indent=2) + '\n')
    elif args.check_git_lfs:
        check_git_lfs_only()
    else:
        smoke()
