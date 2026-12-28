#!/usr/bin/env python3
"""Export isolated sandbox image contexts from a committed worker revision."""
import argparse
import runpy
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = 'packaging/sandbox/'
OS_INPUTS = ('git.tar.xz', 'tmux.tar.gz')
# Committed source patches for OS inputs, read from the selected revision.
OS_PATCHES = ('tmux-3.4-vs16-padding.patch',)
SLIM_INPUTS = ('aq-git', 'aqv2')
RUNTIME_INPUTS = ('aq-git', 'aqv2', 'codex', 'claude', 'opencode', 'antigravity', 'gemini.tgz', 'node.tar.xz')


def git(*args):
    return subprocess.check_output(['git', *args], cwd=ROOT)


def content_mtime(path):
    """A file's mtime from its SHA-256 (31 bits, so any signed 32-bit time
    holds it): equal bytes give equal metadata, changed bytes a new mtime.
    Directories and links get 0."""
    if path.is_symlink() or not path.is_file():
        return 0
    return int(digest(path)[:8], 16) & 0x7FFFFFFF


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def checked_copy(source, destination, expected):
    # Refuse symlinks, directories and devices before copying any public input.
    descriptor = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(descriptor, 'rb') as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError(f'not a regular input: {source.name}')
        with destination.open('xb') as output:
            shutil.copyfileobj(stream, output)
    if digest(destination) != expected:
        raise ValueError(f'input checksum mismatch: {source.name}')
    destination.chmod(0o644)


def snapshot_sources(timestamp):
    return (
        'Types: deb\n'
        f'URIs: http://snapshot.debian.org/archive/debian/{timestamp}/\n'
        'Suites: bookworm bookworm-updates\nComponents: main\n'
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg\nCheck-Valid-Until: no\n\n'
        'Types: deb\n'
        f'URIs: http://snapshot.debian.org/archive/debian-security/{timestamp}/\n'
        'Suites: bookworm-security\nComponents: main\n'
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg\nCheck-Valid-Until: no\n'
    )


def require_format(pattern, value, error):
    if not re.fullmatch(pattern, value):
        raise ValueError(error)


def validate_pins(pins, inputs, runtime_inputs=RUNTIME_INPUTS):
    if pins['schema_version'] != 1 or pins['platform'] != 'linux/amd64':
        raise ValueError('unsupported pins schema/platform')
    for field in ('base', 'builder'):
        require_format(r'[a-z0-9./:-]+@sha256:[0-9a-f]{64}', pins[field], f'{field} must be digest-pinned')
    require_format(r'\d{8}T\d{6}Z', pins['debian_snapshot'], 'invalid Debian snapshot timestamp')
    validate_inputs(pins['inputs'], inputs, runtime_inputs)
    validate_patches(pins.get('patches', {}))


def validate_patches(patches):
    if set(patches) != set(OS_PATCHES):
        raise ValueError('unsupported source patch set')
    for name, pin in patches.items():
        require_format(r'[0-9a-f]{64}', pin['sha256'], f'invalid patch SHA-256: {name}')
        require_format(r'packaging/[a-z0-9_./-]+\.patch', pin['path'], f'invalid patch path: {name}')
        if '..' in pin['path'].split('/') or pin['applies_to'] not in OS_INPUTS:
            raise ValueError(f'invalid patch pin: {name}')


def validate_inputs(pins, inputs, runtime_inputs):
    if set(pins) != set(OS_INPUTS + runtime_inputs):
        raise ValueError('unsupported public input set')
    for name, pin in pins.items():
        require_format(r'[0-9a-f]{64}', pin['sha256'], f'invalid input SHA-256: {name}')
        if (inputs / name).is_symlink():
            raise ValueError(f'not a regular input: {name}')


def write_dockerfiles(os_context, runtime, pins, read, runtime_inputs, variant):
    replacements = {'@@BASE@@': pins['base'], '@@BUILDER@@': pins['builder']}
    for kind, context, names in (('os', os_context, OS_INPUTS), ('runtime', runtime, runtime_inputs)):
        suffix = '.slim' if kind == 'runtime' and variant == 'slim' else ''
        definition = read(PACKAGE + 'Dockerfile.' + kind + suffix).decode()
        for token, value in replacements.items():
            definition = definition.replace(token, value)
        (context / 'Dockerfile').write_text(definition)
        (context / 'snapshot.sources').write_text(snapshot_sources(pins['debian_snapshot']))
        sums = [(pins['inputs'][name]['sha256'], name) for name in names]
        if kind == 'os':
            sums += [(pins['patches'][name]['sha256'], name) for name in OS_PATCHES]
        (context / 'SHA256SUMS').write_text(''.join(f'{sha}  {name}\n' for sha, name in sums))


def package(revision, inputs, destination, *, pins=None, variant="default"):
    if variant not in ('default', 'slim'):
        raise ValueError('unsupported runtime variant')
    if destination.exists():
        raise ValueError('destination already exists; use a fresh context directory')
    revision = git('rev-parse', '--verify', revision + '^{commit}').decode().strip()
    read = lambda path: git('show', revision + ':' + path)
    resolver = runpy.run_path(str(ROOT / 'packaging/sandbox/catalog_pins.py'))['resolve']
    catalog = json.loads(read('crates/aq-harness-catalog/harness-catalog.json'))
    committed_pins = resolver(json.loads(read(PACKAGE + 'pins.json')), catalog)
    runtime_inputs = tuple(name for name in RUNTIME_INPUTS
                           if name != 'antigravity' or name in committed_pins['inputs'])
    pins = pins if pins is not None else committed_pins
    if variant == 'slim':
        runtime_inputs = SLIM_INPUTS
        pins = {**pins, 'runtime_variant': 'slim',
                'inputs': {name: pins['inputs'][name] for name in OS_INPUTS + SLIM_INPUTS}}
    validate_pins(pins, inputs, runtime_inputs)
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='.sandbox-', dir=destination.parent) as temporary:
        stage = Path(temporary)
        os_context, runtime = stage / 'os', stage / 'runtime'
        os_context.mkdir()
        runtime.mkdir()
        for name in sorted(pins['inputs']):
            context = os_context if name in OS_INPUTS else runtime
            checked_copy(inputs / name, context / name, pins['inputs'][name]['sha256'])
        for name, pin in pins['patches'].items():
            data = read(pin['path'])
            if hashlib.sha256(data).hexdigest() != pin['sha256']:
                raise ValueError(f'patch checksum mismatch: {name}')
            (os_context / name).write_bytes(data)
            (os_context / name).chmod(0o644)
        write_dockerfiles(os_context, runtime, pins, read, runtime_inputs, variant)
        (runtime / 'pins.json').write_text(json.dumps(pins, sort_keys=True, indent=2) + '\n')
        (runtime / 'bundle_manifest.py').write_bytes(read(PACKAGE + 'bundle_manifest.py'))
        # Git archive exports committed paths only; no worktree traversal or homes.
        # Older revisions retain their published archive layout.
        helpers = []
        if git('ls-tree', '--name-only', revision, '--', PACKAGE + 'template_contract.py'):
            helpers = [PACKAGE + 'environment_recipe.py', PACKAGE + 'template_contract.py']
        # aq-sandbox-archive embeds the native runtime pins (include_str!), so the runner build needs them.
        native_pins = 'packaging/native-runtime/pins.json'
        if git('ls-tree', '--name-only', revision, '--', native_pins):
            helpers.append(native_pins)
        with (runtime / 'worker-source.tar').open('xb') as output:
            subprocess.run(['git', 'archive', '--format=tar', revision, 'Cargo.toml', 'Cargo.lock', 'crates', 'vendor',
                            PACKAGE + 'template_tool.py', PACKAGE + 'credential_scan.py',
                            PACKAGE + 'boat_materialize.py', 'protocol/aq-admission', *helpers],
                           cwd=ROOT, stdout=output, check=True)
        archive_digest = digest(runtime / 'worker-source.tar')
        source = {
            'revision': revision,
            'archive_sha256': archive_digest,
            'runner_version': tomllib.loads(read('crates/aq-worker/Cargo.toml').decode())['package']['version'],
            'session_host_version': tomllib.loads(read('crates/aq-session-host/Cargo.toml').decode())['package']['version'],
        }
        (runtime / 'source.json').write_text(json.dumps(source, sort_keys=True, indent=2) + '\n')
        (runtime / 'worker-source.sha256').write_text(archive_digest + '  worker-source.tar\n')
        # Stable metadata avoids spurious COPY invalidation across fresh contexts,
        # and a content-derived mtime makes every content change invalidate:
        # BuildKit's context sync compares size and mtime, so with one fixed
        # mtime a changed file of the same size (worker-source.sha256) was
        # reused from the previous build (spec 0006 phase 6 proof).
        for path in stage.rglob('*'):
            os.utime(path, (content_mtime(path),) * 2, follow_symlinks=False)
        # os.rename is atomic within the destination's filesystem.
        os.rename(stage, destination)
    return source


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--variant', choices=('default', 'slim'), default='default')
    parser.add_argument('--revision', default='HEAD')
    parser.add_argument('--inputs', required=True, type=Path)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    print(json.dumps(package(args.revision, args.inputs, args.output, variant=args.variant), sort_keys=True))
