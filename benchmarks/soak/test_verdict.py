#!/usr/bin/env python3
"""Tests for verdict.py."""

import unittest

from verdict import parse, verdict


def series(minutes=600, rss=lambda m: 50_000, fds=lambda m: 40,
           ok=lambda m: 100 * m, failed=lambda m: 0, **classes):
    """A run of a healthy `get` class; `classes` adds others as (ok, failed)."""
    classes = {"get": (ok, failed), **classes}
    return [
        (60 * m, rss(m), fds(m), {k: (o(m), f(m)) for k, (o, f) in classes.items()})
        for m in range(1, minutes + 1)
    ]


class Verdict(unittest.TestCase):
    def assert_fails(self, rows, word, log=""):
        reasons = verdict(rows, log)
        self.assertTrue(any(word in r for r in reasons), reasons)

    def test_a_level_run_passes(self):
        self.assertEqual(verdict(series(), "started\n"), [])

    def test_growth_during_warm_up_is_allowed(self):
        self.assertEqual(verdict(series(rss=lambda m: min(m, 30) * 1000), ""), [])

    def test_memory_that_keeps_growing_fails(self):
        self.assert_fails(series(rss=lambda m: 50_000 + 40 * m), "memory")

    def test_noise_spikes_on_level_memory_pass(self):
        rss = lambda m: 60_000 if m % 97 == 0 else 50_000
        self.assertEqual(verdict(series(rss=rss), ""), [])

    def test_leaking_descriptors_fail(self):
        self.assert_fails(series(fds=lambda m: 40 + m // 20), "descriptors")

    def test_a_stalled_load_fails(self):
        self.assert_fails(series(ok=lambda m: 100 * min(m, 300)), "no successful request")

    def test_too_many_failures_fail(self):
        self.assert_fails(series(failed=lambda m: 2 * m), "failed")

    def test_one_class_failing_every_time_fails_beside_a_busy_one(self):
        rows = series(
            ok=lambda m: 100_000 * m,
            upload=(lambda m: 0, lambda m: 24 * m),
        )
        self.assert_fails(rows, "upload")

    def test_a_panic_fails(self):
        self.assert_fails(series(), "panic", log="thread 'x' panicked at src\n")

    def test_samples_are_read_by_column_name(self):
        lines = ["seconds,rss_kb,fds,get_ok,get_failed", "60,100,7,5,1"]
        self.assertEqual(parse(lines), [(60, 100, 7, {"get": (5, 1)})])

    def test_too_short_a_run_fails(self):
        self.assert_fails(series(minutes=3), "too short")


if __name__ == "__main__":
    unittest.main()
