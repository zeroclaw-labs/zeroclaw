#!/usr/bin/env python3
"""Run the orphan Rust sources gate against a throwaway repository and dep-info."""

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("gate", Path(__file__).with_name("orphan_rust_sources_gate.py"))
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)

SOURCES = ("src/lib.rs", "src/with space.rs", "src/orphan.rs", "crates/x/src/lib.rs", "crates/x/src/win.rs",
           "crates/x/src/build_support.rs", "crates/x/src/example_support.rs", "crates/x/tests/helper.rs",
           "vendor/v/src/lib.rs", "build.rs")


def make_repo(root: Path, dep_info: bool = True, cargo_100: bool = False) -> None:
    for rel in SOURCES:
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text("", encoding="utf-8")
    subprocess.run(["git", "init", "-q", str(root)], check=True)
    subprocess.run(["git", "-C", str(root), "add", "-A"], check=True)
    absolute = root / "crates/x/src/lib.rs"
    records = {
        "deps/x-1.d": f"x-1.d: src/lib.rs src/with\\ space.rs {absolute}\n\nsrc/lib.rs:\nsrc/with\\ space.rs:\n{absolute}:\n",
        "build/x-2/build_script_build-2.d": "b-2.d: crates/x/src/build_support.rs\n\ncrates/x/src/build_support.rs:\n",
        "examples/demo-3.d": "demo-3.d: crates/x/src/example_support.rs\n\ncrates/x/src/example_support.rs:\n",
    }
    for unit, (rel, text) in enumerate(records.items() if dep_info else []):
        if cargo_100:
            rel = f"build/x/unit-{unit}/out/{Path(rel).name}"
        (root / "target/debug" / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / "target/debug" / rel).write_text(text, encoding="utf-8")


class OrphanRustSourcesGateTests(unittest.TestCase):
    def run_gate(self, allowed: tuple[str, ...], dep_info: bool = True, cargo_100: bool = False) -> list[str]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            make_repo(root, dep_info, cargo_100)
            return gate.find_problems(root, root / "target", allowed)

    def test_reports_uncompiled_sources_outside_the_allowlist(self):
        problems = self.run_gate(("crates/x/src/win.rs", "vendor/"))
        self.assertEqual(len(problems), 1, problems)
        self.assertTrue(problems[0].startswith("src/orphan.rs is not compiled by any target"), problems)

    def test_passes_when_every_uncompiled_source_is_allowlisted(self):
        self.assertEqual(self.run_gate(("crates/x/src/win.rs", "src/orphan.rs", "vendor/")), [])

    def test_cargo_100_layout_reports_uncompiled_sources(self):
        problems = self.run_gate(("crates/x/src/win.rs", "vendor/"), cargo_100=True)
        self.assertEqual(len(problems), 1, problems)
        self.assertTrue(problems[0].startswith("src/orphan.rs is not compiled by any target"), problems)

    def test_cargo_100_layout_reads_library_build_script_and_example_dep_info(self):
        self.assertEqual(self.run_gate(("crates/x/src/win.rs", "src/orphan.rs", "vendor/"), cargo_100=True), [])

    def test_reports_stale_allowlist_entries(self):
        problems = self.run_gate(("crates/x/src/win.rs", "src/orphan.rs", "vendor/", "src/lib.rs", "gone/", "build.rs"))
        self.assertEqual(len(problems), 2, problems)
        self.assertIn("entry 'gone/' covers no tracked source file", problems[0])
        self.assertIn("entry 'build.rs' covers no tracked source file", problems[1])

    def test_fails_loudly_without_dep_info(self):
        with self.assertRaisesRegex(SystemExit, "no dep-info files"):
            self.run_gate((), dep_info=False)

    def test_command_exits_1_and_prints_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            make_repo(root)
            result = subprocess.run([sys.executable, SPEC.origin, root, root / "target"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("::error::src/orphan.rs is not compiled by any target", result.stdout)


if __name__ == "__main__":
    unittest.main()
