#!/usr/bin/env python3
"""Restore a node bundle using this checkout's pinned, verified installer."""
import argparse
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import shutil
import tempfile
from urllib.request import urlopen


def launcher(name):
    settings = {
        'antigravity': 'export AGY_CLI_DISABLE_AUTO_UPDATE=true\n',
        'claude': 'export DISABLE_AUTOUPDATER=1\n',
        'opencode': 'export OPENCODE_DISABLE_AUTOUPDATE=1\n',
        'codex': '',
    }
    flags = ' -c check_for_update_on_startup=false' if name == 'codex' else ''
    return (f'#!/bin/sh\n{settings[name]}'
            'launcher=$(/usr/bin/readlink -f -- "$0") || exit 1\n'
            f'exec "$launcher.payload"{flags} "$@"\n')


def remove_bundle(path):
    if path.exists():
        for directory, _, _ in os.walk(path):
            Path(directory).chmod(0o700)
        shutil.rmtree(path)


def restore(root, harness, archive):
    """Verify before replacing; refuse replacement while attempts hold the bundle."""
    spec = importlib.util.spec_from_file_location('installer', Path(__file__).with_name('install-harness.py'))
    installer = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(installer)
    name, version, bundle = harness['name'], harness['cli_version'], harness['bundle']
    executable = 'agy' if name == 'antigravity' else name
    script = launcher(name)
    root.mkdir(parents=True, exist_ok=True)
    target = root / f'{name}-{version}'
    with tempfile.TemporaryDirectory(dir=root, prefix='.restore-') as temporary:
        stage = Path(temporary) / 'bundle'
        binary = stage / 'bin' / f'{executable}.payload'
        installer.install({
            'archive_sha256': bundle['archive_sha256'],
            'archive_member': bundle['member'], 'sha256': bundle['binary_sha256'],
        }, archive, binary)
        (binary.parent / executable).write_text(script)
        (binary.parent / executable).chmod(0o555)
        binary.chmod(0o555)
        (stage / 'bundle.json').write_text(json.dumps({
            'name': name, 'version': version,
            'archive_sha256': bundle['archive_sha256'],
            'binary_sha256': bundle['binary_sha256'], 'executable': executable,
        }, indent=2))
        with (root / '.lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            holds = [root / '.holds' / target.name, target / 'holds']
            if any(path.exists() and any(path.iterdir()) for path in holds):
                raise ValueError(f'{name} {version} is held by an attempt; drain attempts first')
            retired = Path(temporary) / 'retired'
            if target.exists():
                target.chmod(0o700)
                target.rename(retired)
            try:
                stage.rename(target)
            except OSError:
                if retired.exists():
                    retired.rename(target)
                raise
            for path in target.rglob('*'):
                path.chmod(path.stat().st_mode & ~0o222)
            target.chmod(target.stat().st_mode & ~0o222)
            remove_bundle(retired)
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--state-root', type=Path, required=True)
    parser.add_argument('harness', choices=['antigravity', 'claude', 'codex', 'opencode'])
    args = parser.parse_args()
    catalog = Path(__file__).resolve().parents[2] / 'crates/aq-harness-catalog/harness-catalog.json'
    harness = next(h for h in json.loads(catalog.read_text())['harnesses'] if h['name'] == args.harness)
    with urlopen(harness['bundle']['url']) as response, tempfile.TemporaryFile() as archive:
        shutil.copyfileobj(response, archive)
        archive.seek(0)
        print(restore(args.state_root / 'harnesses', harness, archive))


if __name__ == '__main__':
    main()
