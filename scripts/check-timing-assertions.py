#!/usr/bin/env python3
"""Refuse an upper bound on elapsed time inside an `assert!`.

`assert!(started.elapsed() < limit)` fails when the machine is busy, not when
the code is wrong. A test waits on a condition or uses a paused clock instead.
A wait loop such as `if started.elapsed() < RUN_TIMEOUT` is not an assertion
and passes, and so does `assert!(Instant::now() < deadline)`, which only ends
a wait that never met its condition.

Checks the Rust files Git tracks, except `vendor/`, whose crates are checked
in their own repositories.
"""
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ASSERT = re.compile(r"\b(?:debug_)?assert!\s*\(")
# `let waited = started.elapsed();` makes `waited` an elapsed time too.
BOUND_NAME = re.compile(r"\blet\s+(?:mut\s+)?(\w+)\s*=[^;=]*\.elapsed\(\)\s*;")
CALLS = r"(?:\s*\.\s*\w+\(\))*"


def condition(text, start):
    """The assert's first argument: from `start` to its top-level comma or `)`."""
    depth = 0
    for at in range(start, min(len(text), start + 4000)):
        char = text[at]
        if char in "([{":
            depth += 1
        elif char in ")]}":
            if depth == 0:
                return text[start:at]
            depth -= 1
        elif char == "," and depth == 0:
            return text[start:at]
    return text[start : start + 4000]


def findings(text):
    """Line numbers of asserts that bound an elapsed time from above."""
    names = set(BOUND_NAME.findall(text))
    elapsed = r"(?:\.elapsed\(\)" + "".join(rf"|\b{re.escape(name)}\b" for name in sorted(names)) + ")"
    upper = re.compile(rf"{elapsed}{CALLS}\s*<=?(?![<=])|(?<![-=>])>=?\s*(?:[\w.]*{elapsed})")
    found = []
    for match in ASSERT.finditer(text):
        line_start = text.rfind("\n", 0, match.start()) + 1
        if "//" in text[line_start : match.start()]:
            continue
        if upper.search(condition(text, match.end())):
            found.append(text.count("\n", 0, match.start()) + 1)
    return found


def main():
    files = subprocess.run(
        ["git", "ls-files", "-z", "--", "*.rs", ":!vendor/"],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout.split("\0")
    bad = [
        f"{name}:{line}"
        for name in filter(None, files)
        if (ROOT / name).is_file()
        for line in findings((ROOT / name).read_text(errors="replace"))
    ]
    for place in bad:
        print(f"{place}: assert on an upper bound of elapsed time", file=sys.stderr)
    if bad:
        print(
            "A test must not assert how long something took: wait on a condition "
            "or use a paused clock (tokio::time::pause) and assert_eq! the exact time.",
            file=sys.stderr,
        )
        return 1
    print(f"no elapsed-time upper bound in an assert ({len(files) - 1} Rust files)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
