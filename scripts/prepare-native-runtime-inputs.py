#!/usr/bin/env python3
"""Fetch and verify the standalone native runtime's pinned public inputs."""
import argparse
import json
from pathlib import Path
import runpy
import shutil
import subprocess
import tarfile
import tempfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = ROOT / "packaging/native-runtime"
PACKAGER = runpy.run_path(str(ROOT / "scripts/package-native-runtime.py"))
RESOLVE = runpy.run_path(str(ROOT / "packaging/sandbox/catalog_pins.py"))["resolve"]
CODEX_FILES = ("codex", "codex-code-mode-host", "codex-path/rg", "codex-resources/bwrap")


def download(url, path):
    with urlopen(url) as response, path.open("xb") as output:
        shutil.copyfileobj(response, output)


def verify(path, pin):
    if PACKAGER["digest"](path) != pin["sha256"]:
        raise ValueError(f"input checksum mismatch: {path.name}")
    if "bytes" in pin and path.stat().st_size != pin["bytes"]:
        raise ValueError(f"input size mismatch: {path.name}")


def extract_codex(archive, pins, destination):
    prefix = "package/vendor/x86_64-unknown-linux-musl/"
    files = {prefix + pins[name].get("source_path", f"bin/{name}" if name == "codex" else name): name
             for name in CODEX_FILES}
    seen = set()
    with tarfile.open(archive, "r|gz") as source:
        for member in source:
            name = files.get(member.name)
            if name is None:
                continue
            if name in seen or not member.isfile() or member.size != pins[name]["bytes"]:
                raise ValueError(f"invalid Codex package member: {name}")
            seen.add(name)
            target = destination / name
            target.parent.mkdir(parents=True, exist_ok=True)
            with source.extractfile(member) as payload, target.open("xb") as output:
                shutil.copyfileobj(payload, output)
            verify(target, pins[name])
    if seen != set(CODEX_FILES):
        raise ValueError(f"missing Codex package members: {sorted(set(CODEX_FILES) - seen)}")


def archive_aq_git(git, bare, output, pin):
    # Fetch the exact public commit into an isolated bare object store.
    subprocess.run([git, "init", "--quiet", "--bare", bare], check=True)
    prefix = [git, "--git-dir", bare]
    commit = pin["source_revision"]
    subprocess.run(prefix + ["fetch", "--quiet", "--depth=1", pin["repository"], commit], check=True)
    subprocess.run(prefix + ["archive", "--format=tar.gz", "--output", output, commit], check=True)
    verify(output, pin)
    PACKAGER["aq_git_source"](output, pin)


def prepare(git, destination):
    pins = RESOLVE(json.loads((PACKAGE / "pins.json").read_text()), json.loads(
        (ROOT / "crates/aq-harness-catalog/harness-catalog.json").read_text()))["inputs"]
    if destination.exists():
        raise ValueError("public inputs require a fresh destination")
    with tempfile.TemporaryDirectory(prefix="aq-native-inputs-", dir=destination.parent) as temp:
        scratch = Path(temp)
        inputs = scratch / "inputs"
        inputs.mkdir()
        for name, pin in pins.items():
            if "url" in pin:
                download(pin["url"], inputs / name)
                verify(inputs / name, pin)
        archive_aq_git(git, scratch / "git", inputs / PACKAGER["AQ_GIT_PIN"],
                       pins[PACKAGER["AQ_GIT_PIN"]])
        codex = scratch / "codex.tgz"
        version = pins["codex"]["version"]
        download(f"https://registry.npmjs.org/@openai/codex/-/codex-{version}-linux-x64.tgz", codex)
        extract_codex(codex, pins, inputs)
        inputs.rename(destination)
    print(json.dumps({name: pin["sha256"] for name, pin in sorted(pins.items())}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--git", default="git", help="trusted Git 2.56.0 executable for the source archive")
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    prepare(args.git, args.destination.resolve())


if __name__ == "__main__":
    main()
