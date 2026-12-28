"""Run only against an isolated Windows test directory and a disposable sentinel."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def win(path):
    return subprocess.check_output(["wslpath", "-w", path], text=True).strip()


def counts():
    return [p.stat().st_size for p in writers]


root = Path(sys.argv[1]).resolve(strict=True)
sentinel = root / "custody-fixture.exe"
helper = root / "aq-game-job.exe"
for mode in ("pipe", "lease"):
    test = Path(tempfile.mkdtemp(dir=root, prefix="job-"))
    # No process search or termination. Only count our own sentinel writes.
    other = subprocess.Popen(
        [sentinel, "owner"],
        cwd=test,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
    )
    owner = test / "owner.log"
    for _ in range(160):
        if owner.exists() and owner.stat().st_size > 1:
            break
        assert other.poll() is None, "independent canary launch failed"
        time.sleep(0.1)
    assert owner.exists()
    writers = [test / name for name in ("parent.log", "child.log")]
    with subprocess.Popen(
        [helper, win(sentinel), win(test), win(test), "game"],
        cwd=test,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    ) as job:
        assert job.stdout.readline().strip() == b"await-go-2"
        assert not any(p.exists() for p in writers)
        job.stdin.write(b"G")
        job.stdin.flush()
        identity = job.stdout.readline().decode().split()
        assert len(identity) == 3 and all(n.isdecimal() for n in identity)
        job.stdin.write(b"H")
        job.stdin.flush()
        time.sleep(1)
        assert min(counts()) > 1 and owner.stat().st_size > 1
        start = time.monotonic()
        if mode == "pipe":
            job.stdin.close()
        assert job.wait(timeout=12) == 1
        elapsed = time.monotonic() - start
        receipt = job.stdout.read().decode().strip()
        assert receipt == ("empty 72" if mode == "pipe" else "empty 73")
        before = counts()
        tick = owner.stat().st_size
        time.sleep(2)
        assert (
            before == counts() and owner.stat().st_size > tick and other.poll() is None
        )
        print(
            json.dumps(
                dict(
                    test=test.name,
                    mode=mode,
                    identity=identity,
                    stop=receipt,
                    seconds=round(elapsed, 3),
                    stable_bytes=before,
                    independent_writes=owner.stat().st_size - tick,
                    desktop=(test / "engine.log").read_text().strip(),
                )
            ),
            flush=True,
        )
