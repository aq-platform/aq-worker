#!/usr/bin/env python3
"""Install a native executable after verifying its archive and member digests."""
import hashlib
import json
from pathlib import Path
import shutil
import sys
import tarfile
import tempfile
from urllib.request import urlopen


def install(pin, archive, destination):
    if hashlib.file_digest(archive, 'sha256').hexdigest() != pin['archive_sha256']:
        raise ValueError('harness archive checksum mismatch')
    archive.seek(0)
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(fileobj=archive, mode='r:gz') as package, tempfile.TemporaryDirectory(
            dir=destination.parent) as stage:
        member = package.getmember(pin['archive_member'])
        if not member.isfile():
            raise ValueError('harness archive member must be a regular file')
        executable = Path(stage) / 'executable'
        with package.extractfile(member) as source, executable.open('w+b') as output:
            shutil.copyfileobj(source, output)
            output.seek(0)
            if hashlib.file_digest(output, 'sha256').hexdigest() != pin['sha256']:
                raise ValueError('harness executable checksum mismatch')
        executable.chmod(0o755)
        executable.replace(destination)


if __name__ == '__main__':
    pins, name, destination = sys.argv[1:]
    pin = json.loads(Path(pins).read_text())['inputs'][name]
    with urlopen(pin['url']) as response, tempfile.TemporaryFile() as archive:
        shutil.copyfileobj(response, archive)
        archive.seek(0)
        install(pin, archive, Path(destination))
