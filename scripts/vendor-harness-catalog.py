#!/usr/bin/env python3
"""Produce a complete aq-server vendor directory from this checkout's catalog."""
import argparse
import importlib.util
import json
from pathlib import Path
import tarfile
import io
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def vendor(destination):
    source = ROOT / 'crates/aq-harness-catalog'
    version = tomllib.loads((source / 'Cargo.toml').read_text())['package']['version']
    spec = importlib.util.spec_from_file_location('publication', ROOT / 'scripts/package-admission.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    packed, manifest = module.publication('aq-harness-catalog', version, source)
    destination.mkdir(parents=True, exist_ok=False)
    with tarfile.open(fileobj=io.BytesIO(packed), mode='r:gz') as archive:
        for member in archive.getmembers():
            relative = Path(member.name).relative_to(f'aq-harness-catalog-{version}')
            target = destination / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(archive.extractfile(member).read())
    print(f"{destination}: sha256={json.loads(manifest)['sha256']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', required=True, type=Path, help='fresh vendor directory, e.g. /tmp/aq-server-vendor/aq-harness-catalog-<version>')
    vendor(parser.parse_args().output)


if __name__ == '__main__':
    main()
