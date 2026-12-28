#!/usr/bin/env python3
"""Fail only on dependency advisories that a change introduces.

An advisory published against a crate that is already in the lockfile fails
`cargo deny check advisories` and `cargo audit` on every commit at once,
whatever the commit changed. This gate scans the base tree and the head tree
with the same tools and fails only on findings the head adds.

When no file that decides the dependency graph or the advisory policy differs
between base and head, the two scans cannot differ, so neither is run.

A standing finding is keyed by advisory and crate, so a version bump that stays
inside an advisory's affected range is not counted as new. A yanked release has
no advisory id and is keyed by crate and version.

Findings that stand on the base are printed as warnings and never fail the
gate. The scheduled advisory scan owns them.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tempfile
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from pathlib import Path

ADVISORY_INPUTS = (
    "Cargo.lock",
    ":(glob)**/Cargo.toml",
    "deny.toml",
    ".cargo/audit.toml",
    ".cargo/config.toml",
)

YANKED = "yanked"


class ScanError(Exception):
    """A scanner did not produce a result that can be trusted."""


@dataclass(frozen=True, order=True)
class Finding:
    tool: str
    kind: str
    advisory: str
    crate: str
    version: str

    def key(self) -> tuple[str, str, str, str]:
        if self.kind == YANKED:
            return (self.tool, self.kind, self.crate, self.version)
        return (self.tool, self.kind, self.advisory, self.crate)

    def describe(self) -> str:
        subject = f"{self.crate} {self.version}".strip()
        label = self.advisory or self.kind
        return f"{label}: {subject} ({self.tool}, {self.kind})"


def parse_deny(stderr: str) -> set[Finding]:
    """Read `cargo deny --format json check advisories` diagnostics."""
    findings: set[Finding] = set()
    saw_summary = False
    for line in stderr.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            record = json.loads(line)
        except json.JSONDecodeError as error:
            raise ScanError(f"cargo-deny printed a malformed record: {error}") from error
        if record.get("type") == "summary":
            saw_summary = True
            continue
        fields = record.get("fields") or {}
        if record.get("type") != "diagnostic" or fields.get("severity") != "error":
            continue
        crate, version = _deny_crate(fields)
        findings.add(
            Finding(
                tool="cargo-deny",
                kind=str(fields.get("code") or "error"),
                advisory=str((fields.get("advisory") or {}).get("id") or ""),
                crate=crate,
                version=version,
            )
        )
    if not saw_summary:
        raise ScanError("cargo-deny printed no summary record")
    return findings


def _deny_crate(fields: dict) -> tuple[str, str]:
    for graph in fields.get("graphs") or []:
        krate = graph.get("Krate") or {}
        if krate.get("name"):
            return str(krate["name"]), str(krate.get("version") or "")
    for label in fields.get("labels") or []:
        parts = str(label.get("span") or "").split()
        if len(parts) >= 2:
            return parts[0], parts[1]
    package = (fields.get("advisory") or {}).get("package")
    if package:
        return str(package), ""
    raise ScanError("cargo-deny reported an error that names no crate")


def parse_audit(stdout: str) -> set[Finding]:
    """Read `cargo audit --json`. Only vulnerabilities fail a plain audit."""
    try:
        report = json.loads(stdout)
        entries = report["vulnerabilities"]["list"]
    except (json.JSONDecodeError, KeyError, TypeError) as error:
        raise ScanError(f"cargo-audit printed no usable report: {error}") from error
    findings: set[Finding] = set()
    for entry in entries:
        try:
            findings.add(
                Finding(
                    tool="cargo-audit",
                    kind="vulnerability",
                    advisory=str(entry["advisory"]["id"]),
                    crate=str(entry["package"]["name"]),
                    version=str(entry["package"]["version"]),
                )
            )
        except (KeyError, TypeError) as error:
            raise ScanError(f"cargo-audit printed an entry without {error}") from error
    return findings


def scan(tree: Path) -> set[Finding]:
    """Run both scanners in `tree`. Exit status 1 means findings, not failure."""
    deny = subprocess.run(
        ["cargo", "deny", "--format", "json", "check", "advisories"],
        cwd=tree,
        capture_output=True,
        text=True,
        check=False,
    )
    if deny.returncode not in (0, 1):
        raise ScanError(f"cargo-deny exited {deny.returncode}: {deny.stderr[-2000:]}")
    findings = parse_deny(deny.stderr)

    audit = subprocess.run(
        ["cargo", "audit", "--json"],
        cwd=tree,
        capture_output=True,
        text=True,
        check=False,
    )
    if audit.returncode not in (0, 1):
        raise ScanError(f"cargo-audit exited {audit.returncode}: {audit.stderr[-2000:]}")
    return findings | parse_audit(audit.stdout)


def changed_inputs(repo: Path, base: str) -> list[str]:
    result = subprocess.run(
        ["git", "diff", "--name-only", base, "HEAD", "--", *ADVISORY_INPUTS],
        cwd=repo,
        capture_output=True,
        text=True,
        check=True,
    )
    return [line for line in result.stdout.splitlines() if line]


def introduced(head: Iterable[Finding], base: Iterable[Finding]) -> list[Finding]:
    standing = {finding.key() for finding in base}
    return sorted(finding for finding in head if finding.key() not in standing)


def scan_base(repo: Path, base: str, scanner: Callable[[Path], set[Finding]]) -> set[Finding]:
    with tempfile.TemporaryDirectory(prefix="advisory-base-") as scratch:
        tree = Path(scratch) / "base"
        subprocess.run(
            ["git", "worktree", "add", "--quiet", "--detach", str(tree), base],
            cwd=repo,
            check=True,
        )
        try:
            return scanner(tree)
        finally:
            subprocess.run(
                ["git", "worktree", "remove", "--force", str(tree)],
                cwd=repo,
                check=False,
            )


def evaluate(
    repo: Path,
    base: str,
    scanner: Callable[[Path], set[Finding]] = scan,
    out: Callable[[str], None] = print,
) -> int:
    try:
        changed = changed_inputs(repo, base)
    except subprocess.CalledProcessError as error:
        out(f"::error::Cannot compare against {base}: {(error.stderr or '').strip()}")
        return 2
    if not changed:
        out(
            f"No dependency or advisory-policy file differs from {base}, so this "
            "change cannot add an advisory. Scan skipped."
        )
        return 0

    out("Advisory inputs changed: " + ", ".join(changed))

    # Head first. If the advisory database updates between the two scans, the
    # later base scan sees the newer one, which can only hide a finding that
    # the head scan did not report either.
    try:
        head = scanner(repo)
    except ScanError as error:
        out(f"::error::Advisory scan of this change did not complete: {error}")
        return 2

    try:
        base_findings = scan_base(repo, base, scanner)
    except (ScanError, subprocess.CalledProcessError) as error:
        out(
            f"::warning::Could not scan {base} ({error}). "
            "Every finding on this change counts as introduced."
        )
        base_findings = set()

    new = introduced(head, base_findings)
    new_keys = {finding.key() for finding in new}
    standing = [finding for finding in sorted(head) if finding.key() not in new_keys]
    if standing:
        out(
            f"::warning::{len(standing)} finding(s) already stand on the base and were not "
            "introduced here. The scheduled advisory scan reports them."
        )
        for finding in standing:
            out(f"  standing: {finding.describe()}")

    if not new:
        out("This change introduces no advisory.")
        return 0

    for finding in new:
        out(f"::error::Introduced by this change: {finding.describe()}")
    out(
        "Update the dependency, or record an accepted advisory in deny.toml and "
        ".cargo/audit.toml with a reason and a tracking issue."
    )
    return 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", required=True, help="commit to compare against")
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    args = parser.parse_args(argv)
    return evaluate(args.repo.resolve(), args.base)


if __name__ == "__main__":
    sys.exit(main())
