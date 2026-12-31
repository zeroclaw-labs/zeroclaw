"""Offline controls for matching and incomplete benchmark pairs."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from scripts.aggregate_benchmark import generate_benchmark, generate_markdown


SCRIPTS_ROOT = Path(__file__).resolve().parents[1]


class BenchmarkEvidenceTests(unittest.TestCase):
    def test_only_matching_completed_pairs_get_a_delta(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for arm in ("with_skill", "without_skill"):
                for n in (1, 2, 3):
                    run = root / "eval-0" / arm / f"run-{n}"
                    run.mkdir(parents=True)
                    (run / "grading.json").write_text(json.dumps({"summary": {"pass_rate": 1}}))
            report = generate_benchmark(root)
            self.assertEqual(report["metadata"]["runs_per_configuration"], 3)
            self.assertEqual(report["run_summary"]["delta"]["pass_rate"], "+0.00")
            (root / "eval-0/with_skill/run-2/grading.json").unlink()
            (root / "eval-0/with_skill/run-3/grading.json").write_text("{}")
            report = generate_benchmark(root)
            self.assertEqual(report["metadata"]["run_counts"]["with_skill"],
                             {"attempted": 3, "graded": 1, "missing": 2})
            self.assertIsNone(report["metadata"]["runs_per_configuration"])
            self.assertNotIn("delta", report["run_summary"])
            self.assertIn("3 attempted, 1 graded, 2 missing", generate_markdown(report))

    def test_equal_counts_with_different_run_ids_are_unpaired(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for arm, n in (("with_skill", 1), ("without_skill", 2)):
                run = root / "eval-0" / arm / f"run-{n}"
                run.mkdir(parents=True)
                (run / "grading.json").write_text('{"summary":{"pass_rate":1}}')
            report = generate_benchmark(root)
            self.assertFalse(report["metadata"]["complete"])
            self.assertNotIn("delta", report["run_summary"])

    def test_ungraded_arm_is_visible_in_saved_cli_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for arm in ("with_skill", "without_skill"):
                (root / "eval-0" / arm).mkdir(parents=True)
            (root / "eval-0/without_skill/grading.json").write_text('{"summary":{"pass_rate":1}}')
            proc = subprocess.run([sys.executable, "-m", "scripts.aggregate_benchmark", tmp],
                                  cwd=SCRIPTS_ROOT, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 2, proc.stderr)
            report = json.loads((root / "benchmark.json").read_text())
            self.assertEqual(report["metadata"]["run_counts"]["with_skill"]["graded"], 0)
            self.assertNotIn("pass_rate", report["run_summary"]["with_skill"])
            self.assertIn("Incomplete grades", (root / "benchmark.md").read_text())


if __name__ == "__main__":
    unittest.main()
