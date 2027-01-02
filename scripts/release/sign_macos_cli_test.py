"""Exercise the CLI signing boundary without a keychain or Apple account."""

from contextlib import redirect_stderr, redirect_stdout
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
        self.search_lists = []
        self.dry_runs = []
        self.original = b'    "/first keychain"\n    "/second"\n'

    def invoke(self, args, **kwargs):
        self.assertFalse(set(self.env).intersection(os.environ))
        self.assertTrue(kwargs["capture_output"])
        self.assertTrue(kwargs["check"])
        self.calls.append(args[:2])
        if args[:2] == ("security", "create-keychain"):
            self.scratch = args[-1].parent
        if args[:2] == self.fail:
            raise subprocess.CalledProcessError(1, args, stderr=self.env["APPLE_SIGNING_IDENTITY"].encode())
        if args[:2] == ("security", "list-keychains"):
            if "-s" not in args:
                return subprocess.CompletedProcess(args, 0, self.original)
            self.search_lists.append(args[5:])
        if args[:2] == ("security", "find-identity"):
            self.assertEqual(args[2:], ("-v", "-p", "codesigning", self.scratch / "signing.keychain-db"))
        if args[:2] == ("security", "set-key-partition-list"):
            self.assertEqual(args[args.index("-S") + 1], "apple-tool:,apple:,codesign:")
        if args[:2] == ("codesign", "--force"):
            binary = args[-1]
            keychain = self.scratch / "signing.keychain-db"
            self.assertEqual(args[args.index("--keychain") + 1], keychain)
            self.assertEqual(self.search_lists[-1], ("/first keychain", "/second", keychain))
            self.assertEqual(args[args.index("--sign") + 1], self.env["APPLE_SIGNING_IDENTITY"])
            self.assertTrue(os.access(binary, os.X_OK))
            self.assertIn("--timestamp", args)
            self.assertEqual(args[args.index("--options") + 1], "runtime")
            self.assertEqual("--entitlements" in args, binary.name == "zeroclaw")
            if "--entitlements" in args:
                plist = plistlib.loads(args[args.index("--entitlements") + 1].read_bytes())
                self.assertEqual(plist, {"com.apple.security.cs.allow-unsigned-executable-memory": True})
            if "--dryrun" in args:
                self.assertEqual(binary, self.scratch / "zeroclaw")
                self.assertEqual(binary.read_bytes(), b"probe")
                self.dry_runs.append(binary)
            else:
                self.assertEqual(binary.parent, self.root)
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

    def execute(self, *, preflight=False):
        with patch.dict(os.environ, self.env, clear=True), \
                patch.object(subprocess, "run", side_effect=self.invoke), redirect_stdout(io.StringIO()):
            cli.main(None if preflight else self.root)

    def test_accepted(self):
        self.execute()
        self.assertEqual(self.calls[-1], ("xcrun", "notarytool"))
        self.assertEqual(self.dry_runs, [])
        self.assertEqual(self.search_lists[-1], ("/first keychain", "/second"))
        self.assertFalse(self.scratch.exists())

    def test_preflight_signs_nothing_and_never_submits(self):
        for key in cli.NOTARY:
            self.env.pop(key)

        def copy(source, target):
            self.assertEqual(source, "/usr/bin/true")
            target.write_bytes(b"probe")

        with patch.object(cli.shutil, "copyfile", side_effect=copy):
            self.execute(preflight=True)
        self.assertEqual(len(self.dry_runs), 1)
        self.assertEqual(self.calls.count(("codesign", "--force")), 1)
        self.assertNotIn(("codesign", "--verify"), self.calls)
        self.assertNotIn(("xcrun", "notarytool"), self.calls)
        self.assertEqual(self.search_lists[-1], ("/first keychain", "/second"))
        self.assertEqual(self.calls[-1], ("security", "delete-keychain"))
        self.assertFalse(self.scratch.exists())

    def test_preflight_requires_an_identity_before_creating_a_keychain(self):
        with patch.dict(self.env, APPLE_SIGNING_IDENTITY="-"), \
                self.assertRaisesRegex(RuntimeError, "Developer ID"):
            self.execute(preflight=True)
        self.env.pop("APPLE_SIGNING_IDENTITY")
        with self.assertRaisesRegex(RuntimeError, "Missing or invalid APPLE_SIGNING_IDENTITY"):
            self.execute(preflight=True)
        self.assertEqual(self.calls, [])

    def test_preflight_failures_stop_and_restore_keychains(self):
        self.fail = ("codesign", "--force")
        with patch.object(cli.shutil, "copyfile", side_effect=lambda _, p: p.write_bytes(b"probe")), \
                self.assertRaisesRegex(RuntimeError, "codesign signing failed with exit 1"):
            self.execute(preflight=True)
        self.assertEqual(self.search_lists[-1], ("/first keychain", "/second"))
        self.assertEqual(self.calls[-1], ("security", "delete-keychain"))
        self.assertFalse(self.scratch.exists())

    def test_codesign_diagnostics_do_not_echo_tool_data(self):
        value = secrets.token_hex(24)
        for operation, native, public in [
            ("--force", b"no identity found", "codesign signing failed with exit 1 (identity not found)"),
            ("--verify", b"failed to satisfy", "codesign verification failed with exit 1 (signing requirement rejected)"),
            ("--force", b"unable to build chain\nerrSecInternalComponent",
             "codesign signing failed with exit 1 (certificate chain unavailable)"),
            ("--verify", b"unexpected", "codesign verification failed with exit 1 (unclassified)"),
        ]:
            error = subprocess.CalledProcessError(1, [value], stderr=value.encode() + native)
            with patch.object(subprocess, "run", side_effect=error), self.assertRaises(RuntimeError) as raised:
                cli.run("codesign", operation, value)
            self.assertEqual(str(raised.exception), public)
        with patch.object(subprocess, "run", side_effect=subprocess.TimeoutExpired([value], 120)), \
                self.assertRaises(RuntimeError) as raised:
            cli.run("codesign", "--force", value)
        self.assertEqual(str(raised.exception), "codesign signing timed out after 120s")

    def test_identity_diagnostics_are_fixed_categories(self):
        selector = self.env["APPLE_SIGNING_IDENTITY"]
        digest = secrets.token_hex(20)
        line = f'  1) {digest.upper()} "{selector}"\n'.encode()
        for data, hint, expected in [
            (line, selector, "one matching identity"),
            (line, digest, "one matching identity"),
            (line, "other", "valid identity present, selector unmatched"),
            (line * 2, selector, "multiple matching identities"),
            (b"  0 valid identities found\n", selector, "no valid signing identity"),
            (b"unrecognized", selector, "identity check inconclusive"),
        ]:
            with patch.object(cli, "run", return_value=data):
                self.assertEqual(cli.identity_diagnostic(self.root, hint), expected)
        with patch.object(cli, "run", side_effect=RuntimeError(selector)):
            self.assertEqual(cli.identity_diagnostic(self.root, selector), "identity check unavailable")

    def test_unsafe_search_list_stops_before_keychain_creation(self):
        for snapshot in (b"", b'  "relative-path"\n'):
            self.original = snapshot
            with self.assertRaisesRegex(RuntimeError, "Cannot safely restore"):
                self.execute()
        self.assertEqual(self.calls, [("security", "list-keychains")] * 2)

    def test_restore_failure_still_deletes_keychain_and_blocks_submission(self):
        invoke = self.invoke

        def fail_restore(args, **kwargs):
            if args[:2] == ("security", "list-keychains") and args[-1] == "/second":
                raise subprocess.CalledProcessError(1, args)
            return invoke(args, **kwargs)

        with patch.object(self, "invoke", side_effect=fail_restore), \
                self.assertRaisesRegex(RuntimeError, "security list-keychains failed"):
            self.execute()
        self.assertEqual(self.calls[-1], ("security", "delete-keychain"))
        self.assertNotIn(("xcrun", "notarytool"), self.calls)
        self.assertFalse(self.scratch.exists())

        self.fail = ("codesign", "--force")
        cleanup = io.StringIO()
        with patch.object(self, "invoke", side_effect=fail_restore), redirect_stderr(cleanup), \
                self.assertRaisesRegex(RuntimeError, "codesign signing failed") as raised:
            self.execute()
        self.assertIn("Keychain cleanup failed", cleanup.getvalue())
        self.assertNotIn(self.env["APPLE_SIGNING_IDENTITY"], str(raised.exception) + cleanup.getvalue())
        self.assertEqual(self.calls[-1], ("security", "delete-keychain"))
        self.assertNotIn(("xcrun", "notarytool"), self.calls)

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
                self.assertEqual(self.search_lists[-1], ("/first keychain", "/second"))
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
        probe = job_body("macos-cli-preflight")
        validate = job_body("validate")
        self.assertIn("github.event_name == 'workflow_dispatch' && github.ref != 'refs/heads/master'", validate)
        self.assertIn("exit 1", validate.split("actions/checkout@", 1)[0])
        self.assertIn("if: github.ref == 'refs/heads/master' || (github.event_name == 'push' && github.ref_type == 'tag')", probe)
        self.assertIn("runs-on: macos-15", probe)
        self.assertIn("needs: [validate]", probe)
        self.assertNotIn("macos-cli-preflight", job_body("web"))
        for job in ("build", "build-desktop", "build-desktop-linux", "build-desktop-windows"):
            self.assertIn("needs: [validate, web, macos-cli-preflight]", job_body(job))
            self.assertNotRegex(job_body(job), r"(?m)^    if:")
        self.assertIn("persist-credentials: false", probe)
        self.assertIn("run: python3 scripts/release/sign_macos_cli.py --preflight", probe)
        for forbidden in ("secrets.APPLE_ID", "secrets.APPLE_PASSWORD", "secrets.APPLE_TEAM_ID",
                          "continue-on-error", ": write",
                          "download-artifact", "upload-artifact", "GITHUB_ENV"):
            self.assertNotIn(forbidden, probe)
        self.assertNotIn("--preflight", signing)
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
