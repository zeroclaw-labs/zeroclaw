"""Offline checks for the Scoop manifest handoff."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import scoop_publish


ROOT = Path(__file__).resolve().parents[2]


def manifest(version):
    data = json.loads((ROOT / "dist/scoop/zeroclaw.json").read_text())
    data["version"] = version
    template = data["autoupdate"]["architecture"]["64bit"]["url"]
    payload = data["architecture"]["64bit"]
    payload["url"] = template.replace("$version", version)
    payload["hash"] = "a" * 64
    return data


class ScoopPublishTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.candidate = Path(tmp.name) / "candidate.json"
        self.current = Path(tmp.name) / "bucket" / "zeroclaw.json"
        self.candidate.write_text(json.dumps(manifest("0.9.10")))

    def test_first_publication_and_numeric_upgrade(self):
        self.candidate.write_text(json.dumps(manifest("0.9.9")))
        scoop_publish.update(self.candidate, self.current)
        self.assertEqual(self.current.read_bytes(), self.candidate.read_bytes())
        self.candidate.write_text(json.dumps(manifest("0.9.10")))
        scoop_publish.update(self.candidate, self.current)
        self.assertEqual(self.current.read_bytes(), self.candidate.read_bytes())

    def test_equivalent_retry_preserves_unrelated_metadata_and_formatting(self):
        existing = manifest("0.9.10")
        existing["architecture"]["64bit"]["hash"] = "A" * 64
        existing["description"] = "Maintained in the bucket"
        original = json.dumps(existing, indent=4)
        self.current.parent.mkdir()
        self.current.write_text(original)
        scoop_publish.update(self.candidate, self.current)
        self.assertEqual(self.current.read_text(), original)

    def assert_rejected(self, current, reason):
        self.current.parent.mkdir(exist_ok=True)
        self.current.write_text(current)
        with self.assertRaisesRegex(ValueError, reason):
            scoop_publish.update(self.candidate, self.current)
        self.assertEqual(self.current.read_text(), current)

    def test_stale_retry_refuses_downgrade(self):
        self.candidate.write_text(json.dumps(manifest("0.9.9")))
        for version in ("0.9.10", "0.10.0", "1.0.0"):
            with self.subTest(version=version):
                self.assert_rejected(json.dumps(manifest(version)), "downgrade")

    def test_same_version_payload_conflicts(self):
        for field, value in (("hash", "b" * 64), ("url", "https://example.test/other.zip")):
            with self.subTest(field=field):
                existing = manifest("0.9.10")
                existing["architecture"]["64bit"][field] = value
                self.assert_rejected(json.dumps(existing), "Conflicting")

    def test_concurrent_bucket_advance_refuses_the_losing_push(self):
        # Use only local clones. Both writers pass the version guard against
        # the original bucket, then the newer writer wins the race.
        root = self.candidate.parent
        env = {"PATH": os.environ["PATH"], "HOME": str(root),
               "GIT_CONFIG_NOSYSTEM": "1", "GIT_ALLOW_PROTOCOL": "file"}

        def git(folder, *args, check=True):
            return subprocess.run(
                ["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid", *args],
                cwd=folder, env=env, check=check, capture_output=True, timeout=10,
            )

        def prepare(folder, version):
            path = Path("bucket/zeroclaw.json")
            self.candidate.write_text(json.dumps(manifest(version)))
            scoop_publish.update(self.candidate, folder / path)
            git(folder, "add", str(path))
            git(folder, "commit", "-m", version)

        git(root, "init", "--bare", "--initial-branch=fixture", "remote")
        git(root, "clone", "remote", "publisher")
        first = root / "publisher"
        prepare(first, "0.9.9")
        git(first, "push", "origin", "HEAD")
        git(root, "clone", "remote", "other")
        prepare(first, "0.9.10")
        prepare(root / "other", "0.10.0")
        git(root / "other", "push", "origin", "HEAD")
        self.assertNotEqual(git(first, "push", "origin", "HEAD", check=False).returncode, 0)
        live = git(root / "remote", "show", "HEAD:bucket/zeroclaw.json").stdout
        self.assertEqual(json.loads(live)["version"], "0.10.0")
        git(root, "clone", "remote", "retry")
        retry = root / "retry/bucket/zeroclaw.json"
        self.candidate.write_text(json.dumps(manifest("0.9.10")))
        with self.assertRaisesRegex(ValueError, "downgrade"):
            scoop_publish.update(self.candidate, retry)
        self.assertEqual(retry.read_bytes(), live)

    def test_invalid_bucket_is_never_treated_as_a_first_publication(self):
        old = manifest("0.9.9")
        invalid_url = manifest("0.9.9")
        invalid_url["architecture"]["64bit"]["url"] = "http://example.test/old.zip"
        for value in ("", "{", "null", "{}", '{"version":"1.0.0","version":"0.9.9"}',
                      json.dumps(invalid_url),
                      json.dumps(dict(old, version=9)), json.dumps(dict(old, version="0.9.9-beta")),
                      json.dumps(dict(old, architecture={"64bit": {"url": "https://example.test/a", "hash": ""}}))):
            with self.subTest(value=value):
                self.assert_rejected(value, "Invalid|Duplicate")

    def test_symlink_is_not_a_missing_manifest(self):
        self.current.parent.mkdir()
        elsewhere = self.current.parent.parent / "elsewhere"
        self.current.symlink_to(elsewhere)
        with self.assertRaisesRegex(ValueError, "symlink"):
            scoop_publish.update(self.candidate, self.current)
        self.assertFalse(elsewhere.exists())

    def test_guard_runs_in_real_push_step_after_fresh_clone(self):
        workflow = (ROOT / ".github/workflows/pub-scoop.yml").read_text()
        push = workflow.split("      - name: Push to Scoop bucket\n", 1)[1]
        self.assertIn("if: inputs.dry_run == false", push)
        self.assertIn("set -euo pipefail", push)
        guard = 'python3 -I scripts/github/scoop_publish.py "$MANIFEST_FILE" "$tmp_dir/bucket/bucket/zeroclaw.json"'
        self.assertLess(push.index("git clone --depth=1"), push.index(guard))
        self.assertLess(push.index(guard), push.index("git add bucket/zeroclaw.json"))
        no_change = push.index("git diff --cached --quiet && {")
        self.assertLess(push.index("git add bucket/zeroclaw.json"), no_change)
        self.assertIn("exit 0", push[no_change:push.index("git commit -m")])
        self.assertNotIn('cp "$MANIFEST_FILE"', push)
        self.assertIn("git push origin HEAD\n", push)
        self.assertNotIn("--force", push)


if __name__ == "__main__":
    unittest.main()
