"""Evidence verifier negative controls; no runtime or product tests."""
import json
from pathlib import Path
import tempfile
import unittest
from qualification import SUITES, SIGNED_FAULTS, RUNTIME_SCENARIOS, digest, file_manifest, verify_suite, verify_exit

SHA = "a" * 40

class EvidenceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.folder = self.root / "p0-storage"
        self.folder.mkdir()
        self.report = {"schema": 1, "suite": "storage", "revision": SHA, "run_id": "1",
                       "run_attempt": "1", "verdict": "PASS", "commands": []}
        for name, _ in SUITES["storage"]:
            log = self.folder / (name + ".log")
            log.write_text("fixture only")
            self.report["commands"].append({"name": name, "exit": 0, "capacity_skip": False,
                                            "log": log.name, "sha256": digest(log)})
        self.report["file_sha256"] = file_manifest(self.folder)
    def verify(self):
        (self.folder / "report.json").write_text(json.dumps(self.report))
        verify_suite(self.root, "storage", SHA, "1", "1")
    def test_exact_complete(self):
        self.verify()
    def test_wrong_revision(self):
        self.report["revision"] = "b" * 40
        with self.assertRaises(ValueError): self.verify()
    def test_omitted(self):
        self.report["commands"].pop()
        with self.assertRaises(ValueError): self.verify()
    def test_skipped(self):
        self.report["commands"][0]["capacity_skip"] = True
        with self.assertRaises(ValueError): self.verify()
    def test_failed(self):
        self.report["commands"][0]["exit"] = 101
        with self.assertRaises(ValueError): self.verify()
    def test_tampered(self):
        (self.folder / "storage-tests.log").write_text("different")
        with self.assertRaises(ValueError): self.verify()
    def test_wrong_attempt(self):
        self.report["run_attempt"] = "2"
        with self.assertRaises(ValueError): self.verify()
    def test_incomplete(self):
        self.report["verdict"] = "INCOMPLETE"
        with self.assertRaises(ValueError): self.verify()

    def test_missing_evidence_inventory(self):
        self.report.pop("file_sha256")
        with self.assertRaises(ValueError): self.verify()
    def test_extra_unbound_evidence(self):
        (self.folder / "extra.json").write_text("{}")
        with self.assertRaises(ValueError): self.verify()
    def test_exact_fault_inventory(self):
        self.assertEqual({s for s in SUITES if s.startswith("signed-runtime-")},
                         {"signed-runtime-" + f for f in SIGNED_FAULTS})
        self.assertEqual(len(RUNTIME_SCENARIOS), 9)
    def test_pidfd_exit_must_match_machine_identity(self):
        p = self.root / "observer"
        p.mkdir()
        birth = {"pid": 42, "start_ticks": 123, "boot_id": "boot", "machine_id_sha256": "a",
                 "pid_namespace": 5, "exe": "/test/java", "observed_monotonic_ns": 1}
        death = dict(birth, observed_monotonic_ns=2, pidfd_readable=True)
        (p / "identity.json").write_text(json.dumps(birth))
        (p / "exit.json").write_text(json.dumps(death))
        verify_exit(p)
        death["machine_id_sha256"] = "b"
        (p / "exit.json").write_text(json.dumps(death))
        with self.assertRaises(ValueError): verify_exit(p)
