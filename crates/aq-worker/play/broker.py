"""Single-attempt supervisor. Only the driver can request final validation."""

import hashlib
import json
import os
import re
import select
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

MIB = 1 << 20
LIMIT = 512 * MIB
SKIP = {".git", ".godot", ".aq", ".env", ".ssh", ".import", ".export", ".cache"}


def check(ok, message):
    if not ok:
        raise ValueError(message)


def digest(blob):
    return hashlib.sha256(blob).hexdigest()


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":")).encode()


def atomic(path, data):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    os.replace(f.name, path)
    if path.name in {"active", "last-stop", "validated.json"}:
        fd = os.open(path.parent, os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


def validate(files):
    check(
        isinstance(files, dict) and "project.godot" in files and len(files) <= 50000,
        "game manifest",
    )
    names = {}
    total = 0
    for key, (size, sha) in files.items():
        check(
            isinstance(size, int)
            and 0 <= size <= LIMIT
            and re.fullmatch("[0-9a-f]{64}", sha),
            "blob",
        )
        total += size
        check(
            len(key) <= 220 and key.casefold() not in ("override.cfg", "aq_play.gd"),
            "reserved input",
        )
        prefix = ""
        for part in key.split("/"):
            check(
                part
                and part[-1] not in " ."
                and part.casefold() not in SKIP
                and not re.search(r'[\\:*?"<>|\x00-\x1f]', part)
                and not re.match(
                    r"(?i)^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\.|$)", part
                ),
                "unsafe path",
            )
            prefix += "/" + part
            check(
                names.setdefault(prefix.casefold(), prefix) == prefix, "case collision"
            )
    check(total <= LIMIT, "snapshot too large")
    return digest(canonical(files))


def source(root):
    files = {}
    for parent, dirs, leaves in os.walk(
        root, onerror=lambda e: (_ for _ in ()).throw(e)
    ):
        dirs[:] = [d for d in dirs if d not in SKIP and not d.startswith(".env.")]
        for item in dirs + leaves:
            path = Path(parent) / item
            check(not path.is_symlink(), "source symlink")
        for name in leaves:
            if name in SKIP or name.startswith(".env."):
                continue
            path = Path(parent) / name
            check(path.is_file() and path.stat().st_size <= LIMIT, "invalid input")
            data = path.read_bytes()
            files[path.relative_to(root).as_posix()] = [len(data), digest(data)]
    validate(files)
    return files


def send(conn, value):
    conn.write(canonical(value) + b"\n")
    conn.flush()


def number(n, high):
    check(type(n) is int and 1 <= n <= high, "out of bounds")
    return n


def engine_clean(log):
    # The editor can return zero even when an asset or script failed to import.
    check(
        log.is_file() and not log.is_symlink() and log.stat().st_size <= 16 * MIB,
        "invalid engine log",
    )
    check(
        not re.search(rb"(?m)^(SCRIPT ERROR|ERROR):", log.read_bytes()),
        "engine reported errors",
    )


class Session:
    def __init__(self, config, private, stage, probe, fixture=False):
        self.cfg, self.private, self.stage, self.probe = config, private, stage, probe
        self.fixture = fixture
        self.root = stage / "project"
        self.root.mkdir()
        self.files = {}
        self.stamps = {}
        self.snapshot = self.run = self.process = None
        self.used = 0
        self.import_needed = True
        self.ids = set()
        self.cancel = threading.Event()
        self.last = time.monotonic()
        self.deadline = self.last + 90
        self.active = private / "active"

    def live(self):
        check(
            not self.cancel.is_set() and time.monotonic() < self.deadline,
            "cancelled or timed out",
        )
        check(time.time() * 1000 < self.cfg["expires_ms"], "grant expired")

    def safe(self, rel):
        path = self.root
        for part in rel.split("/"):
            path /= part
            check(not path.is_symlink(), "stage symlink")
        return path

    def sync(self, files, conn=None, source_root=None):
        snapshot = validate(files)
        self.stop()
        self.snapshot = None
        need = []
        for key, item in files.items():
            p = self.safe(key)
            if (
                self.files.get(key) != item
                or not p.is_file()
                or p.stat().st_size != item[0]
                or (
                    self.stamps.get(key) != p.stat().st_mtime_ns
                    and digest(p.read_bytes()) != item[1]
                )
            ):
                need.append(key)
        if conn:
            send(conn, {"need": need})
        deleted = self.files.keys() - files.keys()
        for key in deleted:
            self.safe(key).unlink(missing_ok=True)
        # Keep a failed/partial transaction unlaunchable, including on retry.
        self.files = dict.fromkeys(self.files.keys() | files.keys())
        self.import_needed |= any(not k.endswith(".gd") for k in [*need, *deleted])
        for key in need:
            self.live()
            size, sha = files[key]
            data = conn.read(size) if conn else (source_root / key).read_bytes()
            check(len(data) == size and digest(data) == sha, "blob mismatch")
            check(
                not data.startswith(b"version https://git-lfs.github.com/spec/v1"),
                "unhydrated LFS",
            )
            dest = self.safe(key)
            dest.parent.mkdir(parents=True, exist_ok=True)
            atomic(dest, data)
        if conn:
            check(conn.readline(8) == b"commit\n", "incomplete upload")
        atomic(self.safe("aq_play.gd"), self.probe)
        override = (
            '[autoload]\nAQPlay="*res://aq_play.gd"\n[display]\nwindow/size/no_focus=true\n'
            '[application]\nconfig/use_custom_user_dir=true\nconfig/custom_user_dir_name="AQ-'
            + self.stage.name
            + '"\n'
        )
        atomic(self.safe("override.cfg"), override.encode())
        atomic(self.stage / "manifest.json", canonical(files))
        self.stamps = {key: self.safe(key).stat().st_mtime_ns for key in files}
        self.files, self.snapshot = files, snapshot
        return {
            "changed": len(need),
            "deleted": len(deleted),
            "sent": sum(files[k][0] for k in need),
        }

    def connect_helper(self, cmd):
        # A WSL relay can time out before it connects to Win32. Only retry
        # before G, after reaping the failed relay. No retry after permission
        # to write, even if there was no PID or an empty stdout.
        for attempt in range(3):
            self.live()
            path = self.private / f"interop-{self.run}-{attempt}"
            with path.open("xb") as err:
                child = subprocess.Popen(
                    cmd,
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=err,
                    start_new_session=True,
                    cwd=self.stage,
                )
            self.process = child
            while not select.select([child.stdout], [], [], 0.1)[0]:
                self.live()
            line = child.stdout.readline(64)
            if line.strip() == b"await-go-2":
                self.live()
                child.stdin.write(b"G")
                child.stdin.flush()
                return
            child.stdin.close()
            child.stdout.close()
            rc = child.wait(timeout=5)
            self.process = None
            if line or not rc or b"UtilAcceptVsock" not in path.read_bytes()[:1024]:
                break
        # The pinned v2 helper cannot create a writer without G.
        atomic(self.private / ("not-started-" + self.run), canonical({"exit": rc}))
        self.active.unlink()
        raise ValueError("Windows helper never acknowledged launch readiness")

    def launch(self, importing):
        self.live()
        check(
            not (self.private / "cancel").exists()
            and self.snapshot
            and not self.active.exists(),
            "dirty stage or unconfirmed previous stop",
        )
        self.run = uuid.uuid4().hex
        self.bus = self.stage / self.run
        self.bus.mkdir()
        self.log = self.bus / "engine.log"
        atomic(
            self.active,
            canonical(
                {"run": self.run, "snapshot": self.snapshot, "stage": str(self.stage)}
            ),
        )
        if self.fixture:
            cmd = [self.cfg["godot"], "--path", str(self.root)]
            cmd += (
                ["--headless", "--import"]
                if importing
                else [
                    "--audio-driver",
                    "Dummy",
                    "--rendering-method",
                    "gl_compatibility",
                    "--max-fps",
                    "60",
                    "--",
                    str(self.bus),
                ]
            )
        else:

            def win(p):
                return subprocess.check_output(
                    ["/usr/bin/wslpath", "-w", str(p)], text=True, timeout=3
                ).strip()

            cmd = [
                self.cfg["helper"],
                win(self.cfg["godot"]),
                win(self.root),
                win(self.bus),
                "import" if importing else "game",
            ]
        if self.fixture:
            with self.log.open("wb") as out:
                self.process = subprocess.Popen(
                    cmd,
                    stdin=subprocess.PIPE,
                    stdout=out,
                    stderr=out,
                    start_new_session=True,
                    cwd=self.stage,
                )
        else:
            self.connect_helper(cmd)
        self.next_beat = 0
        self.hold_until = time.monotonic() + 120
        while True:
            self.live()
            rc = self.process.poll()
            if rc is not None:
                if not importing or rc != 0:
                    detail = (
                        self.logs(0)["text"][-1200:]
                        if self.log.is_file()
                        else "no engine log"
                    )
                    raise ValueError(f"engine launch failed ({rc}): {detail}")
                self.stop()
                engine_clean(self.log)
                return
            self.beat()
            if not importing and (self.bus / "ready.json").is_file():
                ready = json.loads((self.bus / "ready.json").read_text())
                if not self.fixture:
                    check(
                        ready.get("version") == self.cfg["godot_version"],
                        "Godot version mismatch",
                    )
                return ready
            time.sleep(0.025)

    def beat(self):
        if self.process and self.log.exists():
            check(self.log.stat().st_size <= 16 * MIB, "game log quota exceeded")
        if (
            self.process
            and self.process.poll() is None
            and time.monotonic() >= self.next_beat
        ):
            if not self.fixture:
                self.process.stdin.write(b"H")
                self.process.stdin.flush()
            self.next_beat = time.monotonic() + 1

    def start(self):
        self.stop()
        if self.import_needed and not self.fixture:
            self.launch(True)
            self.import_needed = False
        return self.launch(False)

    def stop(self):
        child = self.process
        if child:
            try:
                child.stdin.close()
            except BrokenPipeError:
                pass
            if self.fixture:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            rc = child.wait(timeout=6)
            if not self.fixture:
                receipt = child.stdout.read(256).decode("ascii").split()
                check(
                    len(receipt) == 5
                    and receipt[3] == "empty"
                    and all(n.isdecimal() for n in receipt[:3]),
                    "unproven Windows stop",
                )
                atomic(self.private / ("job-" + self.run), canonical(receipt))
                child.stdout.close()
            atomic(
                self.private / "last-stop",
                canonical({"run": self.run, "exit": rc, "snapshot": self.snapshot}),
            )
            self.active.unlink()
            self.process = None
            if not self.fixture:
                check(receipt[4] in ("0", "72"), "unexpected Windows process exit")
        check(not self.active.exists(), "stop unproven")

    def logs(self, since):
        with self.log.open("rb") as f:
            f.seek(max(0, int(since)))
            return {
                "text": f.read(128 * 1024).decode(errors="replace"),
                "cursor": f.tell(),
            }

    def command(self, op, p, media):
        self.live()
        if op == "logs" and self.run:
            return self.logs(p.get("since", 0))
        check(self.process and self.process.poll() is None, "no running game")
        ident = uuid.uuid4().hex
        q = {"op": op, "id": ident}
        if op in ("input", "wait"):
            q["ticks"] = number(p.get("ticks", 2), 600)
            if op == "input":
                check(re.fullmatch(r"[\w./-]{1,80}", p["action"]), "action")
                q["action"] = p["action"]
        elif op == "events":
            q["since"] = max(0, int(p.get("since", 0)))
        elif op == "perf":
            q["frames"] = number(p.get("frames", 120), 600)
            check(q["frames"] > 1, "sample too short")
        elif op in ("shot", "clip"):
            fps = number(p.get("fps", 6), 10)
            count = 1 if op == "shot" else number(p.get("seconds", 2), 10) * fps
            check(count <= 24 and len(media) + count + 1 <= 32, "frame budget")
            q.update(count=count, fps=fps)
            if op == "clip" and "action" in p:
                check(re.fullmatch(r"[\w./-]{1,80}", p["action"]), "clip action")
                q["action"] = p["action"]
        else:
            check(op == "state", "unsupported operation")
        atomic(self.bus / "request", canonical(q))
        path = self.bus / (ident + ".json")
        while not path.exists():
            self.live()
            self.beat()
            check(self.process.poll() is None, "engine exited")
            time.sleep(0.01)
        check(
            path.is_file() and not path.is_symlink() and path.stat().st_size < MIB,
            "runtime reply limit",
        )
        result = json.loads(path.read_bytes())
        check("error" not in result, result.get("error"))
        if op in ("clip", "shot"):
            for label in (["sheet"] if op == "clip" else []) + list(range(count)):
                image = self.bus / f"{ident}-{label}.png"
                check(
                    image.is_file() and not image.is_symlink(), "invalid capture path"
                )
                size = image.stat().st_size
                self.used += size
                check(size <= 32 * MIB and self.used <= LIMIT, "media quota")
                data = image.read_bytes()
                check(data.startswith(b"\x89PNG\r\n\x1a\n"), "invalid image")
                media.append((str(label), data))
        return result

    def scenario(self, steps, media):
        check(isinstance(steps, list) and 0 < len(steps) <= 256, "scenario length")
        report, passed = [], True
        for step in steps:
            op = step["op"]
            r = self.command("state" if op == "assert" else op, step, media)
            if op == "assert":
                state = r["state"]
                r["passed"] = (
                    step["key"] in state and state[step["key"]] == step["equals"]
                )
                passed &= r["passed"]
            report.append([op, r])
            check(len(canonical(report)) < 4 * MIB, "report limit")
        return {"ok": passed, "steps": report}

    def serve(self, conn):
        self.deadline = time.monotonic() + 75
        request = json.loads(conn.readline(8 * MIB))
        op, p, ident = request["op"], request["params"], uuid.UUID(request["id"])
        check(
            ident not in self.ids and len(self.ids) < 10000,
            "duplicate or operation quota",
        )
        self.ids.add(ident)
        check(isinstance(p, dict), "expected object")
        check(
            p.get("run", self.run) == self.run
            and p.get("snapshot", self.snapshot) == self.snapshot,
            "stale target",
        )
        result, media = {"ok": True}, []
        if op in ("sync", "try", "verify"):
            result["sync"] = self.sync(request["files"], conn)
        if op in ("run", "restart", "try", "verify"):
            result["ready"] = self.start()
        if op in ("try", "scenario", "verify"):
            steps = (
                self.cfg["steps"]
                if op == "verify"
                else p.get("steps", self.cfg["steps"])
            )
            result.update(self.scenario(steps, media))
        elif op == "stop":
            self.stop()
        elif op not in ("sync", "status", "run", "restart"):
            result.update(self.command(op, p, media))
        result.update(
            run=self.run,
            snapshot=self.snapshot,
            running=bool(self.process and self.process.poll() is None),
            media=[dict(label=k, bytes=len(v), sha256=digest(v)) for k, v in media],
        )
        send(conn, result)
        for _, data in media:
            conn.write(data)
        self.last = time.monotonic()


def supervise(private, fixture=False):
    import fcntl

    ownership = (private / "play.json").open("rb")
    fcntl.flock(ownership, fcntl.LOCK_EX | fcntl.LOCK_NB)
    check(not (private / "cancel").exists(), "authority revoked")
    cfg = json.loads((private / "play.json").read_bytes())
    socket_path = Path(cfg["socket"])
    root = Path(cfg["stage"])
    lock = (root / ".aq-gpu").open("ab")
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    probe = (private / "probe.gd").read_bytes()
    if not fixture:
        for name in ("godot", "helper"):
            check(
                digest(Path(cfg[name]).read_bytes()) == cfg[name + "_sha256"],
                "application revision drift",
            )

    owner = None if fixture else os.pidfd_open(cfg["owner_pid"])

    def revoked():
        return (
            (private / "cancel").exists()
            or time.time() * 1000 >= cfg["expires_ms"]
            or (owner is not None and bool(select.select([owner], [], [], 0)[0]))
        )

    def fresh():
        import shutil

        check(shutil.disk_usage(root).free > 2 * LIMIT, "insufficient stage disk")
        return Session(
            cfg, private, Path(tempfile.mkdtemp(dir=root, prefix="aq-")), probe, fixture
        )

    session = fresh()
    action = []

    def control():
        while not select.select([sys.stdin], [], [], 0.1)[0]:
            if revoked() or not socket_path.exists():
                session.cancel.set()
                return
        action.append(sys.stdin.readline())
        session.cancel.set()

    listener = socket.socket(socket.AF_UNIX)
    listener.bind(str(socket_path))
    socket_path.chmod(0o666)
    listener.listen(3)
    listener.settimeout(0.1)
    threading.Thread(target=control, daemon=True).start()
    print("ready", flush=True)
    try:
        while not session.cancel.is_set():
            session.beat()
            if session.process and (
                time.monotonic() - session.last > 60
                or time.monotonic() > session.hold_until
            ):
                session.stop()
            try:
                client, _ = listener.accept()
            except TimeoutError:
                continue
            with client:
                client.settimeout(5)
                with client.makefile("rwb") as conn:
                    try:
                        session.serve(conn)
                    except (
                        ValueError,
                        TypeError,
                        KeyError,
                        OSError,
                        OverflowError,
                        AttributeError,
                        IndexError,
                    ) as e:
                        session.stop()
                        try:
                            send(conn, {"error": str(e)[:1500]})
                        except OSError:
                            pass
    finally:
        listener.close()
        socket_path.unlink(missing_ok=True)
        session.stop()
    if action != ["drain\n"]:
        return
    print("drained", flush=True)
    while not select.select([sys.stdin], [], [], 0.1)[0]:
        if revoked():
            return
    action = [sys.stdin.readline()]
    if action != ["validate\n"]:
        return
    check(not revoked(), "cancelled")
    # Never trust the live socket's manifest, results or import cache.
    session = fresh()

    def watch_final():
        while not select.select([sys.stdin], [], [], 0.1)[0]:
            if revoked():
                break
        session.cancel.set()

    threading.Thread(target=watch_final, daemon=True).start()
    workspace = Path(cfg["workspace"])
    files = source(workspace)
    captures = []
    try:
        session.sync(files, source_root=workspace)
        engine = session.start()
        report = session.scenario(cfg["steps"], captures)
        check(
            report["ok"] and session.process.poll() is None and captures,
            "final validation failed",
        )
        session.live()
    finally:
        session.stop()
    engine_clean(session.log)
    check(
        files == source(workspace) and not revoked(),
        "final source drift or cancellation",
    )
    media = []
    for i, (_, data) in enumerate(captures):
        atomic(private / f"final-{i}.png", data)
        media.append(digest(data))
    atomic(
        private / "validated.json",
        canonical(
            dict(
                grant=digest((private / "play.json").read_bytes()),
                snapshot=session.snapshot,
                run=session.run,
                engine=engine,
                report=report,
                media=media,
            )
        ),
    )


if __name__ == "__main__":
    supervise(Path(sys.argv[1]), sys.argv[2:] == ["--fixture"])
