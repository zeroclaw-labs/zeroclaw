#!/usr/bin/env python3
"""One-shot rename: rusty → rusty across paths and file contents."""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# Longest patterns first to avoid partial replacements.
REPLACEMENTS = [
    ("Rusty Labs", "Rusty Labs"),
    ("dimaneuron/rusty", "dimaneuron/rusty"),
    ("dimaneuron", "dimaneuron"),
    ("github.com/dimaneuron/rusty", "github.com/dimaneuron/rusty"),
    ("dimaneuron.github.io/rusty", "dimaneuron.github.io/rusty"),
    ("rustylabs", "rustylabs"),
    ("Rusty", "Rusty"),
    ("RUSTY", "RUSTY"),
    ("rusty", "rusty"),
]

SKIP_DIR_NAMES = {".git", "target", "node_modules"}
BINARY_SUFFIXES = {
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".uf2", ".bin",
    ".woff", ".woff2", ".ttf", ".eot", ".pdf", ".zip", ".gz", ".jar",
    ".so", ".dylib", ".a", ".o", ".lock",  # Cargo.lock handled by cargo
}


def should_skip_dir(path: Path) -> bool:
    return any(part in SKIP_DIR_NAMES for part in path.parts)


def git_mv(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    try:
        subprocess.run(
            ["git", "mv", str(src), str(dst)],
            cwd=ROOT,
            check=True,
            capture_output=True,
        )
    except subprocess.CalledProcessError:
        if dst.exists():
            raise
        src.rename(dst)


def collect_rusty_paths() -> list[Path]:
    paths: list[Path] = []
    for dirpath, dirnames, filenames in os.walk(ROOT):
        dirnames[:] = [d for d in dirnames if d not in SKIP_DIR_NAMES]
        base = Path(dirpath)
        if should_skip_dir(base.relative_to(ROOT)):
            continue
        for name in dirnames + filenames:
            if "rusty" in name.lower():
                paths.append(base / name)
    return paths


def rename_paths() -> None:
    paths = collect_rusty_paths()
    paths.sort(key=lambda p: len(p.parts), reverse=True)
    for path in paths:
        new_name = path.name.replace("rusty", "rusty").replace("Rusty", "Rusty")
        new_path = path.with_name(new_name)
        if path == new_path or not path.exists():
            continue
        print(f"rename: {path.relative_to(ROOT)} -> {new_path.relative_to(ROOT)}")
        git_mv(path, new_path)


def replace_in_file(path: Path) -> bool:
    if path.suffix.lower() in BINARY_SUFFIXES:
        return False
    try:
        text = path.read_text(encoding="utf-8")
    except (UnicodeDecodeError, OSError):
        return False
    original = text
    for old, new in REPLACEMENTS:
        text = text.replace(old, new)
    if text != original:
        path.write_text(text, encoding="utf-8")
        return True
    return False


def replace_contents() -> int:
    changed = 0
    for dirpath, dirnames, filenames in os.walk(ROOT):
        dirnames[:] = [d for d in dirnames if d not in SKIP_DIR_NAMES]
        base = Path(dirpath)
        if should_skip_dir(base.relative_to(ROOT)):
            continue
        for name in filenames:
            path = base / name
            if replace_in_file(path):
                changed += 1
    return changed


def main() -> int:
    os.chdir(ROOT)
    print("=== Renaming paths ===")
    rename_paths()
    print("=== Replacing file contents ===")
    n = replace_contents()
    print(f"Updated {n} files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
