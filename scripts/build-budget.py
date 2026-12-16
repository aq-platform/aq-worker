#!/usr/bin/env python3
"""Check the integration test binary budget in build-budget.toml.

Each integration test target links the library and its dependencies.
CI compares the number of test targets against the base and verifies that
Cargo discovers every integration test entry point.

    python3 scripts/build-budget.py                  # check against origin/main (CI lint job)
    python3 scripts/build-budget.py --base REF       # check against another ref
    python3 scripts/build-budget.py --base-dir /aq/main  # verified sandbox base checkout
    python3 scripts/build-budget.py --ceilings-only  # static ceilings, no ratchet comparison
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BUDGET = ROOT / "build-budget.toml"


def metadata(root=ROOT):
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline"],
        cwd=root, check=True, capture_output=True, text=True,
    ).stdout
    return json.loads(out)


def test_targets(package):
    return [t for t in package["targets"] if "test" in t["kind"]]


def unbuilt_test_files(packages, root):
    unbuilt = []
    for package in packages:
        tests = Path(package["manifest_path"]).parent / "tests"
        targets = {Path(t["src_path"]).resolve() for t in test_targets(package)}
        for path in sorted([*tests.glob("*.rs"), *tests.glob("*/main.rs")]):
            if path.resolve() not in targets:
                unbuilt.append(str(path.relative_to(root)))
    return unbuilt


def measure(root=ROOT):
    meta = metadata(root)
    members = set(meta["workspace_members"])
    packages = [p for p in meta["packages"] if p["id"] in members]
    test_binaries = sum(len(test_targets(p)) for p in packages)
    unbuilt = unbuilt_test_files(packages, root)
    return test_binaries, unbuilt


def checkout_state(root):
    """Use identical measurements and budget policy for either baseline source."""
    test_binaries, _ = measure(root)
    budget = tomllib.loads((root / BUDGET.name).read_text())
    return test_binaries, budget


def base_state(ref):
    """Return the Git baseline's state and its resolved commit identity."""
    resolved = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"],
        cwd=ROOT, capture_output=True, text=True,
    )
    if resolved.returncode != 0:
        raise ValueError(f"cannot resolve Git baseline {ref!r}")
    commit = resolved.stdout.strip()
    with tempfile.TemporaryDirectory(prefix="build-budget-base-") as tmp:
        tree = Path(tmp) / "base"
        subprocess.run(["git", "worktree", "add", "--detach", "--quiet", str(tree), commit],
                       cwd=ROOT, check=True, capture_output=True)
        try:
            state = checkout_state(tree)
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", str(tree)],
                           cwd=ROOT, capture_output=True)
    return state, f"Git {ref} ({commit})"


def comparison_base(args):
    if args.ceilings_only:
        return None, "static ceilings only (no baseline or ratchet comparison)"
    name = f"checkout {args.base_dir.resolve()}" if args.base_dir is not None else f"Git {args.base}"
    try:
        if args.base_dir is not None:
            return checkout_state(args.base_dir.resolve()), name
        return base_state(args.base)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        detail = error.stderr if isinstance(error, subprocess.CalledProcessError) else str(error)
        if isinstance(detail, bytes):
            detail = detail.decode(errors="replace")
        raise ValueError(
            f"cannot read baseline {name}: {detail or error}. "
            "Fetch the base ref (git fetch origin main), use --base REF, or use "
            "--base-dir /aq/main with the verified read-only checkout supplied by AQ. "
            "For a deliberately limited static check, select --ceilings-only."
        ) from error


def allowed(base_count, ceiling, base_ceiling):
    """The most this tree may have: the base's count, or a ceiling this tree raised."""
    if base_count is None:
        return ceiling
    if base_ceiling is not None and ceiling > base_ceiling:
        return max(base_count, ceiling)
    return base_count


def check_test_binaries(test_binaries, test_budget, base, errors):
    base_tests, base_budget = base or (None, {})
    test_limit = allowed(base_tests, test_budget, base_budget.get("test_binaries", {}).get("max"))
    print(f"build-budget: integration test binaries {test_binaries} (limit {test_limit}, ceiling {test_budget})")
    if test_binaries > test_limit:
        errors.append(
            f"{test_binaries} integration test binaries, more than {test_limit}. "
            "Add new tests to an existing test binary instead of a new test target.")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    baseline = parser.add_mutually_exclusive_group()
    baseline.add_argument("--base", default="origin/main", help="ref to compare with (default origin/main)")
    baseline.add_argument("--base-dir", type=Path, help="verified base checkout to measure directly (no Git required)")
    baseline.add_argument("--ceilings-only", action="store_true", help="check static ceilings only; omit baseline ratchets")
    if "--update" in sys.argv[1:]:
        print("build-budget: --update is gone: the check compares with origin/main, so a lower count "
              "needs no edit of build-budget.toml. Run the script without arguments.", file=sys.stderr)
        return 2
    args = parser.parse_args()

    try:
        base, base_name = comparison_base(args)
    except ValueError as error:
        print(f"build-budget: error: {error}", file=sys.stderr)
        return 1
    print("build-budget: scope: " + (base_name if base is None else f"full comparison with {base_name}"))

    budget = tomllib.loads(BUDGET.read_text())
    test_budget = budget["test_binaries"]["max"]
    test_binaries, unbuilt = measure()

    errors = []
    check_test_binaries(test_binaries, test_budget, base, errors)

    for path in unbuilt:
        errors.append(
            f"{path} is not a test target, so it is never built or run (the crate sets "
            "autotests = false). Make it a module of an existing tests/<group>/main.rs.")

    for error in errors:
        print(f"::error::build-budget: {error}" if os.environ.get("GITHUB_ACTIONS")
              else f"build-budget: error: {error}", file=sys.stderr)
    if errors:
        return 1
    print(f"build-budget: OK ({'ceilings only' if base is None else 'full comparison'}; {base_name})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
