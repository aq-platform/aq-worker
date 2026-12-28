#!/usr/bin/env python3
"""Report stable harness releases and pasteable pins. Only --write edits the catalog."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import tarfile
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
CATALOG = ROOT / 'crates/aq-harness-catalog/harness-catalog.json'


def fetch(url):
    request = urllib.request.Request(url, headers={'User-Agent': 'aq-harness-release-check'})
    return urllib.request.urlopen(request)


def latest(feed, listing):
    candidates = []
    if feed['kind'] == 'github':
        for release in listing:
            version = release['tag_name'].removeprefix(feed['tag_prefix'])
            if release.get('draft') or release.get('prerelease'):
                continue
            asset = next((a for a in release.get('assets', []) if a['name'] == feed['asset']), None)
            if asset and re.fullmatch(r'\d+\.\d+\.\d+', version):
                candidates.append((version, asset['browser_download_url']))
    elif feed['kind'] == 'npm':
        # npm's latest dist-tag is the publisher's stable channel.
        version = listing['dist-tags']['latest']
        if re.fullmatch(r'\d+\.\d+\.\d+', version):
            candidates.append((version, listing['versions'][version]['dist']['tarball']))
    else:
        raise ValueError('unknown release feed kind')
    if not candidates:
        raise ValueError('release feed has no stable platform asset')
    return max(candidates, key=lambda item: tuple(map(int, item[0].split('.'))))


def pins(url, member, opener=fetch):
    # Downloads and extraction scratch stay outside the checkout; never execute vendor bytes.
    with tempfile.TemporaryFile() as archive:
        archive_hash = hashlib.sha256()
        with opener(url) as response:
            while chunk := response.read(1024 * 1024):
                archive_hash.update(chunk)
                archive.write(chunk)
        archive.seek(0)
        binary_hash, size = hashlib.sha256(), 0
        with tarfile.open(fileobj=archive, mode='r:*') as tar:
            entry = tar.getmember(member)
            if not entry.isfile():
                raise ValueError('binary member must be a regular file')
            with tar.extractfile(entry) as binary:
                while chunk := binary.read(1024 * 1024):
                    binary_hash.update(chunk)
                    size += len(chunk)
        return dict(url=url, archive_sha256=archive_hash.hexdigest(),
                    binary_sha256=binary_hash.hexdigest(), installed_size_bytes=size)


def check(catalog, listings=None, opener=fetch):
    updates = []
    for harness in catalog['harnesses']:
        feed = harness.get('release_feed')
        if not feed:
            print(f"{harness['name']}: pinned={harness['cli_version']} latest=unavailable (no public release feed configured)")
            continue
        if listings is None:
            with opener(feed['url']) as response:
                listing = json.load(response)
        else:
            listing = listings[harness['name']]
        version, url = latest(feed, listing)
        print(f"{harness['name']}: pinned={harness['cli_version']} latest={version}")
        if version != harness['cli_version']:
            update = pins(url, harness['bundle']['member'], opener)
            print(json.dumps(dict(cli_version=version, bundle=update), indent=2))
            updates.append((harness, version, update))
    return updates


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--catalog', type=Path, default=CATALOG)
    parser.add_argument('--recorded-listing', type=Path, help='offline listing map keyed by harness')
    parser.add_argument('--write', action='store_true', help='explicitly update catalog version and bundle pins')
    args = parser.parse_args()
    catalog = json.loads(args.catalog.read_text())
    listings = json.loads(args.recorded_listing.read_text()) if args.recorded_listing else None
    updates = check(catalog, listings)
    if args.write:
        for harness, version, update in updates:
            harness['cli_version'] = version
            harness['bundle'].update(update)
        args.catalog.write_text(json.dumps(catalog, indent=2) + '\n')


if __name__ == '__main__':
    main()
