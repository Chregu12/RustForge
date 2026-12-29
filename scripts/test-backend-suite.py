"""Regression tests for backend gates. No service or repository changes required."""
from pathlib import Path
import runpy
import unittest


verify = runpy.run_path(str(Path(__file__).with_name("run-backend-suite.py")))["verify"]
OK = "test storage::round_trip ... ok"
SUMMARY = "test result: ok. 1 passed; 0 failed; 0 ignored; 10 filtered out"


class TestBackendSuite(unittest.TestCase):
    def test_crlf_and_multiple_cargo_binaries(self):
        transcript = "\r\n".join([OK, SUMMARY, "test api::request ... ok", SUMMARY])
        verify(transcript, ["storage::round_trip", "api::request"])

    def test_successful_cargo_exit_cannot_hide_missing_or_skipped_tests(self):
        for lines in [
            ["test result: ok. 0 passed; 0 failed; 0 ignored; 5 filtered out"],
            ["test storage::round_trip_v2 ... ok", SUMMARY],
            ["test storage::round_trip ... ignored, needs Redis", SUMMARY],
            ["test storage::round_trip ... FAILED", SUMMARY],
            [OK, OK, SUMMARY],
            [OK],
            [OK, "successes:", "Skipping test_round_trip", SUMMARY],
            [OK, "successes:", "SKIP: Redis is unavailable", SUMMARY],
            [OK, "successes:", "warning: Skipping database check", SUMMARY],
            [OK, "successes:", "[skipped] No database URL", SUMMARY],
            [OK, "successes:", "Skipping storage::round_trip", SUMMARY],
            ["successes:", OK, SUMMARY],
            [OK, "test result: FAILED. 0 passed; 1 failed; 0 ignored;"],
        ]:
            with self.subTest(lines=lines), self.assertRaises(ValueError):
                verify("\n".join(lines), ["storage::round_trip"])

    def test_a_previous_binary_cannot_supply_the_missing_summary(self):
        for lines in [
            [SUMMARY, OK],
            [OK, "test result: ok. 0 passed; 0 failed; 0 ignored;", SUMMARY],
        ]:
            with self.subTest(lines=lines), self.assertRaises(ValueError):
                verify("\n".join(lines), ["storage::round_trip"])

    def test_no_skip_diagnostic_is_distinct_from_a_test_name(self):
        verify("\n".join([OK, "successes:", "0 skipped", "skip_count=0", SUMMARY]),
               ["storage::round_trip"])

    def test_no_empty_or_duplicate_requirements(self):
        for names in [[], ["a", "a"]]:
            with self.subTest(names=names), self.assertRaises(ValueError):
                verify("", names)


if __name__ == "__main__":
    unittest.main()
