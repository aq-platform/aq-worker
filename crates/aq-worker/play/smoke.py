"""Isolated graphical smoke. Use private Xvfb or PLAY_WINDOWS_CONFIG with Godot 4 and aq-worker."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

here = Path(__file__).resolve().parent
worker = Path(sys.argv[1]).resolve()
windows = os.environ.get("PLAY_WINDOWS_CONFIG")
assert windows or (
    os.environ["DISPLAY"] != ":0"
    and os.environ["AQ_PRIVATE_XVFB"] == os.environ["DISPLAY"]
)
tmp = Path(tempfile.mkdtemp(prefix="play-smoke-"))
os.environ.update(
    HOME=str(tmp),
    XDG_DATA_HOME=str(tmp / "data"),
    XDG_CACHE_HOME=str(tmp / "cache"),
    XDG_CONFIG_HOME=str(tmp / "config"),
)
channel = tmp / "channel"
channel.mkdir(mode=0o711)
sock = channel / "play.sock"
image = os.environ.get("PLAY_CONTAINER")
container = None
src = tmp / "workspace"
replay = os.environ.get("PLAY_GATE_REPLAY")
if replay:
    from broker import digest, canonical, source

    src.mkdir()
    for name in ("gate.gd", "gate.tscn", "project.godot"):
        shutil.copyfile(Path(replay) / name, src / name)
    assert digest(canonical(source(src))) == os.environ["PLAY_GATE_SNAPSHOT"]
else:
    shutil.copytree(here / "fixture", src)
shutil.copy(here / "probe.gd", tmp)
cfg = dict(
    stage=str(tmp),
    workspace=str(src),
    godot=shutil.which("godot"),
    socket=str(sock),
    expires_ms=time.time() * 1000 + 240000,
    steps=[
        {"op": "input", "action": "ui_accept"},
        {"op": "input", "action": "ui_right"},
        {"op": "assert", "key": "crossed", "equals": True},
        {"op": "events"},
        {"op": "shot"},
    ],
)
if windows:
    # Explicit, supervised qualification only. Never load a service config or copy its credentials.
    approved = json.loads(Path(windows).read_text())
    for key in (
        "stage",
        "helper",
        "helper_sha256",
        "godot",
        "godot_sha256",
        "godot_version",
    ):
        cfg[key] = approved[key]
    cfg["owner_pid"] = os.getpid()
(tmp / "play.json").write_text(json.dumps(cfg))
print("scratch", tmp, flush=True)
broker = subprocess.Popen(
    [sys.executable, "-I", here / "broker.py", tmp]
    + ([] if windows else ["--fixture"]),
    env=(
        dict(
            PATH="/usr/bin:/bin",
            LANG="C.UTF-8",
            **{
                k: os.environ[k]
                for k in ("WSL_INTEROP", "WSL_DISTRO_NAME")
                if k in os.environ
            },
        )
        if windows
        else None
    ),
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
)


def inside(*cmd):
    return subprocess.check_output(["docker", "exec", container, *cmd], timeout=30)


def read(path):
    return inside("cat", path) if container else Path(path).read_bytes()


def play(op, params=None, ok=True):
    before = time.monotonic()
    r = subprocess.run(
        (
            ["docker", "exec", container, "/opt/aq/bin/aq-worker", "play"]
            if container
            else [worker, "play", "--socket", sock]
        )
        + [op, json.dumps(params or {})],
        cwd=src,
        capture_output=True,
        text=True,
        timeout=90,
    )
    print(
        op,
        round(time.monotonic() - before, 3),
        r.stdout[:600],
        r.stderr[:900],
        flush=True,
    )
    assert (r.returncode == 0) == ok
    return json.loads(r.stdout) if r.stdout else {}


try:
    assert broker.stdout.readline() == b"ready\n"
    if image:
        container = subprocess.check_output(
            [
                "docker",
                "run",
                "--rm",
                "-d",
                "--pull=never",
                "--network=none",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user",
                "65534:65534",
                "--tmpfs",
                "/aq/work:rw,mode=1777",
                "-w",
                "/aq/work",
                "-v",
                f"{worker}:/opt/aq/bin/aq-worker:ro",
                "-v",
                f"{channel}:/aq/channel:ro",
                "-v",
                f"{src}:/in:ro",
                "--entrypoint",
                "/bin/sleep",
                image,
                "220",
            ],
            text=True,
            timeout=30,
        ).strip()
        inside("cp", "-r", "/in/.", "/aq/work/")
    play("status")
    if replay:
        result = play("try")
        assert result["snapshot"] == os.environ["PLAY_GATE_SNAPSHOT"]
        assert result["steps"][3][1]["events"][-1]["type"] == "crossed"
        assert read(result["media"][0]["path"]).startswith(b"\x89PNG")
        play("stop")
        broker.stdin.write(b"drain\n")
        broker.stdin.flush()
        assert broker.stdout.readline() == b"drained\n"
        broker.stdin.write(b"validate\n")
        broker.stdin.flush()
        assert broker.wait(timeout=95) == 0 and not (tmp / "active").exists()
        proof = json.loads((tmp / "validated.json").read_text())
        assert proof["snapshot"] == result["snapshot"] and proof["report"]["ok"]
        print("PASS fresh checkout", result["snapshot"], tmp)
        sys.exit(0)
    bad = play("try", ok=False)
    assert (
        not bad["ok"]
        and bad["steps"][3][1]["events"][-1]["type"] == "collision_blocked"
    )
    if os.environ.get("PLAY_CANCEL"):
        assert (tmp / "active").exists()
        (tmp / "cancel").write_text("stop")
        broker.wait(timeout=15)
        assert (
            not (tmp / "active").exists()
            and not sock.exists()
            and not (tmp / "validated.json").exists()
        )
        assert json.loads((tmp / "last-stop").read_text())["run"] == bad["run"]
        print("PASS cancelled running game")
        sys.exit(0)
    play("logs")
    play("state")
    play("input", {"action": "ui_right"})
    play("events", {"since": 2})
    clip = play("clip")
    assert len(clip["media"]) == 13
    play("perf", {"frames": 20})
    file = src / "gate.gd"
    if container:
        inside("sed", "-i", "s/true # repair/false # repair/", "gate.gd")
    else:
        file.write_text(file.read_text().replace("true # repair", "false # repair"))
    good = play("try")
    assert good["sync"]["changed"] == 1 and bad["snapshot"] != good["snapshot"]
    assert read(good["media"][0]["path"]) != read(bad["media"][0]["path"])
    for _ in range(int(os.environ.get("PLAY_REPEAT", "1"))):
        assert play("try")["sync"]["sent"] == 0
    play("restart")
    play("input", {"action": "ui_accept"})
    motion = play("clip", {"action": "ui_right"})
    assert motion["media"][1]["sha256"] != motion["media"][-1]["sha256"]
    play("stop")
    assert sorted(p.name for p in src.iterdir()) == [
        "gate.gd",
        "gate.tscn",
        "project.godot",
    ]
    broker.stdin.write(b"drain\n")
    broker.stdin.flush()
    assert broker.stdout.readline() == b"drained\n"
    if container:
        # Model the driver's authoritative copy-back separately from live sync.
        assert "true # repair" in file.read_text()
        file.write_bytes(inside("cat", "gate.gd"))
    if os.environ.get("PLAY_NEGATIVE"):
        file.write_text(file.read_text().replace("false # repair", "true # repair"))
    broker.stdin.write(b"validate\n")
    broker.stdin.flush()
    rc = broker.wait(timeout=95)
    if os.environ.get("PLAY_NEGATIVE"):
        assert (
            rc != 0
            and not (tmp / "validated.json").exists()
            and not (tmp / "active").exists()
        )
        print("PASS final drift refused")
        sys.exit(0)
    assert rc == 0
    assert (
        json.loads((tmp / "validated.json").read_text())["snapshot"] == good["snapshot"]
    )
    assert not sock.exists() and not (tmp / "active").exists()
    print("PASS", tmp)
finally:
    if container:
        subprocess.run(["docker", "rm", "-f", container], timeout=20, check=True)
    broker.stdin.close()
    broker.wait(timeout=10)
