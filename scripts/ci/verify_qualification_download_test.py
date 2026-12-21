"""Normal-profile smoke retry controls. All payloads are inert test data."""

from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
from types import SimpleNamespace
import unittest
import zipfile

from verify_release_archive import digest_file, manifest, verify


WORKFLOWS = Path(__file__).resolve().parents[2] / ".github/workflows"


class WorkflowCompletion(unittest.TestCase):
    def test_retries_preserve_prior_artifacts_and_single_download_layout(self):
        child = (WORKFLOWS / "cross-platform-target.yml").read_text(encoding="utf-8")
        parent = (WORKFLOWS / "cross-platform-build-manual.yml").read_text(encoding="utf-8")
        suffix = "${{ github.run_attempt != '1' && format('-attempt-{0}', github.run_attempt) || '' }}"
        self.assertIn("RETRY_SUFFIX: " + suffix, child)
        self.assertEqual(child.count("${{ env.RETRY_SUFFIX }}"), 5)
        self.assertNotIn("overwrite: true", child)
        for name in ("web-dist", "plugin-smoke-packages"):
            self.assertIn("name: " + name + suffix, parent)
        self.assertEqual(child.count("merge-multiple: true"), 4)

    def test_rejected_caller_or_skipped_required_smoke_fails_the_target(self):
        child = (WORKFLOWS / "cross-platform-target.yml").read_text(encoding="utf-8")
        build = child.split("\n  build:\n", 1)[1].split("\n  plugin-smoke:\n", 1)[0]
        self.assertIn("github.event_name == 'workflow_dispatch' &&", build)
        self.assertIn("startsWith(github.workflow_ref, format('{0}/.github/workflows/"
                      "cross-platform-build-manual.yml@', github.repository)) &&", build)
        self.assertIn("(inputs.distribution == 'dist' || inputs.distribution == 'dist-broad')", build)
        rejection = child.split("\n  reject-incomplete:\n", 1)[1]
        self.assertIn("needs: [build, plugin-smoke]", rejection)
        condition = rejection.split("if: >-\n", 1)[1].split("\n    runs-on:", 1)[0]
        self.assertEqual(" ".join(condition.split()),
                         "always() && !cancelled() && (needs.build.result != 'success' || "
                         "(inputs.smoke_os != '' && needs.plugin-smoke.result != 'success'))")
        self.assertTrue(rejection.rstrip().endswith("\n          exit 1"))
        self.assertNotIn("continue-on-error", child)

    def test_normal_completion_checks_each_role_and_rejects_skips(self):
        parent = (WORKFLOWS / "cross-platform-build-manual.yml").read_text(encoding="utf-8")
        gate = parent.split("\n  normal-complete:\n", 1)[1].split("\n  stable-gnu-web:\n", 1)[0]
        self.assertIn("needs: [release-tool-smoke, web, plugin-smoke-packages, build]", gate)
        self.assertIn("if: ${{ always() && !cancelled() && inputs.qualification_profile == "
                      "'normal' && !inputs.release_tools_only }}", gate)
        roles = {"TOOLS": "release-tool-smoke", "WEB": "web",
                 "FIXTURES": "plugin-smoke-packages", "TARGETS": "build"}
        for field, job in roles.items():
            self.assertIn(field + ": ${{ needs." + job + ".result }}", gate)
        self.assertNotIn("continue-on-error", gate)
        body = gate.split("        run: |\n", 1)[1]
        for field in roles:
            for status in ("success", "", "skipped", "cancelled", "failure"):
                with self.subTest(field=field, status=status):
                    env = dict(os.environ, **dict.fromkeys(roles, "success"))
                    env[field] = status
                    result = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-c", body],
                                            env=env, capture_output=True, timeout=10)
                    self.assertEqual(result.returncode, 0 if status == "success" else 1)


class QualificationDownload(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        download = self.root / "qualification-download"
        download.mkdir()
        self.upload = download / "download.zip"
        self.env = dict(os.environ, RUNNER_TEMP=temp.name, GITHUB_RUN_ID="101",
                        GITHUB_SHA="a" * 40, GITHUB_RUN_ATTEMPT="2", ARCHIVE_ID="39",
                        PRODUCER_ATTEMPT="1", DISTRIBUTION="dist",
                        GITHUB_OUTPUT=str(self.root / "outputs"))

    def fixture(self, windows=False, corrupt_receipt=False):
        target = "x86_64-pc-windows-msvc" if windows else "aarch64-unknown-linux-gnu"
        self.env.update(TARGET=target, RUNNER_OS="Windows" if windows else "Linux")
        main = self.root / ("zeroclaw.exe" if windows else "zeroclaw")
        main.write_bytes(b"test payload")
        web = self.root / "web/dist"
        web.mkdir(parents=True)
        (web / "index.html").write_bytes(b"dashboard")
        archive = self.root / ("zeroclaw-" + target + (".zip" if windows else ".tar.gz"))
        if windows:
            with zipfile.ZipFile(archive, "w") as z:
                z.write(main, main.name)
                z.write(web / "index.html", "web/dist/index.html")
        else:
            with tarfile.open(archive, "w:gz") as t:
                t.add(main, main.name)
                t.add(web, "web/dist")
        inputs, validation = self.root / "input.json", self.root / "validation.json"
        manifest(SimpleNamespace(binary=main, companion=[], web_dist=web, target=target,
                                 source=self.env["GITHUB_SHA"], run=101, attempt=1,
                                 features="fixture", output=inputs))
        with redirect_stdout(io.StringIO()):
            verify(SimpleNamespace(manifest=inputs, archive=archive, extract_dir=self.root / "old",
                                   expected_target=target, expected_source=self.env["GITHUB_SHA"],
                                   expected_run=101, expected_attempt=1, evidence=validation))
        if corrupt_receipt:
            validation.write_text("{}")
        with zipfile.ZipFile(self.upload, "w") as outer:
            outer.write(archive, archive.name)
            outer.write(inputs, "archive-evidence/input-manifest.json")
            outer.write(validation, "archive-evidence/validation.json")
        self.env["ARCHIVE_SHA256"] = digest_file(self.upload)

    def consume(self, **changes):
        return subprocess.run(
            [sys.executable, "-B", str(Path(__file__).resolve().with_name("verify_qualification_download.py"))],
            cwd=self.root, env={**self.env, **changes}, capture_output=True, text=True, timeout=15,
        )

    def assert_success(self):
        result = self.consume()
        self.assertEqual(result.returncode, 0, result.stderr)
        info = json.loads((self.root / ("archive-producer-" + self.env["TARGET"] + ".json")).read_text())
        self.assertEqual(info["producer_attempt"], 1)
        self.assertEqual(info["consumer_attempt"], int(self.env["GITHUB_RUN_ATTEMPT"]))
        self.assertEqual(info["artifact_id"], 39)
        outputs = dict(line.split("=", 1) for line in (self.root / "outputs").read_text().splitlines())
        self.assertEqual(Path(outputs["binary"]).read_bytes(), b"test payload")
        self.assertEqual(digest_file(Path(outputs["archive"])), info["archive_sha256"])

    def test_retry_accepts_verified_retained_linux_archive(self):
        self.fixture()
        self.assert_success()

    def test_same_attempt_windows_archive(self):
        self.fixture(windows=True)
        self.env["GITHUB_RUN_ATTEMPT"] = "1"
        self.assert_success()

    def test_invalid_handoffs_never_expose_executable_paths(self):
        self.fixture()
        for key, value, diagnostic in (
            ("ARCHIVE_ID", "", "invalid producer identity"),
            ("ARCHIVE_ID", "39,40", "invalid producer identity"),
            ("ARCHIVE_SHA256", "", "artifact digest differs"),
            ("ARCHIVE_SHA256", "b" * 64, "artifact digest differs"),
            ("PRODUCER_ATTEMPT", "", "invalid producer identity"),
            ("PRODUCER_ATTEMPT", "0", "invalid producer identity"),
            ("PRODUCER_ATTEMPT", "2", "attempt identity differs"),
            ("PRODUCER_ATTEMPT", "3", "newer than the consumer"),
            ("GITHUB_RUN_ID", "102", "run identity differs"),
            ("GITHUB_SHA", "b" * 40, "source identity differs"),
            ("TARGET", "x86_64-unknown-linux-gnu", "missing or duplicate"),
            ("DISTRIBUTION", "dist-broad", "invalid standard distribution"),
        ):
            with self.subTest(key=key, value=value):
                result = self.consume(**{key: value})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(diagnostic, result.stderr)
                self.assertFalse((self.root / "outputs").exists())

    def test_inconsistent_producer_record(self):
        self.fixture(corrupt_receipt=True)
        result = self.consume()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("native verification differs", result.stderr)
        self.assertFalse((self.root / "outputs").exists())


if __name__ == "__main__":
    unittest.main()
