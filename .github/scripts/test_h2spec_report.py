#!/usr/bin/env python3
"""Tests for h2spec_report.py."""

import pathlib
import subprocess
import sys
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).with_name("h2spec_report.py")
URL = "https://example.invalid/issues/1"


def report(*cases):
    """An h2spec-shaped JUnit file. Each case is (name, failed)."""
    body = "".join(
        f'<testcase package="http2/1" classname="{name}">'
        # h2spec writes opaque frame bytes into the XML, NULs included.
        + ('<failure>got h2spec\x00\x00</failure>' if failed else "")
        + "</testcase>"
        for name, failed in cases
    )
    return f"<testsuites><testsuite>{body}</testsuite></testsuites>"


class H2specReport(unittest.TestCase):
    def run_script(self, xml, expected):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            (root / "report.xml").write_text(xml, encoding="utf-8")
            (root / "expected.txt").write_text(expected, encoding="utf-8")
            return subprocess.run(
                [sys.executable, SCRIPT, root / "report.xml", root / "expected.txt"],
                capture_output=True,
                text=True,
            )

    def assert_exit(self, code, xml, expected=""):
        done = self.run_script(xml, expected)
        self.assertEqual(done.returncode, code, done.stdout + done.stderr)

    def test_listed_failures_and_passes_are_clean(self):
        self.assert_exit(
            0,
            report(("a", True), ("b", False)),
            f"# comment\n\nhttp2/1 :: a  # {URL}\n",
        )

    def test_an_unlisted_failure_fails(self):
        self.assert_exit(1, report(("a", True)))

    def test_a_listed_case_that_passes_fails(self):
        self.assert_exit(1, report(("a", False)), f"http2/1 :: a  # {URL}\n")

    def test_a_flaky_case_may_pass_or_fail(self):
        line = f"http2/1 :: a  # flaky {URL}\n"
        self.assert_exit(0, report(("a", False)), line)
        self.assert_exit(0, report(("a", True)), line)

    def test_a_flaky_case_missing_from_the_report_fails(self):
        self.assert_exit(1, report(("a", False)), f"http2/1 :: typo  # flaky {URL}\n")

    def test_a_line_without_an_upstream_link_fails(self):
        self.assert_exit(1, report(("a", True)), "http2/1 :: a\n")

    def test_an_empty_report_fails(self):
        self.assert_exit(1, report())


if __name__ == "__main__":
    unittest.main()
