#!/usr/bin/env python3
"""Tests for mutants_report.py. No cargo, no network."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import mutants_report as report  # noqa: E402
from mutants_report import Report  # noqa: E402

MISSED = "crates/example/src/reader.rs:375:50: replace || with && in matches_filter"


class ShardFor(unittest.TestCase):
    def test_a_change_inside_the_budget_is_not_sampled(self) -> None:
        self.assertIsNone(report.shard_for(0, 40))
        self.assertIsNone(report.shard_for(40, 40))

    def test_a_larger_change_gets_one_shard_near_the_budget(self) -> None:
        self.assertEqual(report.shard_for(41, 40), "0/2")
        self.assertEqual(report.shard_for(400, 40), "0/10")
        self.assertEqual(report.shard_for(401, 40), "0/11")

    def test_a_budget_below_one_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            report.shard_for(10, 0)


class ReadOutcomes(unittest.TestCase):
    def test_reads_each_outcome_file_and_tolerates_missing_ones(self) -> None:
        with tempfile.TemporaryDirectory() as scratch:
            out = Path(scratch)
            (out / "missed.txt").write_text(MISSED + "\n\n")
            (out / "caught.txt").write_text("a\nb\n")
            outcomes = report.read_outcomes(out)
        self.assertEqual(outcomes["missed"], [MISSED])
        self.assertEqual(outcomes["caught"], ["a", "b"])
        self.assertEqual(outcomes["timeout"], [])
        self.assertEqual(outcomes["unviable"], [])


class Render(unittest.TestCase):
    def filled(self, **overrides: object) -> Report:
        result = Report(listed=16, status=report.SOME_MISSED)
        result.outcomes = {
            "caught": ["c"] * 7,
            "missed": [MISSED],
            "timeout": [],
            "unviable": ["u"] * 8,
        }
        for name, value in overrides.items():
            setattr(result, name, value)
        return result

    def test_no_mutants(self) -> None:
        text = report.render(Report(listed=0), "HEAD^1")
        self.assertIn("No mutants in the lines changed against `HEAD^1`.", text)
        self.assertNotIn("| Outcome |", text)

    def test_counts_and_the_missed_mutant_are_listed(self) -> None:
        text = report.render(self.filled(), "HEAD^1")
        self.assertIn("16 of 16 mutants", text)
        self.assertIn("| caught | 7 |", text)
        self.assertIn("| missed | 1 |", text)
        self.assertIn("| unviable | 8 |", text)
        self.assertIn("### Not caught by any test", text)
        self.assertIn(f"- `{MISSED}`", text)
        self.assertNotIn("### Timed out", text)

    def test_sampling_and_the_time_limit_are_stated(self) -> None:
        text = report.render(self.filled(listed=90, shard="0/3", stopped_at_limit=True), "HEAD^1")
        self.assertIn("16 of 90 mutants", text)
        self.assertIn("shard `0/3`", text)
        self.assertIn("stopped at its time limit", text)

    def test_a_failing_baseline_reports_no_counts(self) -> None:
        text = report.render(Report(listed=5, status=report.BASELINE_FAILED), "HEAD^1")
        self.assertIn("fail before any mutant is applied", text)
        self.assertNotIn("| Outcome |", text)

    def test_a_long_list_is_cut_with_a_count(self) -> None:
        many = self.filled()
        many.outcomes["missed"] = [f"m{index}" for index in range(report.MAX_LISTED + 3)]
        text = report.render(many, "HEAD^1")
        self.assertIn(f"- `m{report.MAX_LISTED - 1}`", text)
        self.assertNotIn(f"- `m{report.MAX_LISTED}`", text)
        self.assertIn("and 3 more in `missed.txt`", text)


class Statuses(unittest.TestCase):
    def test_missed_timeout_and_baseline_statuses_are_reports_not_tool_errors(self) -> None:
        self.assertEqual(report.REPORTED, {0, 2, 3, 4})
        self.assertNotIn(1, report.REPORTED)


if __name__ == "__main__":
    unittest.main()
