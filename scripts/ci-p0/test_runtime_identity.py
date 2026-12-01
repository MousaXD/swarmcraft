"""Observer negative controls using owned test subprocesses, not Minecraft."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from runtime_identity import identity, open_owned, signal_exact
from qualification import redact_log, verify_exit

@unittest.skipUnless(hasattr(os, "pidfd_open"), "Linux pidfd required")
class IdentityTests(unittest.TestCase):
    def test_refuses_reused_identity_and_non_java(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "record.json"
            with subprocess.Popen(["sleep", "30"]) as child:
                try:
                    data = identity(child.pid)
                    expected = dict(data, start_ticks=data["start_ticks"] + 1)
                    path.write_text(json.dumps(expected))
                    with self.assertRaises(ValueError):
                        signal_exact(path, "STOP")
                    record = {"version": 2, "java_pid": child.pid, "linux": {
                        "java_start_ticks": data["start_ticks"], "boot_id": data["boot_id"],
                        "machine_id": Path("/etc/machine-id").read_text().strip(),
                        "pid_namespace": data["pid_namespace"]}}
                    path.write_text(json.dumps(record))
                    with self.assertRaises(ValueError):
                        open_owned(path)
                    self.assertIsNone(child.poll())
                finally:
                    child.terminate()
                    child.wait()
    def test_pid_only_not_exit_evidence(self):
        with tempfile.TemporaryDirectory() as directory:
            p = Path(directory)
            (p / "identity.json").write_text(json.dumps({"pid": 123}))
            with self.assertRaises(FileNotFoundError):
                verify_exit(p)
    def test_redacts_bearer_material(self):
        self.assertEqual(redact_log("secret-token scinvite:abc123", {"GH_TOKEN":"secret-token"}),
                         "[REDACTED] scinvite:[REDACTED]")
