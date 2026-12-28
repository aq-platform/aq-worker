"""No desktop, engine, network or credentials required."""

import io
import sys
import tempfile
import time
import unittest
from pathlib import Path
from broker import engine_clean, Session, digest, source, validate, LIMIT


class Transfer:
    def __init__(self, data, finish=True):
        self.data = io.BytesIO(data)
        self.finish = finish
        self.plan = b""

    def write(self, data):
        self.plan += data

    def flush(self):
        pass

    def read(self, size):
        return self.data.read(size)

    def readline(self, size):
        return b"commit\n" if self.finish else b""


class Tests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        self.s = Session(
            {"expires_ms": time.time() * 1000 + 60000}, root, root, b"probe", True
        )
        self.files = {"project.godot": [1, digest(b"x")]}

    def test_retry_only_before_go(self):
        self.s.run = "trial"
        self.s.active.touch()
        self.s.fixture = False
        self.s.connect_helper(
            [
                sys.executable,
                "-c",
                """
import os,sys
if not os.path.exists("once"):
    open("once","w").close()
    print("UtilAcceptVsock",file=sys.stderr)
    sys.exit(1)
print("await-go-2",flush=True)
assert sys.stdin.buffer.read(1)==b"G"
print("1 2 3",flush=True)
print("UtilAcceptVsock",file=sys.stderr)
""",
            ]
        )
        with self.assertRaisesRegex(ValueError, "unproven Windows stop"):
            self.s.stop()
        self.s.process.stdout.close()
        self.assertTrue(self.s.active.exists())
        self.assertFalse((self.s.private / "interop-trial-2").exists())

    def test_no_go_no_writer(self):
        self.s.run = "denied"
        self.s.active.touch()
        with self.assertRaisesRegex(ValueError, "never acknowledged"):
            self.s.connect_helper([sys.executable, "-c", "import sys; sys.exit(3)"])
        self.assertFalse(self.s.active.exists())
        self.assertTrue((self.s.private / "not-started-denied").exists())

    def test_rejects_aliases(self):
        for k in (
            "../a",
            "a/../x",
            "a//x",
            "C:/x",
            "thing:ads",
            "aux.txt",
            "AUX",
            "a.",
            "a ",
            "\\a",
            "/etc",
            "override.cfg",
            ".git/x",
            "AQ_PLAY.gd",
            "A/X",
            "a/.env",
        ):
            with self.subTest(k=k), self.assertRaises(ValueError):
                validate({**self.files, "a/x": [0, digest(b"")], k: [0, digest(b"")]})

    def test_total_quota(self):
        with self.assertRaises(ValueError):
            validate({**self.files, "large": [LIMIT, digest(b"")]})

    def test_uncommitted_and_delete(self):
        src = self.s.stage / "work"
        src.mkdir()
        (src / "project.godot").write_bytes(b"x")
        changed = src / "café 1.gd"
        changed.write_text("a")
        self.s.sync(source(src), source_root=src)
        self.assertEqual(self.s.sync(source(src), source_root=src)["sent"], 0)
        changed.write_text("bb")
        self.assertEqual(self.s.sync(source(src), source_root=src)["sent"], 2)
        changed.unlink()
        self.assertEqual(self.s.sync(source(src), source_root=src)["deleted"], 1)
        self.assertFalse((self.s.root / changed.name).exists())
        self.assertEqual(list(src.iterdir()), [src / "project.godot"])

    def test_interrupted_transaction_is_unlaunchable(self):
        self.s.sync(self.files, Transfer(b"x"))
        extra = {**self.files, "new": [1, digest(b"z")]}
        with self.assertRaises(ValueError):
            self.s.sync(extra, Transfer(b"z", False))
        self.assertIsNone(self.s.snapshot)
        with self.assertRaises(ValueError):
            self.s.start()
        self.s.sync(self.files, Transfer(b"x"))
        self.assertFalse((self.s.root / "new").exists())

    def test_editor_errors_are_fatal_even_after_normal_exit(self):
        log = self.s.stage / "engine.log"
        log.write_text("WARNING: fixture\n")
        engine_clean(log)
        for tag in ("ERROR", "SCRIPT ERROR"):
            log.write_text(f"Godot Engine\n{tag}: failed to import")
            with self.assertRaises(ValueError):
                engine_clean(log)

    def test_unknown_writer_blocks_reuse(self):
        self.s.active.write_text("unknown")
        with self.assertRaises(ValueError):
            self.s.sync(self.files, Transfer(b"x"))
        self.assertTrue(self.s.active.exists())

    def test_checksum_and_symlink(self):
        with self.assertRaises(ValueError):
            self.s.sync(self.files, Transfer(b"y"))
        (self.s.root / "project.godot").symlink_to(self.s.stage / "other")
        with self.assertRaises(ValueError):
            self.s.sync(self.files, Transfer(b"x"))
        self.assertFalse((self.s.stage / "other").exists())


if __name__ == "__main__":
    unittest.main()
