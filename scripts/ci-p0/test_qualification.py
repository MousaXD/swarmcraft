"""Evidence verifier negative controls; no runtime or product tests."""
import json
from pathlib import Path
import tempfile
import unittest
from qualification import SUITES, digest, verify_suite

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
