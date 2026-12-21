"""The image input preparer validates only the files the packager consumes."""
import hashlib
import io
from pathlib import Path
import runpy
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[3]
DRIVER = runpy.run_path(str(ROOT / "scripts/prepare-native-runtime-inputs.py"))
PREFIX = "package/vendor/x86_64-unknown-linux-musl/"


class NativeInputs(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.archive = self.root / "codex.tgz"
        self.names = DRIVER["CODEX_FILES"]
        self.entries = {
            "bin/codex": b"codex",
            "bin/codex-code-mode-host": b"host",
            "codex-path/rg": b"rg",
            "codex-resources/bwrap": b"bwrap",
        }
        self.pins = {name: {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
                     for name, data in zip(self.names, self.entries.values())}
        self.pins["codex-code-mode-host"]["source_path"] = "bin/codex-code-mode-host"

    def make_archive(self, entries, *, link=None):
        with tarfile.open(self.archive, "w:gz") as out:
            for name, data in entries:
                info = tarfile.TarInfo(PREFIX + name)
                if name == link:
                    info.type = tarfile.SYMTYPE
                    info.linkname = "/unrelated"
                else:
                    info.size = len(data)
                out.addfile(info, io.BytesIO(data))

    def test_extract_only_the_pinned_companions(self):
        self.make_archive([*self.entries.items(), ("../../extra", b"ignored")])
        DRIVER["extract_codex"](self.archive, self.pins, self.root)
        for name, data in zip(self.names, self.entries.values()):
            self.assertEqual((self.root / name).read_bytes(), data)
        self.assertFalse((self.root / "extra").exists())

    def test_refuse_duplicate_member(self):
        self.make_archive([*self.entries.items(), ("bin/codex", b"codex")])
        with self.assertRaisesRegex(ValueError, "invalid Codex package member: codex"):
            DRIVER["extract_codex"](self.archive, self.pins, self.root)

    def test_refuse_symlink(self):
        self.make_archive(self.entries.items(), link="bin/codex")
        with self.assertRaisesRegex(ValueError, "invalid Codex package member: codex"):
            DRIVER["extract_codex"](self.archive, self.pins, self.root)

    def test_refuse_missing_companion(self):
        del self.entries["codex-resources/bwrap"]
        self.make_archive(self.entries.items())
        with self.assertRaisesRegex(ValueError, "missing Codex package members"):
            DRIVER["extract_codex"](self.archive, self.pins, self.root)

    def test_refuse_changed_bytes_with_same_size(self):
        self.entries["codex-path/rg"] = b"xx"
        self.make_archive(self.entries.items())
        with self.assertRaisesRegex(ValueError, "input checksum mismatch: rg"):
            DRIVER["extract_codex"](self.archive, self.pins, self.root)

    def test_refuse_overwriting_the_public_input_directory(self):
        with self.assertRaisesRegex(ValueError, "fresh destination"):
            DRIVER["prepare"]("git", self.root)
