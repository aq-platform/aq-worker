#!/usr/bin/env python3
"""Install the native OpenCode executable, verifying both pinned digests."""
import hashlib
import io
import json
from pathlib import Path
import sys
import tarfile
from urllib.request import urlopen


def install(pin, archive, destination):
    if hashlib.sha256(archive).hexdigest() != pin['archive_sha256']:
        raise ValueError('OpenCode archive checksum mismatch')
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as package:
        executable = package.extractfile(pin['archive_member']).read()
    if hashlib.sha256(executable).hexdigest() != pin['sha256']:
        raise ValueError('OpenCode executable checksum mismatch')
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_bytes(executable)
    destination.chmod(0o755)


if __name__ == '__main__':
    pin = json.loads(Path(sys.argv[1]).read_text())['inputs']['opencode']
    with urlopen(pin['url']) as response:
        install(pin, response.read(), Path(sys.argv[2]))
