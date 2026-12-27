"""The Windows package checks must not wait for a GUI descendant's pipes."""
import runpy
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path


capture = runpy.run_path(str(Path(__file__).resolve().parents[1] /
                             "packaging/windows/rehearse.py"))["capture"]


class RehearsalProcessTests(unittest.TestCase):
    def test_output_and_status_belong_to_the_launcher(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Keep a copy of both output handles until the test acknowledges
            # the launch. A second communicate() waiting for EOF would hang.
            helper = """
import os, time
from pathlib import Path
root = Path.cwd()
# A Windows process pins its working directory until it leaves or exits.
os.chdir(root.parent)
deadline = time.monotonic() + 8
while not (root / 'release').exists():
    if time.monotonic() >= deadline:
        (root / 'late').touch()
        break
    time.sleep(.02)
# Publish only after the marker's own file handle has closed.
pending = root / 'pending'
pending.touch()
pending.replace(root / 'finished')
"""
            launcher = """
import os, subprocess, sys
subprocess.Popen([sys.executable, '-c', sys.argv[1]],
                 stdout=sys.stdout, stderr=sys.stderr)
print('launched', flush=True)
print('diagnostic', file=sys.stderr, flush=True)
os._exit(17)
"""
            try:
                child = capture([sys.executable, "-c", launcher, helper], cwd=root, timeout=5)
            finally:
                (root / "release").touch()
                deadline = time.monotonic() + 5
                while not (root / "finished").exists() and time.monotonic() < deadline:
                    time.sleep(.02)
            self.assertTrue((root / "finished").is_file())
            self.assertFalse((root / "late").exists())
            self.assertEqual(child.returncode, 17)
            self.assertEqual(child.stdout.strip(), b"launched")
            self.assertEqual(child.stderr.strip(), b"diagnostic")

    def test_actual_launcher_timeout_still_fails(self):
        with self.assertRaises(subprocess.TimeoutExpired):
            capture([sys.executable, "-c", "import time; time.sleep(12)"], timeout=.5)


if __name__ == "__main__":
    unittest.main()
