#!/usr/bin/env python3
"""Create a new, credential-free Docker context from a committed worker tree."""
import argparse
import runpy
import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = Path('packaging/native-runtime')


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def copy_regular(source, destination):
    # Copy through an opened regular file, then verify the exact copied bytes.
    with source.open('rb') as stream:
        if source.is_symlink() or not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError(f'not a regular input: {source.name}')
        with destination.open('xb') as output:
            shutil.copyfileobj(stream, output)


def checked_copy(source, destination, pin):
    copy_regular(source, destination)
    if digest(destination) != pin['sha256']:
        raise ValueError(f'input checksum mismatch: {source.name}')
    if 'bytes' in pin and destination.stat().st_size != pin['bytes']:
        raise ValueError(f'input size mismatch: {source.name}')


AQ_GIT_PIN = 'aq-git-source.tar.gz'


def aq_git_source(archive, pin):
    """Bind the pinned aq-git archive to its source commit (git archive's pax comment)."""
    with tarfile.open(archive) as source:
        commit = source.pax_headers.get('comment')
    if commit != pin['source_revision']:
        raise ValueError(f'aq-git source archive is commit {commit!r}, not pinned {pin["source_revision"]!r}')
    return {'source_revision': pin['source_revision'], 'source_archive_sha256': pin['sha256'],
            'version': pin['version']}


def patch_paths(revision):
    """Committed patch files the revision's pins.json names (none before patches were pinned)."""
    pins = json.loads(subprocess.check_output(['git', 'show', f'{revision}:{PACKAGE}/pins.json'], cwd=ROOT))
    return [pin['path'] for pin in pins.get('patches', {}).values()]


def package(revision, inputs, destination):
    revision = subprocess.check_output(
        ['git', 'rev-parse', '--verify', revision + '^{commit}'], cwd=ROOT, text=True).strip()
    if destination.exists():
        raise ValueError('destination already exists; use a fresh context directory')
    destination.parent.mkdir(parents=True, exist_ok=True)
    # Never walk the worktree, operator home, .aq, .git, or a credential directory.
    with tempfile.TemporaryDirectory(prefix='aq-runtime-') as temporary:
        context = Path(temporary)
        archive = context / 'worker-source.tar'
        helpers = []
        contract = 'packaging/sandbox/template_contract.py'
        if subprocess.check_output(['git', 'ls-tree', '--name-only', revision, '--', contract], cwd=ROOT):
            helpers = [contract, 'packaging/sandbox/boat_materialize.py', 'packaging/sandbox/environment_recipe.py']
        subprocess.run(['git', 'archive', '--format=tar', '--output', str(archive), revision,
                        'Cargo.toml', 'Cargo.lock', 'crates', 'vendor', 'protocol/aq-admission',
                        'packaging/sandbox/template_tool.py', 'packaging/sandbox/credential_scan.py',
                        str(PACKAGE), 'packaging/sandbox/catalog_pins.py', *patch_paths(revision), *helpers],
                       cwd=ROOT, check=True)
        with tarfile.open(archive) as source:
            source.extractall(context / 'source', filter='data')
        source = context / 'source'
        packaging = source / PACKAGE
        resolver = runpy.run_path(str(source / 'packaging/sandbox/catalog_pins.py'))['resolve']
        catalog = json.loads((source / 'crates/aq-harness-catalog/harness-catalog.json').read_text())
        pins = resolver(json.loads((packaging / 'pins.json').read_text()), catalog)
        for name, pin in pins['inputs'].items():
            (context / name).parent.mkdir(parents=True, exist_ok=True)
            checked_copy(inputs / name, context / name, pin)
        for name in ('Dockerfile', 'smoke.py'):
            shutil.copyfile(packaging / name, context / name)
        (context / 'pins.json').write_text(json.dumps(pins, indent=2) + '\n')
        # Source patches are committed files, pinned by digest like the public inputs.
        for name, pin in pins.get('patches', {}).items():
            checked_copy(source / pin['path'], context / name, pin)
        versions = {}
        for binary, crate in [('aq-worker', 'aq-worker'), ('aq-agent', 'aq-agent-client'),
                              ('aq-session-host', 'aq-session-host')]:
            versions[binary] = tomllib.loads((source / 'crates' / crate / 'Cargo.toml').read_text())['package']['version']
        metadata = {'schema_version': 1, 'source_revision': revision,
                    'worker_archive_sha256': digest(archive), 'versions': versions}
        if AQ_GIT_PIN in pins['inputs']:
            # The worker manifest names the verified aq-git source the image compiles.
            metadata['aq_git'] = aq_git_source(context / AQ_GIT_PIN, pins['inputs'][AQ_GIT_PIN])
        (context / 'build.json').write_text(json.dumps(metadata, indent=2) + '\n')
        checks = [f'{digest(context / name)}  {name}\n' for name in
                  ['worker-source.tar', 'build.json', 'pins.json', 'smoke.py', *pins['inputs'],
                   *pins.get('patches', {})]]
        (context / 'SHA256SUMS').write_text(''.join(checks))
        # The extracted copy is only used for metadata; send the archive alone.
        shutil.rmtree(source)
        shutil.copytree(context, destination)
    return metadata


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--revision', default='HEAD', help='committed worker revision (default HEAD)')
    parser.add_argument('--inputs', required=True, type=Path, help='directory of pinned public inputs, including Codex companions')
    parser.add_argument('--output', required=True, type=Path, help='new Docker context directory')
    args = parser.parse_args()
    print(json.dumps(package(args.revision, args.inputs, args.output), indent=2))


if __name__ == '__main__':
    main()
