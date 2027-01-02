"""Exercise the CLI signing boundary without a keychain or Apple account."""

from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import plistlib
import re
import secrets
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import sign_macos_cli as cli


class SigningTest(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.env = {name: secrets.token_hex(16) for name in cli.SIGNING + cli.NOTARY}
        self.env.update(APPLE_TEAM_ID="TEST123456", APPLE_CERTIFICATE_PASSWORD="")
        for name in cli.BINARIES:
            (self.root / name).write_bytes(b"input")
        self.calls = []
        self.status = "Accepted"
        self.fail = None

    def invoke(self, args, **kwargs):
        self.assertFalse(set(self.env).intersection(os.environ))
        self.assertTrue(kwargs["capture_output"])
        self.assertTrue(kwargs["check"])
        self.calls.append(args[:2])
        if args[:2] == ("security", "create-keychain"):
            self.scratch = args[-1].parent
        if args[:2] == self.fail:
            raise subprocess.CalledProcessError(1, args, stderr=self.env["APPLE_PASSWORD"])
        if args[:2] == ("codesign", "--force"):
            binary = args[-1]
            self.assertTrue(os.access(binary, os.X_OK))
            self.assertIn("--timestamp", args)
            self.assertEqual(args[args.index("--options") + 1], "runtime")
            self.assertEqual("--entitlements" in args, binary.name == "zeroclaw")
            if "--entitlements" in args:
                plist = plistlib.loads(args[args.index("--entitlements") + 1].read_bytes())
                self.assertEqual(plist, {"com.apple.security.cs.allow-unsigned-executable-memory": True})
            binary.write_bytes(b"signed")
        if args[:2] == ("codesign", "--verify"):
            requirement = args[args.index("-R") + 1]
            self.assertTrue(requirement.startswith("=anchor apple generic and "))
            self.assertIn(self.env["APPLE_TEAM_ID"], requirement)
            self.assertEqual(args[-1].read_bytes(), b"signed")
        if args[:2] == ("security", "import"):
            self.assertEqual(args[args.index("-P") + 1], "")
        if args[0] == "xcrun":
            self.assertEqual(args[1:3], ("notarytool", "submit"))
            self.assertIn("--wait", args)
            self.assertEqual(self.calls.count(("codesign", "--verify")), 3)
            self.assertIn(("security", "delete-keychain"), self.calls)
            with zipfile.ZipFile(args[3]) as archive:
                self.assertEqual(set(archive.namelist()), {"zeroclaw", "zerocode", "zerorelay"})
                for name in archive.namelist():
                    self.assertEqual(archive.read(name), b"signed")
            return subprocess.CompletedProcess(args, 0, json.dumps({"status": self.status}))
        return subprocess.CompletedProcess(args, 0, b"")

    def execute(self):
        with patch.dict(os.environ, self.env, clear=True), \
                patch.object(subprocess, "run", side_effect=self.invoke), redirect_stdout(io.StringIO()):
            cli.main(self.root)

    def test_accepted(self):
        self.execute()
        self.assertEqual(self.calls[-1], ("xcrun", "notarytool"))
        self.assertFalse(self.scratch.exists())

    def test_rejection_even_on_zero_exit(self):
        self.status = "Invalid"
        with self.assertRaisesRegex(RuntimeError, "did not accept"):
            self.execute()

    def test_key_cleanup_and_redaction_on_failure(self):
        for failure in [("security", "import"), ("codesign", "--force"), ("codesign", "--verify")]:
            with self.subTest(failure=failure):
                self.fail = failure
                with self.assertRaises(RuntimeError) as caught:
                    self.execute()
                self.assertEqual(self.calls[-1], ("security", "delete-keychain"))
                self.assertNotIn(("xcrun", "notarytool"), self.calls)
                self.assertFalse(self.scratch.exists())
                for secret in filter(None, self.env.values()):
                    self.assertNotIn(secret, str(caught.exception))

    def test_missing_credentials_or_companion(self):
        with patch.dict(self.env, APPLE_ID=""):
            with self.assertRaisesRegex(RuntimeError, "APPLE_ID"):
                self.execute()
        (self.root / "zerocode").unlink()
        with self.assertRaisesRegex(RuntimeError, "zerocode"):
            self.execute()
        self.assertEqual(self.calls, [])

    def test_only_final_archives_reach_smoke_and_publish(self):
        workflow = Path(__file__).resolve().parents[2] / ".github/workflows/release-stable-manual.yml"
        text = workflow.read_text()
        def job_body(name):
            return re.split(r"^  [a-zA-Z0-9_-]+:$", text.split(f"\n  {name}:\n", 1)[1],
                            maxsplit=1, flags=re.MULTILINE)[0]

        build = job_body("build")
        signing = job_body("sign-macos-cli")
        self.assertNotIn("secrets.APPLE_", build)
        self.assertIn("if: runner.os != 'macOS'\n        with:\n          name: zeroclaw-", build)
        self.assertIn("target: [aarch64-apple-darwin, x86_64-apple-darwin]", signing)
        self.assertIn("name: macos-input-", signing)
        self.assertLess(signing.index("sign_macos_cli.py"), signing.index("package_release_archive.sh"))
        self.assertLess(signing.index("package_release_archive.sh"), signing.index("name: zeroclaw-"))
        for job in ["plugin-smoke", "publish"]:
            needs = job_body(job).split("    needs: ")[1].splitlines()[0]
            self.assertIn("sign-macos-cli", needs)


if __name__ == "__main__":
    unittest.main()
