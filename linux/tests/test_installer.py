"""Offline installer regression tests using a synthetic SDK archive."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from zipfile import ZipFile


class InstallerTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        root = Path(work.name)
        self.bin = root / "bin"
        self.bin.mkdir()
        (root / "linux").mkdir()
        script = Path(__file__).resolve().parents[1] / "install-nvidia.py"
        self.script = shutil.copy(script, root / "linux")
        self.archive = root / "test.zip"
        with ZipFile(self.archive, "w") as archive:
            archive.writestr("bin/x64/nvngx_dlss.dll", b"sample")
            archive.writestr("license.txt", b"license")
            archive.writestr("bin/x64/unused.dll", b"ignored")
        self.manifest = {
            "sha256": hashlib.sha256(self.archive.read_bytes()).hexdigest().upper(),
            "files": {
                "dlss/nvngx_dlss.dll": hashlib.sha256(b"sample").hexdigest().upper(),
                "streamline/streamline.license.txt": hashlib.sha256(b"license").hexdigest().upper(),
            },
        }

    def invoke(self):
        (self.bin / "nvidia-runtime.json").write_text(json.dumps(self.manifest))
        return subprocess.run([sys.executable, self.script, "--archive", self.archive],
                              capture_output=True, text=True, timeout=15)

    def test_selective_install_and_reuse(self):
        self.assertEqual(self.invoke().returncode, 0)
        self.assertEqual((self.bin / "dlss/nvngx_dlss.dll").read_bytes(), b"sample")
        self.assertEqual((self.bin / "streamline/streamline.license.txt").read_bytes(), b"license")
        self.assertFalse(list(self.bin.rglob("unused.dll")))
        self.archive.unlink()
        self.assertEqual(self.invoke().returncode, 0)

    def test_invalid_archive_or_member_does_not_replace_files(self):
        dll = self.bin / "dlss/nvngx_dlss.dll"
        dll.parent.mkdir()
        dll.write_bytes(b"existing")
        self.manifest["files"]["streamline/streamline.license.txt"] = "0" * 64
        self.assertIn("SHA-256 mismatch", self.invoke().stderr)
        self.assertEqual(dll.read_bytes(), b"existing")
        self.archive.write_bytes(b"invalid")
        self.assertIn("archive SHA-256 mismatch", self.invoke().stderr)
        self.assertEqual(dll.read_bytes(), b"existing")
        self.assertFalse(list(self.bin.glob(".soda-nvidia-*")))


if __name__ == "__main__":
    unittest.main()
