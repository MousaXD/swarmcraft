"""Fail-closed classification of local recovery scenario evidence."""
import unittest

from recovery_process_gate import verdict

RESULT = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 10.00s\n"
RESTART = "EXACT_DURABLE_CERTIFICATE_RESUMED\n"


class RecoveryProcessGateTests(unittest.TestCase):
    def test_exact_restart_marker_and_single_result_required(self):
        self.assertEqual(verdict("certificate-restart", 0, RESTART + RESULT), "PASS")
        self.assertEqual(verdict("certificate-restart", 0, RESULT), "INCOMPLETE")
        self.assertEqual(verdict("certificate-restart", 101, RESTART + RESULT), "FAILED")
        self.assertEqual(verdict("certificate-restart", 0, RESTART + RESULT + RESULT), "INCOMPLETE")
        self.assertEqual(verdict("certificate-restart", 0, RESTART + RESTART + RESULT), "INCOMPLETE")
        self.assertEqual(verdict("certificate-restart", 0, "echo " + RESTART + RESULT), "INCOMPLETE")

    def test_libtest_inline_marker(self):
        log = "test formed_recovery_certificate_locks_value_until_certified_candidate_resumes ... " + RESTART + "ok\n" + RESULT
        self.assertEqual(verdict("certificate-restart", 0, log), "PASS")

    def test_capacity_skip_is_not_success_even_with_zero_exit(self):
        for message in (
            "Skipping positive quorum-recovery process scenario because safe hosting capacity is unavailable",
            "Host process scenario requires memory; low-memory runner correctly denies capacity:",
        ):
            with self.subTest(message=message):
                self.assertEqual(verdict("certificate-restart", 0, message + "\n" + RESULT), "CAPACITY_BLOCKED")
        self.assertEqual(verdict("certificate-restart", 0, RESTART + "low-memory runner correctly denies capacity:\n" + RESULT), "CAPACITY_BLOCKED")

    def test_exact_voter_count_and_recovery_completion(self):
        self.assertEqual(verdict("three", 0, "capacity voters=3 surviving_voters=2 recovery_permit_ms=1234\n" + RESULT), "PASS")
        self.assertEqual(verdict("five", 0, "capacity voters=5 surviving_voters=3 recovery_permit_ms=42\n" + RESULT), "PASS")
        self.assertEqual(verdict("five", 0, "capacity voters=3 surviving_voters=2 recovery_permit_ms=42\n" + RESULT), "INCOMPLETE")
        self.assertEqual(verdict("five", 0, "capacity voters=5 surviving_voters=2 recovery_permit_ms=42\n" + RESULT), "INCOMPLETE")
        self.assertEqual(verdict("five", 0, "capacity voters=5 initial_permit_ms=42\n" + RESULT), "INCOMPLETE")

    def test_promise_fence_required(self):
        marker = "RECOVERY_PROMISE_LEASE_FENCE_PASS: independent old majority works; both promised voters refuse\n"
        self.assertEqual(verdict("promise-fence", 0, marker + RESULT), "PASS")
        self.assertEqual(verdict("promise-fence", 0, RESTART + RESULT), "INCOMPLETE")


if __name__ == "__main__":
    unittest.main()
