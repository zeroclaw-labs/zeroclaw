"""Offline rehearsal of the macOS trial's producer, join and timing checks."""

import io
import json
import os
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

import macos_sidecar as trial


class SidecarTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(tmp.name)
        trial.DASHBOARD.mkdir(parents=True)
        (trial.DASHBOARD / "index.html").write_text("dashboard")
        self.context = dict(source="a" * 40, run=91, attempt=2,
                            dashboard=trial.dashboard_digest(trial.DASHBOARD))
        self.env = patch.dict(os.environ, RUNNER_TEMP=tmp.name)
        self.env.start()
        self.addCleanup(self.env.stop)
        self.receipts = {}
        for job, (target, _) in trial.SLICES.items():
            path = Path("slices", job, f"zeroclaw-{target}")
            path.parent.mkdir(parents=True)
            path.write_text(target)
            self.receipts[job] = trial.slice_receipt(self.context, job, path)

    def test_dashboard_matches_the_uploaded_tree_and_requires_a_real_index(self):
        root = trial.DASHBOARD
        (root / ".cache").mkdir()
        (root / ".cache" / "metadata").write_text("excluded")
        (root / ".hidden").touch()
        self.assertEqual(trial.dashboard_digest(root), self.context["dashboard"])
        (root / "empty.css").touch()
        self.assertNotEqual(trial.dashboard_digest(root), self.context["dashboard"])
        (root / "index.html").write_bytes(b"")
        with self.assertRaises(ValueError):
            trial.dashboard_digest(root)

    def test_receipts_bind_the_two_downloads_before_lipo_create(self):
        with patch.object(trial, "check_arch"), patch.object(trial.subprocess, "run") as run:
            for key in self.receipts["intel"]:
                with self.subTest(key=key):
                    stale = dict(self.receipts["intel"], **{key: "different"})
                    with self.assertRaises(ValueError):
                        trial.join(self.context, dict(self.receipts, intel=stale))
            path, = Path("slices/intel").iterdir()
            path.write_text("changed")
            with self.assertRaises(ValueError):
                trial.join(self.context, self.receipts)
            run.assert_not_called()

    def test_wrong_architecture_never_reaches_merge(self):
        with patch.object(trial.subprocess, "check_output", return_value="x86_64"), \
                patch.object(trial.subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, "architecture"):
                trial.join(self.context, self.receipts)
            run.assert_not_called()

    def test_join_checks_the_universal_kernel_then_smokes(self):
        def invoke(args, **kwargs):
            self.assertTrue(kwargs["check"])
            if args[0] == "lipo":
                self.assertEqual(args[1], "-create")
                self.assertEqual([str(p) for p in args[2:4]], [
                    "slices/arm/zeroclaw-aarch64-apple-darwin",
                    "slices/intel/zeroclaw-x86_64-apple-darwin",
                ])
                args[-1].write_text("joined")
            else:
                self.assertEqual(args[:2], ["bash", "scripts/desktop/smoke-dashboard.sh"])
                self.assertEqual(args[2].name, "zeroclaw-universal-apple-darwin")

        with patch.object(trial.subprocess, "check_output",
                          side_effect=["arm64", "x86_64", "x86_64 arm64"]) as lipo, \
                patch.object(trial.subprocess, "run", side_effect=invoke) as run:
            trial.join(self.context, self.receipts)
            self.assertEqual(lipo.call_count, 3)
            self.assertEqual(run.call_count, 2)

    def test_dashboard_mismatch_stops_before_compile(self):
        (trial.DASHBOARD / "asset.js").write_text("extra")
        with patch.object(trial.subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, "dashboard"):
                trial.build(self.context, "arm")
            run.assert_not_called()

    def test_stale_web_attempt_rejected_on_retry(self):
        stale = dict(self.context, producer="web", attempt=1)
        with patch.dict(os.environ, WEB_RECEIPT=json.dumps(stale)), \
                patch.object(trial, "identity", return_value=dict(self.context)), \
                patch.object(trial, "build") as build:
            with self.assertRaisesRegex(ValueError, "attempt"):
                trial.main("build")
            build.assert_not_called()

    def measurements(self, job):
        rows = []
        for key in (("arm", "intel") if job == "serial" else (job,)):
            target = trial.SLICES[key][0]
            rows.append(dict(target=target, phase="resolve", wall_ms=100, cpu_ms=120, maxrss_bytes=None))
            rows.append(dict(target=target, phase="compile", wall_ms=2500, cpu_ms=6500,
                             maxrss_bytes=3 * 2**20, html=f"{job}-{target}.html", sha256="d" * 64))
        return dict(self.context, producer=job, rows=rows)

    def test_serial_and_parallel_use_same_desktop_recipe(self):
        def prepare(*args, **kwargs):
            root = trial.timings_dir()
            rows = self.measurements(job)["rows"]
            for row in rows:
                if row["phase"] == "compile":
                    path = root / row["html"]
                    path.write_text(row["target"])
                    row["sha256"] = trial.digest(path)
            (root / "phases.jsonl").write_text("".join(json.dumps(row) + "\n" for row in rows))

        with patch.object(trial, "smoke"), patch.object(trial, "check_arch"), \
                patch.object(trial, "output") as output, patch.object(trial.subprocess, "run", side_effect=prepare) as run:
            trial.BIN.mkdir(parents=True)
            for job, target in (("arm", "aarch64-apple-darwin"), ("intel", "x86_64-apple-darwin"),
                                ("serial", "universal-apple-darwin")):
                os.environ["RUNNER_TEMP"] = str(Path.cwd() / job)
                Path(job).mkdir()
                (trial.BIN / f"zeroclaw-{target}").write_text(target)
                trial.build(self.context, job)
                args, kwargs = run.call_args
                self.assertEqual(args[0], ["bash", "scripts/desktop/prepare-kernel.sh", "--target", target,
                                           "--distribution", "dist", "--features", "embedded-web",
                                           "--trial-timings"])
                self.assertEqual(kwargs["env"]["CARGO_PROFILE"], "release")
                self.assertEqual(kwargs["env"]["ZEROCLAW_KERNEL_PATH"], "")
                summary = (trial.timings_dir() / "timings.json").read_text().strip()
                output.assert_called_with("timings", summary)
                self.assertEqual(json.loads(summary)["producer"], job)

    def test_separate_phase_metrics_and_both_serial_html_reports(self):
        root = trial.timings_dir()
        root.mkdir()
        html = Path("target/cargo-timings/cargo-timing.html")
        html.parent.mkdir(parents=True)
        os.environ["GITHUB_JOB"] = "serial"
        usage = SimpleNamespace(ru_utime=2.0, ru_stime=0.5, ru_maxrss=42)
        with patch.object(trial.subprocess, "run") as run, \
                patch.dict(trial.sys.modules, resource=Mock(getrusage=Mock(return_value=usage))), \
                patch.object(trial.sys, "platform", "darwin"):
            def cargo(argv):
                if argv[1] == "build":
                    target = argv[argv.index("--target") + 1]
                    if target == trial.SLICES["arm"][0]:
                        report = html.with_name("cargo-timing-1.html")
                        report.write_text(target)
                        html.symlink_to(report.name)
                    else:
                        html.write_text(target)
                return SimpleNamespace(returncode=0)

            run.side_effect = cargo
            for target, _ in trial.SLICES.values():
                for action in ("run", "build"):
                    cmd = ["cargo", action, "--locked", "--target", target]
                    with patch.object(trial.time, "monotonic_ns", side_effect=[100, 5_000_100]):
                        trial.measure(cmd)
                    run.assert_called_with(cmd if action == "run" else cmd + ["--timings"])
                self.assertEqual((root / f"serial-{target}.html").read_text(), target)
                self.assertFalse((root / f"serial-{target}.html").is_symlink())
                self.assertFalse(html.exists() or html.is_symlink())
        rows = [json.loads(line) for line in (root / "phases.jsonl").read_text().splitlines()]
        self.assertEqual([row["phase"] for row in rows], ["resolve", "compile"] * 2)
        for row in rows:
            self.assertEqual((row["wall_ms"], row["cpu_ms"], row["maxrss_bytes"]), (5, 2500, 42))

    def test_invalid_or_missing_phase_evidence_is_rejected(self):
        data = self.measurements("serial")
        rows = data["rows"]
        for bad in (dict(data, attempt=1), dict(data, producer="intel"), dict(data, dashboard="stale"),
                    dict(data, rows=rows[:-1]), dict(data, rows=rows + rows),
                    dict(data, rows=[dict(rows[0], cpu_ms=-1), *rows[1:]]),
                    dict(data, rows=[dict(rows[0], command="private"), *rows[1:]]),
                    dict(data, rows=[*rows[:-1], dict(rows[-1], html=rows[1]["html"])])):
            with self.assertRaises(ValueError):
                trial.timing_rows(self.context, "serial", bad)

    def test_failed_build_cannot_claim_an_earlier_report(self):
        root = trial.timings_dir()
        root.mkdir()
        os.environ["GITHUB_JOB"] = "arm"
        command = ["cargo", "build", "--target", "aarch64-apple-darwin"]
        html = Path("target/cargo-timings/cargo-timing.html")
        html.parent.mkdir(parents=True)
        with patch.dict(trial.sys.modules, resource=Mock()), \
                patch.object(trial.subprocess, "run", return_value=SimpleNamespace(returncode=7)) as run:
            html.write_text("earlier run")
            with self.assertRaisesRegex(ValueError, "Stale"):
                trial.measure(command)
            run.assert_not_called()
            html.unlink()
            with self.assertRaises(SystemExit) as error:
                trial.measure(command)
            self.assertEqual(error.exception.code, 7)
        self.assertEqual(list(root.iterdir()), [])

    def test_report_counts_parallel_work_once_for_time_and_twice_for_cost(self):
        def entry(name, start, end):
            return dict(name=name, head_sha=self.context["source"], run_id=91, run_attempt=2,
                        conclusion="success", started_at=f"2026-01-01T00:00:{start:02}Z",
                        completed_at=f"2026-01-01T00:00:{end:02}Z")

        jobs = [entry("Dashboard", 0, 1), entry("Arm slice", 2, 25), entry("Intel slice", 3, 16),
                entry("Join and smoke", 26, 30), entry("Serial control", 2, 41)]
        for job in jobs[1:3]:
            job["steps"] = [entry("Stage embedded kernel", 4, 14)]
        summary = io.StringIO()

        def run_report(attempt):
            receipt = dict(self.context, producer="web", attempt=attempt)
            current = {key: self.context[key] for key in ("source", "run", "attempt")}
            metrics = {f"{job.upper()}_TIMINGS": json.dumps(self.measurements(job))
                       for job in ("serial", "arm", "intel")}
            with patch.dict(os.environ, metrics, WEB_RECEIPT=json.dumps(receipt)), \
                    patch.object(trial, "identity", return_value=current), \
                    patch.object(trial.sys, "stdin", io.StringIO(json.dumps({"jobs": jobs}))), \
                    redirect_stdout(summary):
                trial.main("report")

        # Every API row says attempt 2, but a retained dashboard came from 1.
        with self.assertRaisesRegex(ValueError, "dashboard producer or attempt"):
            run_report(1)
        self.assertEqual(summary.getvalue(), "")
        run_report(2)
        self.assertIn("| Serial | 40 | 39 |", summary.getvalue())
        self.assertIn("| Parallel | 29 | 40 |", summary.getvalue())
        self.assertIn("Elapsed seconds saved: 11", summary.getvalue())
        self.assertIn("| serial | x86_64-apple-darwin | resolve | 0.100 | 0.120 | unavailable |", summary.getvalue())
        self.assertIn("| arm | aarch64-apple-darwin | compile | 2.500 | 6.500 | 3.0 |", summary.getvalue())
        self.assertEqual(summary.getvalue().count("| compile |"), 4)
        for bad in (jobs[:-1], jobs + [jobs[0]], jobs[:-1] + [dict(jobs[-1], run_attempt=1)]):
            with self.assertRaises(ValueError):
                trial.report(self.context, bad)


class WorkflowTest(unittest.TestCase):
    def test_read_only_manual_comparison(self):
        root = Path(__file__).resolve().parents[2]
        text = (root / ".github/workflows/macos-sidecar-trial.yml").read_text()
        self.assertEqual(text.split("\non:\n")[1].split("\npermissions:")[0].strip(), "workflow_dispatch:")
        self.assertNotIn(": write", text)
        self.assertNotIn("secrets.", text)
        self.assertEqual(text.count("runs-on: macos-15\n"), 4)
        self.assertIn("persist-credentials: false", text)
        self.assertIn("needs: [web, arm, intel]", text)
        report = text.split("\n  report:\n", 1)[1]
        self.assertIn("needs: [web, arm, intel, serial, join]", report)
        self.assertIn("sidecar-timings-${{ github.job }}-${{ github.run_id }}-${{ github.run_attempt }}", text)
        self.assertIn("sidecar-timings/timings.json", text)
        self.assertIn("sidecar-timings/*.html", text)
        for job in ("serial", "arm", "intel"):
            self.assertIn("needs." + job + ".outputs.timings", report)
        stable = (root / ".github/workflows/release-stable-manual.yml").read_text()
        self.assertNotIn("--trial-timings", stable)
        helper = (root / "scripts/desktop/prepare-kernel.sh").read_text()
        self.assertIn("TRIAL_TIMINGS=false", helper)
        self.assertIn("--trial-timings) TRIAL_TIMINGS=true", helper)
        self.assertIn("run_kernel_command cargo run --quiet --locked -p xtask --bin generate", helper)
        self.assertIn('run_kernel_command cargo build --locked --profile "$PROFILE" --bin zeroclaw', helper)
        self.assertIn("WEB_RECEIPT: ${{ needs.web.outputs.receipt }}", report)
        for job in ("arm", "intel", "web"):
            self.assertIn("artifact-ids: ${{ needs." + job + ".outputs.artifact }}", text)
            self.assertIn("${{ needs." + job + ".outputs.receipt }}", text)


if __name__ == "__main__":
    unittest.main()
