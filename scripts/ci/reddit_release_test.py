"""Offline checks for the Reddit announcement and its Stable caller."""

import contextlib
import io
import json
import re
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch
from urllib.parse import parse_qs

import reddit_release as reddit


WORKFLOWS = Path(__file__).resolve().parents[2] / ".github" / "workflows"
TAG = "v1.2.3"
URL = f"https://github.com/zeroclaw-labs/zeroclaw/releases/tag/{TAG}"
COMPARE = f"https://github.com/zeroclaw-labs/zeroclaw/compare/v1.2.2...{TAG}"
CHANGELOG = f"## Full Changelog\n\n{COMPARE}\n"
LATEST = {"tag_name": TAG, "html_url": URL, "draft": False, "prerelease": False,
          "published_at": "2026-01-01T00:00:00Z"}
APP = {"REDDIT_CLIENT_ID": "fixture-client", "REDDIT_CLIENT_SECRET": "fixture-secret",
       "REDDIT_REFRESH_TOKEN": "fixture-refresh"}
TOKEN = {"access_token": "fixture-access", "scope": "read submit"}
POSTED = {"json": {"errors": [], "data": {"id": "abc123"}}}


def connection(payload, status=200):
    client = Mock()
    response = client.getresponse.return_value
    response.status = status
    response.read.return_value = json.dumps(payload).encode()
    return client


class RedditReleaseTest(unittest.TestCase):
    def setUp(self):
        network = patch.object(reddit.http.client, "HTTPSConnection")
        self.connect = network.start()
        self.addCleanup(network.stop)
        self.connect.side_effect = AssertionError("unexpected HTTP connection")
        self.data = reddit.announcement(TAG, "zeroclaw", "")
        self.env = dict(APP, REDDIT_RELEASE_ENABLED="true", REDDIT_APP_USERNAME="fixture_bot")

    def test_preview_without_credentials_or_network(self):
        with tempfile.TemporaryDirectory() as directory:
            notes = Path(directory) / "notes.md"
            notes.write_text(CHANGELOG)
            for community, url in [("zeroclaw", URL), ("zeroclawlabs", COMPARE)]:
                summary = Path(directory) / community
                env = {"RELEASE_TAG": TAG, "GITHUB_STEP_SUMMARY": str(summary)}
                argv = ["preview", "--changelog", str(Path(directory) / "unused")]
                if community == "zeroclawlabs":
                    env["REDDIT_SUBREDDIT"] = community
                    argv[-1] = str(notes)
                output = io.StringIO()
                with patch.object(reddit.os, "environ", env), patch("sys.argv", argv), \
                        contextlib.redirect_stdout(output):
                    reddit.main()
                self.assertIn(f"r/{community}", output.getvalue())
                self.assertIn(f"]({url})", output.getvalue())
                self.assertEqual(summary.read_text(), output.getvalue())
        self.connect.assert_not_called()

    def test_labs_requires_the_canonical_comparison_in_the_tagged_changelog(self):
        for text in ("", COMPARE, CHANGELOG.replace(TAG, "v1.2.4"),
                     CHANGELOG.replace("github.com", "example.org"),
                     CHANGELOG.replace("v1.2.2", "v1.2.10"),
                     CHANGELOG.replace("v1.2.2", "v1.2.2-beta"), CHANGELOG + "extra"):
            with self.subTest(text=text), self.assertRaises(reddit.ReleaseError):
                reddit.announcement(TAG, "zeroclawlabs", "", text)

    def test_labs_verifies_the_release_url_but_posts_the_comparison(self):
        data = reddit.announcement(TAG, "zeroclawlabs", "", CHANGELOG)
        for release, env in [({**LATEST, "html_url": COMPARE}, self.env),
                             (LATEST, dict(self.env, REDDIT_RELEASE_ENABLED="false"))]:
            with self.assertRaises(reddit.ReleaseError):
                reddit.submit(TAG, data, release, env)
        self.connect.assert_not_called()
        post = connection(POSTED)
        self.connect.side_effect = [connection(TOKEN), post]
        reddit.submit(TAG, data, LATEST, self.env)
        form = parse_qs(post.request.call_args.args[2])
        self.assertEqual(form["sr"], ["zeroclawlabs"])
        self.assertEqual(form["url"], [COMPARE])
        self.assertIn("v1.2.2", form["title"][0])
        self.assertIn(TAG, form["title"][0])
        self.assertEqual(form["resubmit"], ["false"])

    def test_rejects_invalid_inputs_before_posting(self):
        for tag in ("1.2.3", "v1.2.3-beta", "v01.2.3", "v1.2.3\n", "v1.2.3/path"):
            with self.subTest(tag=tag), self.assertRaises(reddit.ReleaseError):
                reddit.announcement(tag, "zeroclaw", "")
        for community, flair in [("r/zeroclaw", ""), ("other", ""), ("ZeroClaw", ""),
                                 ("", ""), ("zeroclaw", "no-flair")]:
            with self.subTest(community=community), self.assertRaises(reddit.ReleaseError):
                reddit.announcement(TAG, community, flair)
        for key in [*APP, "REDDIT_APP_USERNAME", "REDDIT_RELEASE_ENABLED"]:
            with self.subTest(key=key), self.assertRaises(reddit.ReleaseError):
                reddit.submit(TAG, self.data, LATEST, {**self.env, key: ""})
        with self.assertRaises(reddit.ReleaseError):
            reddit.submit(TAG, self.data, LATEST, dict(self.env, REDDIT_RELEASE_ENABLED="false"))
        with self.assertRaises(reddit.ReleaseError):
            reddit.submit(TAG, self.data, LATEST, dict(self.env, REDDIT_APP_USERNAME="bad\nname"))
        self.connect.assert_not_called()

    def test_only_the_published_latest_release_is_eligible(self):
        for change in ({"tag_name": "v1.2.4"}, {"html_url": URL + "/other"}, {"draft": True},
                       {"prerelease": True}, {"published_at": None}, {"draft": 0}):
            with self.subTest(change=change), self.assertRaises(reddit.ReleaseError):
                reddit.submit(TAG, self.data, {**LATEST, **change}, self.env)
        self.connect.assert_not_called()

    def test_one_link_post_with_optional_flair(self):
        for flair in ("", "12345678-1234-1234-1234-123456789abc"):
            with self.subTest(flair=flair):
                self.connect.reset_mock()
                token, post = connection(TOKEN), connection(POSTED)
                self.connect.side_effect = [token, post]
                data = reddit.announcement(TAG, "zeroclaw", flair)
                receipt = reddit.submit(TAG, data, LATEST, self.env)
                self.assertIn("https://redd.it/abc123", receipt)
                self.assertEqual([c.args[0] for c in self.connect.call_args_list],
                                 ["www.reddit.com", "oauth.reddit.com"])
                for client in (token, post):
                    client.request.assert_called_once()
                    client.close.assert_called_once()
                method, path, body, headers = token.request.call_args.args
                self.assertEqual((method, path), ("POST", "/api/v1/access_token"))
                self.assertEqual(parse_qs(body), {"grant_type": ["refresh_token"],
                                                  "refresh_token": ["fixture-refresh"]})
                self.assertTrue(headers["Authorization"].startswith("Basic "))
                method, path, body, headers = post.request.call_args.args
                self.assertEqual((method, path), ("POST", "/api/submit"))
                self.assertEqual(headers["Authorization"], "Bearer fixture-access")
                self.assertIn("/u/fixture_bot", headers["User-Agent"])
                expected = {"kind": "link", "title": f"ZeroClaw {TAG} released", "url": URL,
                            "sr": "zeroclaw", "api_type": "json", "resubmit": "false",
                            "sendreplies": "false"}
                if flair:
                    expected["flair_id"] = flair
                self.assertEqual(parse_qs(body, keep_blank_values=True),
                                 {k: [v] for k, v in expected.items()})

    def test_already_submitted_is_a_no_op(self):
        duplicate = {"json": {"errors": [["ALREADY_SUB", "duplicate", "url"]]}}
        self.connect.side_effect = [connection(TOKEN), connection(duplicate)]
        result = reddit.submit(TAG, self.data, LATEST, self.env)
        self.assertIn("already", result.lower())
        self.assertEqual(self.connect.call_count, 2)

    def test_failures_do_not_retry_or_print_sensitive_data(self):
        timeout = connection(None)
        timeout.getresponse.side_effect = TimeoutError("fixture-private")
        malformed = connection(None)
        malformed.getresponse.return_value.read.return_value = b"fixture-private"
        errors = [["ALREADY_SUB", "duplicate"], ["RATELIMIT", "fixture-private"]]
        failures = [
            [connection({"access_token": "fixture-access", "scope": "read"})],
            [connection("fixture-private", 401)],
            [connection(TOKEN), connection("fixture-private", 503)],
            [connection(TOKEN), timeout],
            [connection(TOKEN), malformed],
            [connection(TOKEN), connection({"json": {"errors": errors}})],
            [connection(TOKEN), connection({"json": {"errors": True}})],
            [connection(TOKEN), connection({"json": {"data": {"id": "abc123"}}})],
        ]
        for invalid in (None, 123, "abc/other", ""):
            failures.append([connection(TOKEN), connection(
                {"json": {"errors": [], "data": {"id": invalid}}})])
        for index, clients in enumerate(failures):
            with self.subTest(case=index):
                self.connect.reset_mock()
                self.connect.side_effect = clients
                output = io.StringIO()
                with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output), \
                        self.assertRaises(reddit.ReleaseError) as failure:
                    reddit.submit(TAG, self.data, LATEST, self.env)
                self.assertNotIn("fixture-", str(failure.exception) + output.getvalue())
                self.assertEqual(self.connect.call_count, len(clients))
                for client in clients:
                    client.request.assert_called_once()
                    client.close.assert_called_once()


class WorkflowTest(unittest.TestCase):
    def test_stable_opts_in_only_after_publication(self):
        stable = (WORKFLOWS / "release-stable-manual.yml").read_text()
        caller = re.search(r"(?ms)^  reddit:\n(.*?)(?=^  [\w-]+:|\Z)", stable).group(1)
        self.assertIn("uses: ./.github/workflows/reddit-release.yml", caller)
        self.assertRegex(caller, r"needs: *\[[^\]]*\bpublish\b")
        for guard in ("!cancelled()", "needs.publish.result == 'success'",
                      "github.repository == 'zeroclaw-labs/zeroclaw'"):
            self.assertIn(guard, caller)
        self.assertIn("vars.REDDIT_ZEROCLAW_ENABLED == 'true' || "
                      "vars.REDDIT_ZEROCLAWLABS_ENABLED == 'true'", " ".join(caller.split()))
        self.assertIn("dry_run: false", caller)
        self.assertIn("fail-fast: false", caller)
        self.assertRegex(caller, r"community:\s*\[zeroclaw,\s*zeroclawlabs\]")
        self.assertIn("community: ${{ matrix.community }}", caller)
        self.assertIn("release_tag: ${{ needs.validate.outputs.tag }}", caller)
        self.assertNotIn("secrets: inherit", caller)
        self.assertCountEqual(re.findall(r"secrets\.(\w+)", caller), APP.keys())
        for key in APP:
            self.assertIn(key + ": ${{ secrets." + key + " }}", caller)

    def test_manual_preview_and_live_boundaries(self):
        workflow = (WORKFLOWS / "reddit-release.yml").read_text()
        call = re.search(r"(?ms)^  workflow_call:\n(.*?)(?=^  \w+:|^\w+:)", workflow).group(1)
        self.assertRegex(call, r"(?s)release_tag:.*required: true")
        self.assertIn("community:", call)
        self.assertCountEqual(re.findall(r"(?m)^ +([A-Z_]+):", call), APP.keys())
        dispatch = workflow.split("  workflow_dispatch:", 1)[1].split("\npermissions:", 1)[0]
        self.assertRegex(dispatch, r"(?s)community:.*type: choice")
        self.assertRegex(dispatch, r"default: zeroclaw\b")
        self.assertRegex(dispatch, r"options:\s*\[zeroclaw,\s*zeroclawlabs\]")
        self.assertRegex(workflow, r"(?s)workflow_dispatch:.*dry_run:.*default: true")
        self.assertIn("contents: read", workflow)
        self.assertNotIn(": write", workflow)
        self.assertIn("persist-credentials: false", workflow)
        self.assertIn("github.repository == 'zeroclaw-labs/zeroclaw'", workflow)
        self.assertIn("refs/heads/master", workflow)
        self.assertIn("refs/tags/{0}", workflow)
        self.assertRegex(workflow, r"group: .*inputs\.community.*inputs\.release_tag")
        self.assertIn("REDDIT_SUBREDDIT: ${{ inputs.community }}", workflow)
        steps = re.split(r"(?m)^      - ", workflow)
        self.assertIn("inputs.dry_run ||", steps[0])
        self.assertRegex(call, r"(?s)dry_run:.*default: true")
        history = next(step for step in steps if "contents/CHANGELOG-next.md" in step)
        self.assertIn("inputs.community == 'zeroclawlabs'", history)
        self.assertIn('ref="$RELEASE_TAG"', history)
        self.assertNotIn('secrets.', history)
        preview = next(step for step in steps if "reddit_release.py" in step and "--publish" not in step)
        self.assertIn("--changelog", preview)
        live = next(step for step in steps if "--publish" in step)
        latest = next(step for step in steps if "releases/latest" in step)
        self.assertLess(steps.index(latest), steps.index(live))
        for step in [latest, live]:
            self.assertRegex(step, r"(?m)^ +if:\s*\$\{\{\s*!inputs\.dry_run\s*}}\s*$")
        self.assertIn("--changelog", live)
        self.assertIn("vars[inputs.community == 'zeroclaw' && 'REDDIT_ZEROCLAW_ENABLED' "
                      "|| 'REDDIT_ZEROCLAWLABS_ENABLED']", live)
        self.assertIn("vars[inputs.community == 'zeroclaw' && 'REDDIT_ZEROCLAW_FLAIR_ID' "
                      "|| 'REDDIT_ZEROCLAWLABS_FLAIR_ID']", steps[0])
        for community in ["zeroclaw", "zeroclawlabs"]:
            self.assertIn(f"inputs.community == '{community}' && "
                          f"vars.REDDIT_{community.upper()}_ENABLED == 'true'", steps[0])
        self.assertCountEqual(re.findall(r"secrets\.(\w+)", workflow), APP.keys())
        self.assertCountEqual(re.findall(r"secrets\.(\w+)", live), APP.keys())


if __name__ == "__main__":
    unittest.main()
