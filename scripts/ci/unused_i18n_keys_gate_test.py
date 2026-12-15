#!/usr/bin/env python3
"""Run the unused i18n keys gate against a throwaway repository."""

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("gate", Path(__file__).with_name("unused_i18n_keys_gate.py"))
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)

DICTIONARY = """const translations: Record<Locale, Record<string, string>> = {
  en: {
    'nav.home': 'Home',
    "status.ok": "OK",
    'status.err': 'Error',
    "unused.key": "Unused",
  },
  'zh': {
        'nav.home': '首页',
\t'zh.only': '仅中文',
  },
};
"""
PAGE = "t('nav.home'); t(`status.${state}`);\n"


def make_repo(root: Path, dictionary: str, page: str) -> None:
    (root / "web/src/lib").mkdir(parents=True)
    (root / gate.DICTIONARY).write_text(dictionary, encoding="utf-8")
    (root / "web/src/Page.tsx").write_text(page, encoding="utf-8")
    (root / "web/Outside.tsx").write_text("t('unused.key')", encoding="utf-8")
    subprocess.run(["git", "init", "-q", str(root)], check=True)
    subprocess.run(["git", "-C", str(root), "add", "web"], check=True)
    (root / "web/src/Untracked.tsx").write_text("t('zh.only')", encoding="utf-8")


class UnusedI18nKeysGateTests(unittest.TestCase):
    def run_gate(self, dictionary: str, page: str, prefixes: tuple[str, ...]) -> list[str]:
        with tempfile.TemporaryDirectory() as tmp:
            make_repo(Path(tmp), dictionary, page)
            return gate.find_problems(Path(tmp), prefixes)

    def test_command_exits_1_and_prints_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            make_repo(Path(tmp), DICTIONARY, PAGE)
            result = subprocess.run([sys.executable, SPEC.origin, tmp], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("::error::web/src/lib/i18n.ts: key 'unused.key' is not referenced", result.stdout)

    def test_reports_unreferenced_keys_from_every_locale(self):
        problems = self.run_gate(DICTIONARY, PAGE, ("status.",))
        self.assertEqual(len(problems), 2, problems)
        self.assertIn("key 'unused.key' is not referenced", problems[0])
        self.assertIn("key 'zh.only' is not referenced", problems[1])

    def test_passes_when_every_key_is_quoted_or_built(self):
        page = PAGE + "t(\"unused.key\"); const k = `zh.only`;\n"
        self.assertEqual(self.run_gate(DICTIONARY, page, ("status.",)), [])

    def test_reports_stale_prefixes(self):
        page = PAGE.replace("status.${state}", "status.ok") + "t('status.err', 'unused.key', `gone.${x}`);\n"
        page += "t('zh.only');\n"
        problems = self.run_gate(DICTIONARY, page, ("status.", "gone."))
        self.assertEqual(len(problems), 2, problems)
        self.assertIn("entry 'status.' matches no key, or web/src no longer builds", problems[0])
        self.assertIn("entry 'gone.' matches no key", problems[1])

    def test_fails_loudly_when_the_dictionary_layout_changes(self):
        with self.assertRaisesRegex(SystemExit, "found no translation keys"):
            self.run_gate("export default {};\n", PAGE, ())


if __name__ == "__main__":
    unittest.main()
