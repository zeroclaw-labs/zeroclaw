#!/usr/bin/env python3
"""Tests for semgrep_advisory_comment.py. No network."""

from __future__ import annotations

import io
import json
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlparse

sys.path.insert(0, str(Path(__file__).resolve().parent))

import semgrep_advisory_comment as advisory  # noqa: E402
from semgrep_advisory_comment import Finding, GitHubComments  # noqa: E402

WORKFLOW = Path(__file__).resolve().parents[2] / ".github/workflows/ci-code-analysis.yml"


def sarif_with(results: list[dict[str, Any]]) -> dict[str, Any]:
    return {"version": "2.1.0", "runs": [{"results": results}]}


def result(
    rule: str = "python.lang.security.audit",
    path: str = "src/app.py",
    line: int = 12,
    message: str = "tainted input reaches eval",
    level: str = "error",
    suppressions: list[dict[str, str]] | None = None,
) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "ruleId": rule,
        "level": level,
        "message": {"text": message},
        "locations": [
            {
                "physicalLocation": {
                    "artifactLocation": {"uri": path},
                    "region": {"startLine": line},
                }
            }
        ],
    }
    if suppressions is not None:
        payload["suppressions"] = suppressions
    return payload


class ParseSarif(unittest.TestCase):
    def test_reads_path_line_rule_and_message(self) -> None:
        findings = advisory.findings_from_sarif(sarif_with([result()]))
        self.assertEqual(
            findings,
            [
                Finding(
                    path="src/app.py",
                    line=12,
                    rule_id="python.lang.security.audit",
                    level="error",
                    message="tainted input reaches eval",
                )
            ],
        )

    def test_drops_inline_suppressions(self) -> None:
        findings = advisory.findings_from_sarif(
            sarif_with([result(suppressions=[{"kind": "inSource"}])])
        )
        self.assertEqual(findings, [])

    def test_rejects_non_object_root(self) -> None:
        with self.assertRaises(advisory.CommentError):
            advisory.findings_from_sarif([])


class Render(unittest.TestCase):
    def test_includes_marker_and_report_only_language(self) -> None:
        body = advisory.render_comment(
            [Finding("src/app.py", 12, "rule.one", "warning", "check this")]
        )
        self.assertTrue(body.startswith(advisory.MARKER))
        self.assertIn("report-only", body)
        self.assertIn("do not gate merge", body)
        self.assertIn("`src/app.py:12`", body)
        self.assertIn("`rule.one`", body)

    def test_escapes_untrusted_finding_text(self) -> None:
        body = advisory.render_comment(
            [
                Finding(
                    "src/<script>.py",
                    1,
                    "rule`id",
                    "error",
                    "see <img src=x> and `code`",
                )
            ]
        )
        self.assertNotIn("<script>", body)
        self.assertNotIn("<img", body)
        self.assertIn("&lt;script&gt;", body)
        self.assertIn("&lt;img src=x&gt;", body)
        self.assertNotIn("`code`", body)

    def test_caps_the_listed_findings(self) -> None:
        findings = [
            Finding(f"src/f{index}.py", index, "rule", "warning", "msg")
            for index in range(advisory.MAX_LISTED + 2)
        ]
        body = advisory.render_comment(findings)
        self.assertEqual(body.count("\n- `"), advisory.MAX_LISTED)
        self.assertIn("2 more findings omitted", body)


class FakeGitHub:
    def __init__(self) -> None:
        self.comments: list[dict[str, Any]] = []
        self.next_id = 1
        self.status_override: int | None = None
        self.requests: list[tuple[str, str]] = []

    def http(
        self, method: str, url: str, headers: dict[str, str], body: bytes | None
    ) -> tuple[int, dict[str, str], bytes]:
        self.requests.append((method, url))
        if self.status_override is not None:
            return self.status_override, {}, b'{"message":"denied"}'
        parsed = urlparse(url)
        if method == "GET" and parsed.path.endswith("/comments"):
            page = int(parse_qs(parsed.query).get("page", ["1"])[0])
            per_page = int(parse_qs(parsed.query).get("per_page", ["100"])[0])
            start = (page - 1) * per_page
            chunk = self.comments[start : start + per_page]
            headers_out: dict[str, str] = {}
            if start + per_page < len(self.comments):
                next_url = url.split("?")[0] + f"?per_page={per_page}&page={page + 1}"
                headers_out["Link"] = f'<{next_url}>; rel="next"'
            return 200, headers_out, json.dumps(chunk).encode("utf-8")
        if method == "POST" and parsed.path.endswith("/comments"):
            payload = json.loads(body or b"{}")
            comment = {
                "id": self.next_id,
                "body": payload["body"],
                "user": {"login": advisory.BOT_LOGIN},
            }
            self.next_id += 1
            self.comments.append(comment)
            return 201, {}, json.dumps(comment).encode("utf-8")
        if method == "PATCH" and "/issues/comments/" in parsed.path:
            comment_id = int(parsed.path.rsplit("/", 1)[1])
            payload = json.loads(body or b"{}")
            for comment in self.comments:
                if comment["id"] == comment_id:
                    comment["body"] = payload["body"]
                    return 200, {}, json.dumps(comment).encode("utf-8")
            return 404, {}, b"{}"
        if method == "DELETE" and "/issues/comments/" in parsed.path:
            comment_id = int(parsed.path.rsplit("/", 1)[1])
            before = len(self.comments)
            self.comments = [comment for comment in self.comments if comment["id"] != comment_id]
            return (204 if len(self.comments) < before else 404), {}, b""
        return 500, {}, b"{}"


class SyncComment(unittest.TestCase):
    def client(self, fake: FakeGitHub) -> GitHubComments:
        return GitHubComments("zeroclaw-labs/zeroclaw", "token", "https://api.github.com", fake.http)

    def test_creates_one_comment_when_findings_exist(self) -> None:
        fake = FakeGitHub()
        action = advisory.sync_comment(
            self.client(fake),
            7,
            [Finding("src/app.py", 12, "rule.one", "error", "bad")],
        )
        self.assertEqual(action, "created")
        self.assertEqual(len(fake.comments), 1)
        self.assertIn(advisory.MARKER, fake.comments[0]["body"])

    def test_updates_the_same_comment_in_place(self) -> None:
        fake = FakeGitHub()
        client = self.client(fake)
        first = [Finding("src/app.py", 12, "rule.one", "error", "bad")]
        advisory.sync_comment(client, 7, first)
        comment_id = fake.comments[0]["id"]
        second = [Finding("src/app.py", 13, "rule.two", "warning", "worse")]
        action = advisory.sync_comment(client, 7, second)
        self.assertEqual(action, "updated")
        self.assertEqual(len(fake.comments), 1)
        self.assertEqual(fake.comments[0]["id"], comment_id)
        self.assertIn("rule.two", fake.comments[0]["body"])
        self.assertNotIn("rule.one", fake.comments[0]["body"])

    def test_deletes_the_comment_when_the_branch_is_clean(self) -> None:
        fake = FakeGitHub()
        client = self.client(fake)
        advisory.sync_comment(
            client, 7, [Finding("src/app.py", 12, "rule.one", "error", "bad")]
        )
        action = advisory.sync_comment(client, 7, [])
        self.assertEqual(action, "deleted")
        self.assertEqual(fake.comments, [])

    def test_clean_run_without_a_comment_is_a_noop(self) -> None:
        fake = FakeGitHub()
        action = advisory.sync_comment(self.client(fake), 7, [])
        self.assertEqual(action, "noop")
        self.assertEqual(fake.requests[0][0], "GET")

    def test_ignores_human_comments_that_quote_the_marker(self) -> None:
        fake = FakeGitHub()
        fake.comments.append(
            {
                "id": 99,
                "body": f"{advisory.MARKER}\nplease ignore",
                "user": {"login": "contributor"},
            }
        )
        fake.next_id = 100
        advisory.sync_comment(
            self.client(fake),
            7,
            [Finding("src/app.py", 12, "rule.one", "error", "bad")],
        )
        self.assertEqual(len(fake.comments), 2)
        self.assertEqual(fake.comments[0]["id"], 99)

    def test_collapses_duplicate_bot_comments(self) -> None:
        fake = FakeGitHub()
        body = advisory.render_comment(
            [Finding("src/app.py", 12, "rule.one", "error", "bad")]
        )
        fake.comments.extend(
            [
                {"id": 1, "body": body, "user": {"login": advisory.BOT_LOGIN}},
                {"id": 2, "body": body, "user": {"login": advisory.BOT_LOGIN}},
            ]
        )
        fake.next_id = 3
        action = advisory.sync_comment(
            self.client(fake),
            7,
            [Finding("src/app.py", 12, "rule.one", "error", "bad")],
        )
        self.assertEqual(action, "unchanged")
        self.assertEqual([comment["id"] for comment in fake.comments], [1])

    def test_permission_errors_become_skips_in_main(self) -> None:
        fake = FakeGitHub()
        fake.status_override = 403
        with tempfile.TemporaryDirectory() as scratch:
            sarif = Path(scratch) / "semgrep.sarif"
            sarif.write_text(json.dumps(sarif_with([result()])), encoding="utf-8")
            original = advisory.GitHubComments
            previous_token = advisory.os.environ.get("GITHUB_TOKEN")
            advisory.os.environ["GITHUB_TOKEN"] = "token"

            def factory(repo: str, token: str, api_url: str, http: Any = None) -> GitHubComments:
                return original(repo, token, api_url, fake.http)

            advisory.GitHubComments = factory  # type: ignore[misc]
            try:
                with redirect_stdout(io.StringIO()):
                    code = advisory.main(
                        [
                            "--sarif",
                            str(sarif),
                            "--pr",
                            "7",
                            "--repo",
                            "zeroclaw-labs/zeroclaw",
                        ]
                    )
            finally:
                advisory.GitHubComments = original  # type: ignore[misc]
                if previous_token is None:
                    advisory.os.environ.pop("GITHUB_TOKEN", None)
                else:
                    advisory.os.environ["GITHUB_TOKEN"] = previous_token
        self.assertEqual(code, 0)


class Cli(unittest.TestCase):
    def test_dry_run_prints_the_comment_and_does_not_need_a_token(self) -> None:
        with tempfile.TemporaryDirectory() as scratch:
            sarif = Path(scratch) / "semgrep.sarif"
            sarif.write_text(json.dumps(sarif_with([result()])), encoding="utf-8")
            stdout = io.StringIO()
            with redirect_stdout(stdout):
                code = advisory.main(["--sarif", str(sarif), "--dry-run"])
        self.assertEqual(code, 0)
        self.assertIn(advisory.MARKER, stdout.getvalue())

    def test_fork_flag_skips_without_a_token(self) -> None:
        with tempfile.TemporaryDirectory() as scratch:
            sarif = Path(scratch) / "semgrep.sarif"
            sarif.write_text(json.dumps(sarif_with([result()])), encoding="utf-8")
            with redirect_stdout(io.StringIO()):
                code = advisory.main(["--sarif", str(sarif), "--pr", "7", "--fork"])
        self.assertEqual(code, 0)

    def test_invalid_sarif_fails(self) -> None:
        with tempfile.TemporaryDirectory() as scratch:
            sarif = Path(scratch) / "semgrep.sarif"
            sarif.write_text("{", encoding="utf-8")
            with redirect_stdout(io.StringIO()):
                code = advisory.main(["--sarif", str(sarif), "--dry-run"])
        self.assertEqual(code, 1)


class WorkflowContract(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow = WORKFLOW.read_text(encoding="utf-8")

    def test_stays_on_pull_request_and_never_uses_pull_request_target(self) -> None:
        self.assertIn("pull_request:", self.workflow)
        self.assertNotIn("pull_request_target", self.workflow)

    def test_comment_step_is_report_only_and_fork_safe(self) -> None:
        self.assertIn("pull-requests: write", self.workflow)
        self.assertIn("semgrep_advisory_comment.py", self.workflow)
        self.assertIn("head.repo.full_name == github.repository", self.workflow)
        self.assertIn("semgrep scan --config auto ${baseline} --sarif --output semgrep.sarif", self.workflow)
        self.assertNotIn("semgrep scan --config auto ${baseline} --error", self.workflow)
        self.assertIn("continue-on-error:", self.workflow)

    def test_comment_step_requires_a_successful_scan(self) -> None:
        self.assertIn("id: semgrep_scan", self.workflow)
        self.assertIn("id: semgrep_filter", self.workflow)
        comment_step = self.workflow.split("Post advisory Semgrep findings comment", 1)[1]
        self.assertIn("!cancelled()", comment_step)
        self.assertIn("steps.semgrep_scan.outcome == 'success'", comment_step)
        self.assertIn("steps.semgrep_filter.outcome == 'success'", comment_step)
        self.assertNotIn("always()", comment_step)

    def test_script_tests_run_in_the_workflow(self) -> None:
        self.assertIn("semgrep_advisory_comment_test.py", self.workflow)


class LiveHttpRoundTrip(unittest.TestCase):
    def test_default_http_talks_to_a_local_server(self) -> None:
        store: dict[str, Any] = {"comments": []}

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def _read(self) -> bytes:
                length = int(self.headers.get("Content-Length", "0"))
                return self.rfile.read(length) if length else b""

            def do_GET(self) -> None:  # noqa: N802
                payload = json.dumps(store["comments"]).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_POST(self) -> None:  # noqa: N802
                payload = json.loads(self._read().decode("utf-8"))
                comment = {
                    "id": 1,
                    "body": payload["body"],
                    "user": {"login": advisory.BOT_LOGIN},
                }
                store["comments"].append(comment)
                raw = json.dumps(comment).encode("utf-8")
                self.send_response(201)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            host, port = server.server_address[:2]
            client = GitHubComments(
                "zeroclaw-labs/zeroclaw",
                "token",
                f"http://{host}:{port}",
            )
            action = advisory.sync_comment(
                client,
                7,
                [Finding("src/app.py", 12, "rule.one", "error", "bad")],
            )
            self.assertEqual(action, "created")
            self.assertEqual(len(store["comments"]), 1)
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
