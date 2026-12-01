"""Fail-closed classification of local recovery scenario evidence."""
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from recovery_process_gate import CASES, main, verdict

RESULT = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 10.00s\n"
MARKERS = {
    "three": "capacity voters=3 surviving_voters=2 recovery_permit_ms=1234",
    "five": "capacity voters=5 surviving_voters=3 recovery_permit_ms=42",
    "promise-fence": "RECOVERY_PROMISE_LEASE_FENCE_PASS: independent old majority works; both promised voters refuse",
    "certificate-restart": "EXACT_DURABLE_CERTIFICATE_RESUMED",
    "membership-churn": "MEMBERSHIP_CHURN_OLD_QUORUM_RECOVERED",
    "withdrawn-successors": "WITHDRAWN_SUCCESSORS_NO_PERMIT",
    "divergent-membership": "DIVERGENT_MEMBERSHIP_NO_SPLIT_QUORUM",
    "removed-voter": "REMOVED_VOTER_FENCED_AND_REVOKED",
    "certified-dissent": "CERTIFIED_MINORITY_DISSENT_RECONCILED",
    "connected-dissent": "CONNECTED_MINORITY_REJECTION_ISOLATED",
    "certified-changed-ranking": "EXACT_CERTIFIED_CHANGED_RANK_RESUMED",
}


def transcript(case, body=None):
    suite, name, _ = CASES[case]
    if body is None:
        body = MARKERS[case] + "\n"
    return (
        f"     Running tests/{suite}.rs (target/debug/deps/{suite}-1234)\n"
        f"\nrunning 1 test\ntest {name} ... {body}ok\n\n" + RESULT
    )


class RecoveryProcessGateTests(unittest.TestCase):
    def test_every_scenario_requires_its_own_marker(self):
        self.assertEqual(set(CASES), set(MARKERS))
        for case, marker in MARKERS.items():
            with self.subTest(case=case):
                self.assertEqual(verdict(case, 0, transcript(case)), "PASS")
                self.assertEqual(verdict(case, 0, transcript(case, "")), "INCOMPLETE")
                self.assertEqual(verdict(case, 0, transcript(case, marker + "\n" + marker + "\n")), "INCOMPLETE")

    def test_exact_restart_marker_and_single_result_required(self):
        case = "certificate-restart"
        valid = transcript(case)
        self.assertEqual(verdict(case, 0, valid), "PASS")
        self.assertEqual(verdict(case, 101, valid), "FAILED")
        self.assertEqual(verdict(case, 0, MARKERS[case] + "\n" + RESULT), "INCOMPLETE")
        self.assertEqual(verdict(case, 0, valid + RESULT), "INCOMPLETE")
        self.assertEqual(verdict(case, 0, valid + valid), "INCOMPLETE")
        self.assertEqual(verdict(case, 0, transcript(case, "echo " + MARKERS[case] + "\n")), "INCOMPLETE")

    def test_wrong_suite_name_count_or_test_status(self):
        case = "certificate-restart"
        suite, name, _ = CASES[case]
        valid = transcript(case)
        for invalid in (
            valid.replace(f"tests/{suite}.rs", "tests/other.rs"),
            valid.replace(f"test {name} ...", "test unrelated ..."),
            valid.replace("running 1 test", "running 2 tests"),
            valid.replace("\nok\n", "\nFAILED\n"),
            valid.replace("\nok\n", "\n"),
            MARKERS[case] + "\n" + transcript(case, ""),
            valid + MARKERS[case] + "\n",
        ):
            with self.subTest(invalid=invalid):
                self.assertEqual(verdict(case, 0, invalid), "INCOMPLETE")

    def test_libtest_interleaved_logging(self):
        case = "certificate-restart"
        self.assertEqual(verdict(case, 0, transcript(case, "WARN bootstrap\n" + MARKERS[case] + "\n")), "PASS")

    def test_capacity_skip_is_not_success_even_with_zero_exit(self):
        for message in (
            "Skipping positive quorum-recovery process scenario because safe hosting capacity is unavailable",
            "Host process scenario requires memory; low-memory runner correctly denies capacity:",
        ):
            with self.subTest(message=message):
                self.assertEqual(verdict("certificate-restart", 0, transcript("certificate-restart", message + "\n")), "CAPACITY_BLOCKED")
        self.assertEqual(verdict("certificate-restart", 0, transcript("certificate-restart", MARKERS["certificate-restart"] + "\nlow-memory runner correctly denies capacity:\n")), "CAPACITY_BLOCKED")

    def test_exact_voter_count_and_recovery_completion(self):
        for marker in (MARKERS["three"], "capacity voters=5 surviving_voters=2 recovery_permit_ms=42", "capacity voters=5 initial_permit_ms=42"):
            self.assertEqual(verdict("five", 0, transcript("five", marker + "\n")), "INCOMPLETE")

    def test_changed_ranking_requires_its_own_process_and_completion_marker(self):
        case = "certified-changed-ranking"
        self.assertEqual(verdict(case, 0, transcript("certificate-restart")), "INCOMPLETE")
        self.assertEqual(verdict(case, 0, transcript(case, MARKERS["certificate-restart"] + "\n")), "INCOMPLETE")
        self.assertEqual(verdict(case, 0, transcript(case, "resumed exact certified recovery despite changed candidate ranking\n")), "INCOMPLETE")
        self.assertEqual(verdict(case, 0, transcript(case, MARKERS[case] + "\nlow-memory runner correctly denies capacity:\n")), "CAPACITY_BLOCKED")
        self.assertEqual(verdict(case, 101, transcript(case)), "FAILED")

    def test_report_does_not_promote_partial_selection(self):
        old_umask = os.umask(0o077)
        self.addCleanup(os.umask, old_umask)
        with tempfile.TemporaryDirectory() as directory:
            def run(selected, statuses):
                output = Path(directory) / str(len(list(Path(directory).iterdir())))
                args = ["gate", "--output", str(output)]
                for case in selected:
                    args.extend(["--case", case])
                with patch("sys.argv", args), patch("recovery_process_gate.clean_revision", return_value="a" * 40), patch(
                    "recovery_process_gate.run_case", side_effect=[
                        {"case": case, "verdict": status} for case, status in zip(selected or CASES, statuses)
                    ],
                ):
                    code = main()
                return code, json.loads((output / "result.json").read_text())

            code, report = run(["three"], ["PASS"])
            self.assertEqual(code, 0)
            self.assertEqual(report["verdict"], "PASS")
            self.assertFalse(report["full_matrix_qualified"])
            self.assertEqual(set(report["not_run"]), set(CASES) - {"three"})
            previous_matrix = [case for case in CASES if case != "certified-changed-ranking"]
            self.assertEqual(len(previous_matrix), 10)
            code, report = run(previous_matrix, ["PASS"] * len(previous_matrix))
            self.assertEqual(code, 0)
            self.assertFalse(report["full_matrix_qualified"])
            self.assertEqual(report["not_run"], ["certified-changed-ranking"])
            code, report = run([], ["PASS"] * len(CASES))
            self.assertEqual(code, 0)
            self.assertTrue(report["full_matrix_qualified"])
            self.assertEqual(report["not_run"], [])
            code, report = run([], ["PASS", "CAPACITY_BLOCKED"])
            self.assertEqual(code, 1)
            self.assertFalse(report["full_matrix_qualified"])
            self.assertEqual(report["verdict"], "NOT_QUALIFIED")
            self.assertEqual(len(report["not_run"]), len(CASES) - 2)


if __name__ == "__main__":
    unittest.main()
