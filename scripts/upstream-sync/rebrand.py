#!/usr/bin/env python3
"""Mechanical zeroclaw -> neuro rebrand used for upstream syncs.

Usage:
  rebrand.py <dir>      rewrite file contents and paths under <dir> in place
  rebrand.py --stdin    rewrite stdin to stdout (e.g. a `git format-patch` stream)

It must stay deterministic: every vendor/zeroclaw snapshot is produced by it,
so changing the rules changes the diff between snapshots. If you change it,
re-run it on the current snapshot in a dedicated commit.
"""
from __future__ import annotations

import os
import sys
from pathlib import Path

# Longest / most specific patterns first.
REPLACEMENTS = [
    ("ZeroClaw Labs", "Neuro Labs"),
    ("zeroclaw-labs.github.io/zeroclaw", "dimaneuron.github.io/neuro"),
    ("zeroclaw-labs/zeroclaw", "dimaneuron/neuro"),
    ("zeroclaw-labs", "dimaneuron"),
    ("zeroclawlabs", "neurolabs"),
    ("ZeroClaw", "Neuro"),
    ("Zeroclaw", "Neuro"),
    ("ZEROCLAW", "NEURO"),
    ("zeroclaw", "neuro"),
]

SKIP_DIRS = {".git", "target", "node_modules"}
BINARY_SUFFIXES = {
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".uf2", ".bin",
    ".woff", ".woff2", ".ttf", ".eot", ".pdf", ".zip", ".gz", ".jar",
    ".so", ".dylib", ".a", ".o", ".wasm",
}


def sub(text: str) -> str:
    for old, new in REPLACEMENTS:
        text = text.replace(old, new)
    return text


def rebrand_tree(root: Path) -> None:
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in SKIP_DIRS]
        for name in filenames:
            path = Path(dirpath) / name
            if path.is_symlink() or path.suffix.lower() in BINARY_SUFFIXES:
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except (UnicodeDecodeError, OSError):
                continue
            new = sub(text)
            if new != text:
                path.write_text(new, encoding="utf-8")

    paths: list[Path] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in SKIP_DIRS]
        for name in dirnames + filenames:
            if "zeroclaw" in name.lower():
                paths.append(Path(dirpath) / name)
    paths.sort(key=lambda p: len(p.parts), reverse=True)
    for path in paths:
        target = path.with_name(sub(path.name))
        if target.exists():
            sys.exit(f"rebrand collision: {path} -> {target}")
        path.rename(target)


def main() -> None:
    if len(sys.argv) == 2 and sys.argv[1] == "--stdin":
        sys.stdout.write(sub(sys.stdin.read()))
    elif len(sys.argv) == 2:
        rebrand_tree(Path(sys.argv[1]).resolve())
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
