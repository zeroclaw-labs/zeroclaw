"""Check skill metadata at the packaging command boundary."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class PackageSkillTests(unittest.TestCase):
    def check_package(self, frontmatter, *, valid):
        with tempfile.TemporaryDirectory() as tmp:
            skill = Path(tmp) / "demo"
            skill.mkdir()
            (skill / "SKILL.md").write_text(f"---\n{frontmatter}\n---\n")
            proc = subprocess.run(
                [sys.executable, "-m", "scripts.package_skill", str(skill), tmp],
                cwd=Path(__file__).resolve().parents[1],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0 if valid else 1, proc.stdout + proc.stderr)
            self.assertEqual((Path(tmp) / "demo.skill").is_file(), valid)
            if not valid:
                self.assertIn("Validation failed:", proc.stdout)

    def test_required_fields_cannot_be_blank(self):
        for blank in ('""', '"   "'):
            with self.subTest(name=blank):
                self.check_package(f"name: {blank}\ndescription: Demo", valid=False)
            with self.subTest(description=blank):
                self.check_package(f"name: demo\ndescription: {blank}", valid=False)

    def test_compatibility_must_be_a_string_when_present(self):
        fields = "name: demo\ndescription: Demo"
        for value in ("false", "0", "null", "[]", "{}"):
            with self.subTest(compatibility=value):
                self.check_package(f"{fields}\ncompatibility: {value}", valid=False)
        self.check_package(fields, valid=True)
        for value in ('""', '"false"', '"Python 3"'):
            with self.subTest(compatibility=value):
                self.check_package(f"{fields}\ncompatibility: {value}", valid=True)


if __name__ == "__main__":
    unittest.main()
