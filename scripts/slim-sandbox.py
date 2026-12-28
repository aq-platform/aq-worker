#!/usr/bin/env python3
"""Prepare public slim inputs or validate a composed slim image (no logins)."""
import argparse
import hashlib
import json
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[1]
LIMIT = 150_000_000


def download(pin, destination):
    with urlopen(pin['url']) as source, destination.open('wb') as output:
        shutil.copyfileobj(source, output)
    with destination.open('rb') as stream:
        assert hashlib.file_digest(stream, 'sha256').hexdigest() == pin['sha256'], destination


def prepare(destination):
    pins = json.loads((ROOT / 'packaging/sandbox/pins.json').read_text())
    destination.mkdir(parents=True, exist_ok=True)
    for name in ('git.tar.xz', 'tmux.tar.gz', 'aq-git'):
        download(pins['inputs'][name], destination / name)
    # aqv2 is built by the existing pinned build-aqv2.sh, supplied separately.


def check(image, directory):
    catalog = json.loads((ROOT / 'crates/aq-harness-catalog/harness-catalog.json').read_text())
    install = runpy.run_path(str(ROOT / 'packaging/worker/install-harness.py'))['install']
    def docker(*args):
        return subprocess.check_output(['docker', 'run', '--rm', '--network', 'none', *args], text=True).strip()
    docker('--entrypoint', '/bin/sh', image, '-ec',
           'test ! -e /opt/aq/harnesses; test ! -e /opt/aq/node; '
           'for cli in claude codex opencode agy gemini node npm; do ! command -v "$cli"; done; '
           'test -x /opt/aq/bin/aq-worker; test -x /opt/aq/bin/aq; git --version; tmux -V')
    for harness in catalog['harnesses']:
        name, bundle = harness['name'], harness['bundle']
        executable = 'agy' if name == 'antigravity' else name
        target = directory / name / executable
        pin = dict(archive_sha256=bundle['archive_sha256'],
                   archive_member=bundle['member'], sha256=bundle['binary_sha256'])
        with urlopen(bundle['url']) as source, tempfile.TemporaryFile() as archive:
            shutil.copyfileobj(source, archive)
            archive.seek(0)
            install(pin, archive, target)
        output = docker('--mount', f'type=bind,source={target.parent},target=/opt/aq/harnesses/{name},readonly',
                        '-e', 'HOME=/tmp', '-e', 'DISABLE_AUTOUPDATER=1',
                        '-e', 'OPENCODE_DISABLE_AUTOUPDATE=1', '-e', 'AGY_CLI_DISABLE_AUTO_UPDATE=true',
                        '--entrypoint', f'/opt/aq/harnesses/{name}/{executable}', image, '--version')
        assert harness['cli_version'] in output, (name, output)
        print(f'{name}: bundle --version launch passed: {output}', flush=True)


def size(manifest):
    data = json.loads(manifest.read_text())
    total = sum(layer['size'] for layer in data['layers'])
    assert total <= LIMIT, f'{total} compressed bytes exceeds {LIMIT}'
    print(f'Runtime compressed layers: {total} bytes (limit {LIMIT})')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('mode', choices=('prepare', 'check', 'size'))
    parser.add_argument('path', type=Path)
    parser.add_argument('--image')
    args = parser.parse_args()
    if args.mode == 'prepare':
        prepare(args.path)
    elif args.mode == 'size':
        size(args.path)
    else:
        args.path.mkdir(parents=True, exist_ok=True)
        check(args.image, args.path.resolve())
