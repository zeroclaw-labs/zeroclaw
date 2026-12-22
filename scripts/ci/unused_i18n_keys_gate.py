#!/usr/bin/env python3
"""Fail when a dashboard translation key is not referenced from web/src.

A key counts as referenced when some tracked file under web/src other than the
dictionary quotes it whole, or when it starts with an allowlisted prefix that
the dashboard builds keys from at runtime.
Usage: unused_i18n_keys_gate.py [repo-root]
"""

import re
import subprocess
import sys
from pathlib import Path

DICTIONARY = "web/src/lib/i18n.ts"
GATE = "scripts/ci/unused_i18n_keys_gate.py"
# Each prefix must still be used to build a key in web/src, or the gate
# reports it as stale.
DYNAMIC_PREFIXES = (
    "ssh_authorization.mode_",  # protocol authentication mode labels
    "http_credentials.setup_",  # credential source setup instructions
    "http_credentials.source_",  # credential source labels
    "agent.codex_usage_p_",  # Codex usage panel problem states
    "plugins.filter.",  # Plugins page filter options
    "sops.kind_",  # SOP kind badges
    "sops.run_state.",  # SOP step run states
    "sops.run_status.",  # SOP run statuses
    "sops.trigger_",  # SOP trigger fields, hints and placeholders
    "validation_warning.",  # WARNING_KEY_PREFIX plus the warning code
    "voice.status_",  # local dictation status
)
KEY_LINE = re.compile(r"""^\s*(['"])([^'"\n]+)\1\s*:(?!\s*\{)""", re.M)


def find_problems(root: Path, prefixes: tuple[str, ...]) -> list[str]:
    dictionary = (root / DICTIONARY).read_text(encoding="utf-8")
    block = dictionary.partition("const translations")[2].partition("\n};")[0]
    keys = sorted({key for _, key in KEY_LINE.findall(block)})
    if not keys:
        raise SystemExit(f"FATAL: found no translation keys in {DICTIONARY}; update {GATE} to its new layout.")
    listed = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z", "web/src"], check=True, capture_output=True, text=True
    ).stdout
    source = "\n".join(
        (root / rel).read_text(encoding="utf-8", errors="replace")
        for rel in listed.split("\0")
        if rel and rel != DICTIONARY
    )
    problems = [
        f"{DICTIONARY}: key '{key}' is not referenced from web/src. Delete it from every locale, "
        f"or, if the dashboard builds it at runtime, add its prefix to DYNAMIC_PREFIXES in {GATE}."
        for key in keys
        if not key.startswith(prefixes) and not any(f"{quote}{key}{quote}" in source for quote in "'\"`")
    ]
    problems += [
        f"{GATE}: DYNAMIC_PREFIXES entry '{prefix}' matches no key, or web/src no longer builds keys from it "
        "(the prefix followed by a closing quote or `${`). Remove it."
        for prefix in prefixes
        if not re.search(re.escape(prefix) + r"(?:['\"`]|\$\{)", source)
        or not any(key.startswith(prefix) for key in keys)
    ]
    return problems


def main() -> int:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else ".").resolve()
    problems = find_problems(root, DYNAMIC_PREFIXES)
    for problem in problems:
        print(f"::error::{problem}")
    if problems:
        return 1
    print(f"Unused i18n keys gate passed ({len(DYNAMIC_PREFIXES)} dynamic prefixes allowlisted).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
