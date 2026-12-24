#!/usr/bin/env python3
"""Build/check the deterministic, pinned native contract source publication."""
import argparse
import gzip
import hashlib
import io
import json
from pathlib import Path
import tarfile

ROOT = Path(__file__).resolve().parents[1]
RELEASE = ROOT / "protocol/releases"
VERSION = "0.3.10"
PUBLICATIONS = [
    ("aq-admission", VERSION, ROOT / "protocol/aq-admission"),
    ("aq-harness-catalog", "0.1.5", ROOT / "crates/aq-harness-catalog"),
]


def publication(package, version, source):
    name = f"{package}-{version}"
    payload = io.BytesIO()
    hashes = {}
    with tarfile.open(fileobj=payload, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        for path in sorted(source.rglob("*")):
            if not path.is_file():
                continue
            relative = path.relative_to(source).as_posix()
            if relative.startswith("target/") or relative == "Cargo.lock":
                continue
            content = path.read_bytes()
            hashes[relative] = hashlib.sha256(content).hexdigest()
            entry = tarfile.TarInfo(f"{name}/{relative}")
            entry.size = len(content)
            entry.mode = 0o644
            entry.mtime = 0
            archive.addfile(entry, io.BytesIO(content))
    compressed = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=compressed, mtime=0) as stream:
        stream.write(payload.getvalue())
    packed = compressed.getvalue()
    manifest = {
        "package": package, "version": version,
        "owner": "aq-worker", "source_path": source.relative_to(ROOT).as_posix(),
        "archive": f"{name}.tar.gz", "sha256": hashlib.sha256(packed).hexdigest(),
        "files": hashes,
    }
    return packed, (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if not args.check:
        RELEASE.mkdir(exist_ok=True)
    for package, version, source in PUBLICATIONS:
        name = f"{package}-{version}"
        packed, manifest = publication(package, version, source)
        artifacts = {f"{name}.tar.gz": packed, f"{name}.json": manifest}
        for filename, expected in artifacts.items():
            path = RELEASE / filename
            if args.check:
                if path.read_bytes() != expected:
                    raise SystemExit(f"publication drift: {filename}")
            else:
                path.write_bytes(expected)
        description = json.loads(manifest)
        print(f"{name}: sha256={description['sha256']}, {len(description['files'])} files")


if __name__ == "__main__":
    main()
