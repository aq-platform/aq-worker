#!/usr/bin/python3
"""Deterministic Claude-shaped test program for a disposable Docker template."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

EXECUTABLE = "qualification-agent"
CHANNEL = "unix:/aq/channel/aq.sock"
ROUTE = "/v1/agent/workspace/commits"
TEST = (
    b'#!/bin/sh\nactual=$(cat value.txt)\n'
    b'test "$actual" = green || { echo "expected green, got $actual" >&2; exit 1; }\n'
)
RED_MESSAGE = "Qualification: add failing test"
GREEN_MESSAGE = "Qualification: make test pass"
RETRY_MESSAGE = "Qualification: unchanged retry"


def post_commit(socket, message):
    reply = subprocess.run(
        ["curl", "--disable", "--silent", "--show-error", "--max-time", "60",
         "--noproxy", "*", "--request", "POST",
         "--unix-socket", socket, "--header", "Content-Type: application/json",
         "--data-binary", json.dumps({"message": message}), "--write-out", "\n%{http_code}",
         "http://aq" + ROUTE],
        check=True, capture_output=True,
    )
    body, status = reply.stdout.rsplit(b"\n", 1)
    return int(status), body


def record(socket, message):
    status, body = post_commit(socket, message)
    if not 200 <= status < 300:
        raise ValueError("checkpoint response was not successful")
    commit = json.loads(body)["commit"]
    if isinstance(commit, dict) and commit.get("algorithm") == "sha1":
        commit = commit["hex"]
    if not isinstance(commit, str) or not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("checkpoint response did not identify a SHA-1 commit")
    return status, commit


def check_guard_refused(socket):
    status, _ = post_commit(socket, "   ")
    if status != 403:
        raise RuntimeError(f"expected content guard refusal (403), got {status}")
    return status


def run(socket, work=Path(".")):
    run_id = (work / "qualification-id").read_text().strip()
    with (work / "check.sh").open("xb") as check:
        check.write(TEST)
    if subprocess.run(["/bin/sh", "check.sh"], cwd=work).returncode != 1:
        raise RuntimeError("expected failing test")
    red_status, red = record(socket, RED_MESSAGE)
    guard_status = check_guard_refused(socket)
    (work / "value.txt").write_text("green\n")
    subprocess.run(["/bin/sh", "check.sh"], cwd=work, check=True)
    green_status, green = record(socket, GREEN_MESSAGE)
    if red == green:
        raise RuntimeError("checkpoint commits must differ")
    retry_status, retry = record(socket, RETRY_MESSAGE)
    if retry != green:
        raise RuntimeError("unchanged retry must return the same commit")
    # This edit happens after the live recordings. Ordinary stopped capture must retain it.
    (work / "capture.txt").write_text(run_id + "\n")
    return (f"Outcome: done\nChanges: check.sh, value.txt, capture.txt\n"
            f"Qualification {run_id} red={red_status}/{red}/1 green={green_status}/{green}/0 "
            f"retry={retry_status}/{retry} guard={guard_status}")


def main():
    if sys.argv[1:] == ["--version"]:
        print("2.1.318 (deterministic AQ qualification fixture)")
        return
    if Path.cwd() != Path("/aq/work") or os.environ.get("AQ_CHANNEL") != CHANNEL:
        raise RuntimeError("expected the attempt-scoped sandbox channel")
    conclusion = run(CHANNEL.removeprefix("unix:"))
    settings = json.loads((Path.home() / "settings.json").read_text())
    hook = settings["hooks"]["Stop"][0]["hooks"][0]["command"]
    subprocess.run(
        ["/bin/bash", "-c", hook], check=True, text=True,
        input=json.dumps({"hook_event_name": "Stop", "last_assistant_message": conclusion}),
    )
    # As with the interactive harness, the worker stops the container after seeing the hook.
    while True:
        time.sleep(10)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError):
        sys.exit("managed checkpoint qualification agent failed")
