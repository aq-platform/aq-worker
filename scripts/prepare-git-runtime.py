#!/usr/bin/env python3
"""Prepare only the public, checksum-pinned Git and official Git LFS inputs."""
import hashlib
import json
from pathlib import Path
import shutil
import sys
from urllib.request import urlopen


def prepare(pins, destination):
    destination.mkdir(parents=True, exist_ok=True)
    for name, pin in pins['inputs'].items():
        if not name.startswith(('git-2.', 'git-lfs-')):
            continue
        target = destination / name
        with urlopen(pin['url']) as source, target.open('wb') as output:
            shutil.copyfileobj(source, output)
        with target.open('rb') as source:
            actual = hashlib.file_digest(source, 'sha256').hexdigest()
        if actual != pin['sha256']:
            target.unlink()
            raise ValueError(f'{name}: checksum mismatch')
        print(f'{name}: sha256:{actual}')


if __name__ == '__main__':
    prepare(json.loads(Path(sys.argv[1]).read_text()), Path(sys.argv[2]))
