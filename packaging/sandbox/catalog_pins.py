#!/usr/bin/env python3
"""Materialize packaging references from the catalog of the same source revision."""
import copy
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[2]


def resolve(pins, catalog):
    result = copy.deepcopy(pins)
    harnesses = {h['name']: h for h in catalog['harnesses']}
    for name, pin in list(result['inputs'].items()):
        if 'catalog_harness' in pin:
            harness = harnesses[pin['catalog_harness']]
            bundle = harness['bundle']
            result['inputs'][name] = dict(version=harness['cli_version'], url=bundle['url'],
                                         archive_sha256=bundle['archive_sha256'],
                                         archive_member=bundle['member'], sha256=bundle['binary_sha256'])
        elif 'version_catalog' in pin:
            pin['version'] = harnesses[pin.pop('version_catalog')]['cli_version']
            if 'catalog_binary' in pin:
                bundle = harnesses[pin.pop('catalog_binary')]['bundle']
                pin['bytes'] = bundle['installed_size_bytes']
                pin['sha256'] = bundle['binary_sha256']
    return result


def main():
    pins = json.loads(Path(sys.argv[1]).read_text())
    catalog = json.loads((ROOT / 'crates/aq-harness-catalog/harness-catalog.json').read_text())
    print(json.dumps(resolve(pins, catalog)))


if __name__ == '__main__':
    main()
