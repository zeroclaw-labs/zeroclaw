#!/usr/bin/env python3
"""Tests for advisory_diff_gate.py. No network, no cargo."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import advisory_diff_gate as gate  # noqa: E402
from advisory_diff_gate import Finding, ScanError  # noqa: E402


def deny_record(code: str, crate: str, version: str, advisory: str | None = None) -> str:
    fields: dict = {
        "code": code,
        "severity": "error",
        "graphs": [{"Krate": {"name": crate, "version": version}, "parents": []}],
        "labels": [{"span": f"{crate} {version} registry+https://example.com/index"}],
    }
    if advisory:
        fields["advisory"] = {"id": advisory, "package": crate}
    return json.dumps({"type": "diagnostic", "fields": fields})


SUMMARY = json.dumps({"type": "summary", "fields": {"advisories": {"errors": 0}}})


def vuln(tool: str, advisory: str, crate: str, version: str) -> Finding:
    return Finding(tool, "vulnerability", advisory, crate, version)


class ParseDeny(unittest.TestCase):
    def test_reads_vulnerability_and_yanked_errors(self) -> None:
        stderr = "\n".join(
            [
                deny_record("vulnerability", "url", "2.5.8", "RUSTSEC-0000-0001"),
                deny_record("yanked", "serde", "1.0.229"),
                SUMMARY,
            ]
        )
        self.assertEqual(
            gate.parse_deny(stderr),
            {
                vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8"),
                Finding("cargo-deny", "yanked", "", "serde", "1.0.229"),
            },
        )

    def test_ignores_diagnostics_that_are_not_errors(self) -> None:
        warning = json.loads(deny_record("unmaintained", "instant", "0.1.13", "RUSTSEC-0000-0002"))
        warning["fields"]["severity"] = "warning"
        self.assertEqual(gate.parse_deny(json.dumps(warning) + "\n" + SUMMARY), set())

    def test_output_without_a_summary_is_a_scan_error(self) -> None:
        with self.assertRaises(ScanError):
            gate.parse_deny("error: failed to fetch advisory database\n")
        with self.assertRaises(ScanError):
            gate.parse_deny(deny_record("vulnerability", "url", "2.5.8", "RUSTSEC-0000-0001"))

    def test_malformed_record_is_a_scan_error(self) -> None:
        with self.assertRaises(ScanError):
            gate.parse_deny('{"type": "diagnostic", \n' + SUMMARY)

    def test_falls_back_to_the_label_span_for_the_crate(self) -> None:
        record = json.loads(deny_record("yanked", "serde", "1.0.229"))
        del record["fields"]["graphs"]
        self.assertEqual(
            gate.parse_deny(json.dumps(record) + "\n" + SUMMARY),
            {Finding("cargo-deny", "yanked", "", "serde", "1.0.229")},
        )


class ParseAudit(unittest.TestCase):
    def test_reads_vulnerabilities_and_skips_warnings(self) -> None:
        report = {
            "vulnerabilities": {
                "found": True,
                "count": 1,
                "list": [
                    {
                        "advisory": {"id": "RUSTSEC-0000-0003"},
                        "package": {"name": "cookie", "version": "0.16.2"},
                    }
                ],
            },
            "warnings": {"yanked": [{"package": {"name": "serde", "version": "1.0.229"}}]},
        }
        self.assertEqual(
            gate.parse_audit(json.dumps(report)),
            {vuln("cargo-audit", "RUSTSEC-0000-0003", "cookie", "0.16.2")},
        )

    def test_empty_or_truncated_output_is_a_scan_error(self) -> None:
        for stdout in ("", "{", json.dumps({"warnings": {}})):
            with self.subTest(stdout=stdout), self.assertRaises(ScanError):
                gate.parse_audit(stdout)


class Introduced(unittest.TestCase):
    def test_a_standing_advisory_is_not_new(self) -> None:
        standing = vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")
        self.assertEqual(gate.introduced({standing}, {standing}), [])

    def test_a_bump_inside_the_affected_range_is_not_new(self) -> None:
        base = {vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")}
        head = {vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.9")}
        self.assertEqual(gate.introduced(head, base), [])

    def test_a_different_advisory_on_the_same_crate_is_new(self) -> None:
        base = {vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")}
        added = vuln("cargo-deny", "RUSTSEC-0000-0009", "url", "2.5.8")
        self.assertEqual(gate.introduced(base | {added}, base), [added])

    def test_a_different_yanked_version_is_new(self) -> None:
        base = {Finding("cargo-deny", "yanked", "", "serde", "1.0.229")}
        moved = Finding("cargo-deny", "yanked", "", "serde", "1.0.228")
        self.assertEqual(gate.introduced({moved}, base), [moved])

    def test_the_same_advisory_from_the_other_tool_is_new(self) -> None:
        base = {vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")}
        other = vuln("cargo-audit", "RUSTSEC-0000-0001", "url", "2.5.8")
        self.assertEqual(gate.introduced({other}, base), [other])


class Evaluate(unittest.TestCase):
    def setUp(self) -> None:
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.repo = Path(self.scratch.name) / "repo"
        self.repo.mkdir()
        self.git("init", "--quiet", "--initial-branch=main")
        self.git("config", "user.email", "zeroclaw_user@example.com")
        self.git("config", "user.name", "zeroclaw_user")
        self.git("config", "commit.gpgsign", "false")
        self.write("Cargo.toml", "[workspace]\nmembers = ['crates/a']\n")
        self.write("crates/a/Cargo.toml", "[package]\nname = 'a'\n")
        self.write("Cargo.lock", "version = 4\n")
        self.write("deny.toml", "[advisories]\n")
        self.write("src/lib.rs", "")
        self.commit("base")
        self.lines: list[str] = []

    def git(self, *args: str) -> str:
        return subprocess.run(
            ["git", *args], cwd=self.repo, check=True, capture_output=True, text=True
        ).stdout

    def write(self, relative: str, text: str) -> None:
        path = self.repo / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def commit(self, message: str) -> None:
        self.git("add", "-A")
        self.git("commit", "--quiet", "-m", message)

    def run_gate(self, by_tree: dict[str, object]) -> int:
        def scanner(tree: Path) -> set[Finding]:
            name = "head" if tree.resolve() == self.repo.resolve() else "base"
            result = by_tree[name]
            if isinstance(result, Exception):
                raise result
            return set(result)  # type: ignore[arg-type]

        return gate.evaluate(self.repo, "HEAD^1", scanner=scanner, out=self.lines.append)

    def fail_if_scanned(self, _tree: Path) -> set[Finding]:
        raise AssertionError("scanner must not run when no input changed")

    def test_source_only_change_skips_the_scan(self) -> None:
        self.write("src/lib.rs", "pub fn f() {}\n")
        self.commit("source only")
        status = gate.evaluate(
            self.repo, "HEAD^1", scanner=self.fail_if_scanned, out=self.lines.append
        )
        self.assertEqual(status, 0)
        self.assertIn("Scan skipped", self.lines[0])

    def test_each_input_file_triggers_the_scan(self) -> None:
        for relative in (
            "Cargo.lock",
            "Cargo.toml",
            "crates/a/Cargo.toml",
            "deny.toml",
            ".cargo/audit.toml",
            ".cargo/config.toml",
        ):
            with self.subTest(relative=relative):
                self.write(relative, f"# touched {relative}\n")
                self.commit(f"touch {relative}")
                self.assertEqual(gate.changed_inputs(self.repo, "HEAD^1"), [relative])

    def test_standing_advisory_passes_with_a_warning(self) -> None:
        standing = vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")
        self.write("Cargo.lock", "version = 4\n# bump\n")
        self.commit("bump")
        self.assertEqual(self.run_gate({"head": {standing}, "base": {standing}}), 0)
        warnings = [line for line in self.lines if line.startswith("::warning::")]
        self.assertEqual(len(warnings), 1)
        self.assertIn("1 finding(s) already stand on the base", warnings[0])
        self.assertIn("  standing: RUSTSEC-0000-0001: url 2.5.8 (cargo-deny, vulnerability)", self.lines)
        self.assertFalse(any(line.startswith("::error::") for line in self.lines))

    def test_introduced_advisory_fails_and_is_named(self) -> None:
        standing = vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")
        added = vuln("cargo-audit", "RUSTSEC-0000-0007", "cookie", "0.16.2")
        self.write("Cargo.lock", "version = 4\n# adds cookie\n")
        self.commit("add cookie")
        self.assertEqual(self.run_gate({"head": {standing, added}, "base": {standing}}), 1)
        errors = [line for line in self.lines if line.startswith("::error::")]
        self.assertEqual(len(errors), 1)
        self.assertIn("RUSTSEC-0000-0007", errors[0])
        self.assertIn("cookie 0.16.2", errors[0])

    def test_removing_a_waiver_fails_on_the_advisory_it_uncovers(self) -> None:
        uncovered = vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")
        self.write("deny.toml", "[advisories]\nignore = []\n")
        self.commit("drop waiver")
        self.assertEqual(self.run_gate({"head": {uncovered}, "base": set()}), 1)

    def test_fixing_an_advisory_passes(self) -> None:
        fixed = vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")
        self.write("Cargo.lock", "version = 4\n# fixed\n")
        self.commit("fix")
        self.assertEqual(self.run_gate({"head": set(), "base": {fixed}}), 0)

    def test_head_scan_failure_is_an_error_not_a_pass(self) -> None:
        self.write("Cargo.lock", "version = 4\n# bump\n")
        self.commit("bump")
        status = self.run_gate({"head": ScanError("database fetch failed"), "base": set()})
        self.assertEqual(status, 2)

    def test_base_scan_failure_judges_the_head_alone(self) -> None:
        present = vuln("cargo-deny", "RUSTSEC-0000-0001", "url", "2.5.8")
        self.write("Cargo.lock", "version = 4\n# bump\n")
        self.commit("bump")
        status = self.run_gate({"head": {present}, "base": ScanError("no summary")})
        self.assertEqual(status, 1)

    def test_a_base_that_does_not_exist_is_an_error_not_a_pass(self) -> None:
        status = gate.evaluate(
            self.repo, "HEAD^1", scanner=self.fail_if_scanned, out=self.lines.append
        )
        self.assertEqual(status, 2)
        self.assertTrue(self.lines[0].startswith("::error::Cannot compare against HEAD^1"))

    def test_base_worktree_is_removed(self) -> None:
        self.write("Cargo.lock", "version = 4\n# bump\n")
        self.commit("bump")
        self.assertEqual(self.run_gate({"head": set(), "base": set()}), 0)
        self.assertEqual(len(self.git("worktree", "list").splitlines()), 1)


if __name__ == "__main__":
    unittest.main()
