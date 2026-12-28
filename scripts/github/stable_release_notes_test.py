"""Exercise the notes handoff offline without creating a tag or a release."""

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("stable_release_notes.py").resolve()
ROOT = SCRIPT.parents[2]
TAG = "v1.2.3"
TEXT = """# ZeroClaw v1.2.3

## In brief

Use the reviewed notes. Preserve literal code, quotes and ünicode.
BODY_EOF

## Binary size

```text
standard-distribution    1500    1400
```
"""
APPENDIX = "\n---\n### Verify SLSA Provenance\n\nVerify the payload.\n"
RELEASE = {"tag_name": TAG, "draft": False, "prerelease": False, "published_at": "2026-11-12T00:00:00Z"}


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


class ReleaseNotesTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.source = Path(self.tmp.name, "CHANGELOG-next.md")
        self.body = Path(self.tmp.name, "release-notes.md")
        self.source.write_text(TEXT, encoding="utf-8")

    def invoke(self, action, *args, payload=None, fail=False):
        p = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), action, TAG, *args],
            cwd=self.tmp.name, input=json.dumps(payload), text=True, capture_output=True, timeout=10,
        )
        if fail:
            self.assertNotEqual(p.returncode, 0)
            self.assertEqual(p.stdout, "")
        else:
            self.assertEqual(p.returncode, 0, p.stderr)
        return p.stdout

    def test_source_handoff_and_live_comparison(self):
        self.assertEqual(self.invoke("review"), f"digest={digest(TEXT)}\n")
        self.invoke("check", digest(TEXT))
        self.invoke("prepare", digest(TEXT))
        self.assertEqual(self.body.read_text(), TEXT)
        for appendix in (APPENDIX, APPENDIX.replace("Verify SLSA", "SLSA")):
            final = TEXT + appendix
            self.body.write_text(final)
            self.assertEqual(self.invoke("seal", digest(TEXT)), f"digest={digest(final)}\n")
            self.invoke("readback", digest(final), payload={**RELEASE, "body": final.rstrip().replace("\n", "\r\n")})

    def test_headings_within_a_fenced_example_do_not_split_the_size_table(self):
        example = TEXT.replace("```text", "```text\n## In brief\n## Binary size")
        self.source.write_text(example)
        self.assertEqual(self.invoke("review"), f"digest={digest(example)}\n")

    def test_missing_stale_and_incomplete_sources(self):
        self.source.unlink()
        self.invoke("review", fail=True)
        for text in ("", TEXT.replace(TAG, "v1.2.2"), TEXT.replace("In brief", "Highlights"),
                     TEXT.replace("In brief", "In brief  "), TEXT.replace("## In brief", "```md\n## In brief"),
                     TEXT.replace("standard-distribution", "description"), TEXT + "TODO-RC",
                     TEXT + "\n## In brief\n\nSecond copy."):
            with self.subTest(text=text):
                self.source.write_text(text)
                self.invoke("review", fail=True)

    def test_skipped_or_stale_outputs_stop_before_preparation(self):
        for expected in ("", digest(TEXT + "x")):
            self.invoke("check", expected, fail=True)
            self.invoke("prepare", expected, fail=True)
            self.assertFalse(self.body.exists())

    def test_no_publication_with_lost_source_or_missing_appendix(self):
        for final in (APPENDIX, TEXT, TEXT.replace("ü", "u") + APPENDIX):
            self.body.write_text(final)
            self.invoke("seal", digest(TEXT), fail=True)

    def test_readback_requires_a_matching_public_release(self):
        expected = digest(TEXT + APPENDIX)
        for change in ({"body": APPENDIX}, {"body": ""}, {"body": None}, {"draft": True},
                       {"prerelease": True}, {"tag_name": "v1.2.2"}, {"published_at": None}):
            with self.subTest(change=change):
                self.invoke("readback", expected, payload={**RELEASE, "body": TEXT + APPENDIX, **change}, fail=True)
        self.invoke("readback", "", payload={**RELEASE, "body": TEXT + APPENDIX}, fail=True)

    def test_stable_wiring_keeps_digest_checks_ahead_of_publication(self):
        workflow = (ROOT / ".github/workflows/release-stable-manual.yml").read_text()
        self.assertNotIn("release-notes.outputs.notes", workflow)
        self.assertNotIn("BODY_EOF", workflow)
        self.assertIn("needs: [release-notes]", workflow.split("  web:\n")[0])
        self.assertIn('stable_release_notes.py check "$tag" "$NOTES_DIGEST"', workflow)
        publish = workflow.split("\n  publish:\n")[1].split("\n  verify-public-notes:\n")[0]
        markers = ["stable_release_notes.py prepare", "id: attest_payloads", "Append verification",
                   "stable_release_notes.py seal", "gh release create"]
        positions = [publish.index(m) for m in markers]
        self.assertEqual(positions, sorted(positions))
        self.assertIn('stable_release_notes.py readback "$TAG" "$EXPECTED"', workflow)
        for job in ("tweet", "discord"):
            block = workflow.split(f"\n  {job}:\n")[1].split("    uses:")[0]
            self.assertIn("needs.verify-public-notes.result == 'success'", block)
            self.assertIn("reviewed_changelog: true", workflow.split(f"\n  {job}:\n")[1])
            child = (ROOT / f".github/workflows/{job}-release.yml").read_text()
            self.assertIn("REVIEWED_CHANGELOG: ${{ inputs.reviewed_changelog }}", child)
            self.assertIn("Cannot compose from the verified release notes.", child)
            self.assertIn('read_notes > "$NOTES_FILE"', child)
        # Reddit posts a link to the release, so it waits for the same check.
        reddit = workflow.split("\n  reddit:\n")[1].split("    uses:")[0]
        self.assertRegex(reddit, r"needs: *\[[^\]]*\bverify-public-notes\b")
        self.assertIn("needs.verify-public-notes.result == 'success'", reddit)
