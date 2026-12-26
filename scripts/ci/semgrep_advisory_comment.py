#!/usr/bin/env python3
"""Post a report-only pull request comment for new Semgrep findings.

The Code Analysis workflow already writes diff-aware SARIF. This script turns
that SARIF into one stable advisory comment: create or update it when the
branch introduces findings, and delete it when a later run is clean.

The comment never gates merge. Fork pull requests run with a read-only token,
so a missing write permission is a skip, not a failure.
"""

from __future__ import annotations

import argparse
import html
import json
import os
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

MARKER = "<!-- zeroclaw-semgrep-advisory -->"
BOT_LOGIN = "github-actions[bot]"
MAX_LISTED = 30
MAX_MESSAGE_CHARS = 240
MAX_COMMENT_CHARS = 60000
USER_AGENT = "zeroclaw-semgrep-advisory-comment"


class CommentError(Exception):
    """The advisory comment could not be rendered or posted."""


@dataclass(frozen=True)
class Finding:
    path: str
    line: int | None
    rule_id: str
    level: str
    message: str

    def location(self) -> str:
        if self.line is None:
            return self.path
        return f"{self.path}:{self.line}"


HttpFn = Callable[[str, str, dict[str, str], bytes | None], tuple[int, dict[str, str], bytes]]


def findings_from_sarif(document: Any) -> list[Finding]:
    if not isinstance(document, dict):
        raise CommentError("SARIF root must be an object")
    runs = document.get("runs")
    if runs is None:
        return []
    if not isinstance(runs, list):
        raise CommentError("SARIF runs must be a list")

    findings: list[Finding] = []
    for run in runs:
        if not isinstance(run, dict):
            raise CommentError("SARIF run must be an object")
        results = run.get("results") or []
        if not isinstance(results, list):
            raise CommentError("SARIF results must be a list")
        for result in results:
            finding = finding_from_result(result)
            if finding is not None:
                findings.append(finding)
    return findings


def finding_from_result(result: Any) -> Finding | None:
    if not isinstance(result, dict):
        raise CommentError("SARIF result must be an object")
    suppressions = result.get("suppressions") or []
    if suppressions:
        return None

    location = first_location(result.get("locations"))
    message = result.get("message") or {}
    if not isinstance(message, dict):
        raise CommentError("SARIF result message must be an object")
    text = message.get("text") or message.get("markdown") or ""
    if not isinstance(text, str):
        raise CommentError("SARIF result message text must be a string")

    rule_id = result.get("ruleId") or "unknown-rule"
    if not isinstance(rule_id, str):
        raise CommentError("SARIF ruleId must be a string")
    level = result.get("level") or "warning"
    if not isinstance(level, str):
        raise CommentError("SARIF level must be a string")

    return Finding(
        path=location[0],
        line=location[1],
        rule_id=rule_id,
        level=level,
        message=text,
    )


def first_location(locations: Any) -> tuple[str, int | None]:
    if not locations:
        return ("unknown", None)
    if not isinstance(locations, list):
        raise CommentError("SARIF locations must be a list")
    first = locations[0]
    if not isinstance(first, dict):
        raise CommentError("SARIF location must be an object")
    physical = first.get("physicalLocation") or {}
    if not isinstance(physical, dict):
        raise CommentError("SARIF physicalLocation must be an object")
    artifact = physical.get("artifactLocation") or {}
    if not isinstance(artifact, dict):
        raise CommentError("SARIF artifactLocation must be an object")
    uri = artifact.get("uri") or "unknown"
    if not isinstance(uri, str):
        raise CommentError("SARIF artifact URI must be a string")
    region = physical.get("region") or {}
    if not isinstance(region, dict):
        raise CommentError("SARIF region must be an object")
    start = region.get("startLine")
    line = start if isinstance(start, int) else None
    return (uri, line)


def sanitize_inline(value: str) -> str:
    collapsed = " ".join(value.split())
    escaped = html.escape(collapsed, quote=False)
    return escaped.replace("`", "'")


def truncate(value: str, limit: int) -> str:
    if len(value) <= limit:
        return value
    return value[: max(0, limit - 1)].rstrip() + "…"


def render_comment(findings: list[Finding]) -> str:
    count = len(findings)
    noun = "finding" if count == 1 else "findings"
    lines = [
        MARKER,
        "## Semgrep advisory (report-only)",
        "",
        (
            f"This pull request introduces **{count}** new Semgrep {noun}. "
            "These findings do not gate merge. Review them here or in the Security tab."
        ),
        "",
    ]
    listed = findings[:MAX_LISTED]
    for finding in listed:
        location = sanitize_inline(finding.location())
        rule_id = sanitize_inline(finding.rule_id)
        level = sanitize_inline(finding.level)
        message = truncate(sanitize_inline(finding.message), MAX_MESSAGE_CHARS)
        lines.append(f"- `{location}`: `{rule_id}` ({level}): {message}")
    remaining = count - len(listed)
    if remaining:
        lines.append("")
        lines.append(
            f"{remaining} more finding{'s' if remaining != 1 else ''} omitted. "
            "See the Security tab for the full SARIF upload."
        )
    body = "\n".join(lines).rstrip() + "\n"
    if len(body) > MAX_COMMENT_CHARS:
        body = body[: MAX_COMMENT_CHARS - 2].rstrip() + "\n"
    return body


def load_sarif(path: Path) -> Any:
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as error:
        raise CommentError(f"could not read SARIF: {error}") from error
    try:
        return json.loads(raw)
    except json.JSONDecodeError as error:
        raise CommentError(f"SARIF is not valid JSON: {error}") from error


def default_http(
    method: str, url: str, headers: dict[str, str], body: bytes | None
) -> tuple[int, dict[str, str], bytes]:
    request = urllib.request.Request(url, data=body, method=method, headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.status, dict(response.headers.items()), response.read()
    except urllib.error.HTTPError as error:
        return error.code, dict(error.headers.items()) if error.headers else {}, error.read()


def next_link(headers: dict[str, str]) -> str | None:
    link = headers.get("Link") or headers.get("link")
    if not link:
        return None
    for part in link.split(","):
        section = part.strip()
        if 'rel="next"' not in section:
            continue
        start = section.find("<")
        end = section.find(">")
        if start != -1 and end != -1 and end > start:
            return section[start + 1 : end]
    return None


class GitHubComments:
    def __init__(
        self,
        repo: str,
        token: str,
        api_url: str,
        http: HttpFn = default_http,
    ) -> None:
        if "/" not in repo:
            raise CommentError("repository must be owner/name")
        self.repo = repo
        self.token = token
        self.api_url = api_url.rstrip("/")
        self.http = http

    def _headers(self) -> dict[str, str]:
        return {
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {self.token}",
            "User-Agent": USER_AGENT,
            "X-GitHub-Api-Version": "2022-11-28",
        }

    def request(
        self, method: str, url: str, payload: dict[str, Any] | None = None
    ) -> tuple[int, dict[str, str], Any]:
        body = None if payload is None else json.dumps(payload).encode("utf-8")
        headers = self._headers()
        if body is not None:
            headers["Content-Type"] = "application/json"
        status, response_headers, raw = self.http(method, url, headers, body)
        parsed: Any
        if raw:
            try:
                parsed = json.loads(raw.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                parsed = raw.decode("utf-8", errors="replace")
        else:
            parsed = None
        return status, response_headers, parsed

    def list_advisory_comments(self, pr_number: int) -> list[dict[str, Any]]:
        url = (
            f"{self.api_url}/repos/{self.repo}/issues/{pr_number}/comments"
            "?per_page=100"
        )
        found: list[dict[str, Any]] = []
        while url:
            status, headers, payload = self.request("GET", url)
            if status in {401, 403}:
                raise PermissionError("token cannot read pull request comments")
            if status != 200 or not isinstance(payload, list):
                raise CommentError(f"listing pull request comments failed with HTTP {status}")
            for comment in payload:
                if is_advisory_comment(comment):
                    found.append(comment)
            url = next_link(headers) or ""
        return found

    def create(self, pr_number: int, body: str) -> None:
        url = f"{self.api_url}/repos/{self.repo}/issues/{pr_number}/comments"
        status, _, _ = self.request("POST", url, {"body": body})
        self._raise_for_write(status, "create")

    def update(self, comment_id: int, body: str) -> None:
        url = f"{self.api_url}/repos/{self.repo}/issues/comments/{comment_id}"
        status, _, _ = self.request("PATCH", url, {"body": body})
        self._raise_for_write(status, "update")

    def delete(self, comment_id: int) -> None:
        url = f"{self.api_url}/repos/{self.repo}/issues/comments/{comment_id}"
        status, _, _ = self.request("DELETE", url)
        if status in {404}:
            return
        self._raise_for_write(status, "delete", ok={200, 204})

    def _raise_for_write(self, status: int, action: str, ok: set[int] | None = None) -> None:
        allowed = ok or {200, 201}
        if status in {401, 403}:
            raise PermissionError(f"token cannot {action} pull request comments")
        if status not in allowed:
            raise CommentError(f"{action} pull request comment failed with HTTP {status}")


def is_advisory_comment(comment: Any) -> bool:
    if not isinstance(comment, dict):
        return False
    body = comment.get("body")
    user = comment.get("user") or {}
    if not isinstance(body, str) or MARKER not in body:
        return False
    if not isinstance(user, dict):
        return False
    return user.get("login") == BOT_LOGIN


def sync_comment(
    client: GitHubComments, pr_number: int, findings: list[Finding]
) -> str:
    existing = client.list_advisory_comments(pr_number)
    if not findings:
        for comment in existing:
            client.delete(int(comment["id"]))
        return "deleted" if existing else "noop"

    body = render_comment(findings)
    if not existing:
        client.create(pr_number, body)
        return "created"

    primary = existing[0]
    if primary.get("body") != body:
        client.update(int(primary["id"]), body)
        action = "updated"
    else:
        action = "unchanged"
    for extra in existing[1:]:
        client.delete(int(extra["id"]))
    return action


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--sarif", type=Path, required=True, help="filtered Semgrep SARIF path")
    parser.add_argument("--pr", type=int, help="pull request number")
    parser.add_argument(
        "--repo",
        default=os.environ.get("GITHUB_REPOSITORY", ""),
        help="owner/name repository (default: GITHUB_REPOSITORY)",
    )
    parser.add_argument(
        "--api-url",
        default=os.environ.get("GITHUB_API_URL", "https://api.github.com"),
        help="GitHub API base URL",
    )
    parser.add_argument(
        "--fork",
        action="store_true",
        help="skip posting because the pull request comes from a fork",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="print the comment body without calling the GitHub API",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        findings = findings_from_sarif(load_sarif(args.sarif))
    except CommentError as error:
        print(f"::error::Semgrep advisory comment did not run: {error}")
        return 1

    if args.dry_run:
        if findings:
            sys.stdout.write(render_comment(findings))
        else:
            print("no new Semgrep findings")
        return 0

    if args.fork:
        print("Skipping Semgrep advisory comment on a fork pull request.")
        return 0

    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN") or ""
    if not token:
        print("Skipping Semgrep advisory comment because no GitHub token is available.")
        return 0
    if args.pr is None:
        print("::error::Semgrep advisory comment did not run: --pr is required")
        return 1
    if not args.repo:
        print("::error::Semgrep advisory comment did not run: repository is required")
        return 1

    client = GitHubComments(args.repo, token, args.api_url)
    try:
        action = sync_comment(client, args.pr, findings)
    except PermissionError as error:
        print(f"Skipping Semgrep advisory comment: {error}.")
        return 0
    except CommentError as error:
        print(f"::error::Semgrep advisory comment did not run: {error}")
        return 1

    print(f"Semgrep advisory comment {action} ({len(findings)} finding(s)).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
