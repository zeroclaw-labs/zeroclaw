#!/usr/bin/env python3
"""Fail when a tracked Rust file under a src/ directory is compiled by no target.

Run it after the workspace Clippy step. rustc writes one dep-info file per
compiled target (under debug/deps, debug/examples and debug/build, including
Cargo 1.100's debug/build/<package>/<unit>/out directories), listing
every source file the target read; a file under src/ none of them lists is an
orphan. Other builds in the same target directory leave dep-info too.
Usage: orphan_rust_sources_gate.py [repo-root [target-dir]]
"""

import json
import os
import subprocess
import sys
from pathlib import Path

GATE = "scripts/ci/orphan_rust_sources_gate.py"
# Files and trees (trailing slash) the Linux workspace Clippy does not compile.
ALLOWED = (
    "crates/zeroclaw-gateway/src/cloud_vault_write.rs",  # opt-in vault-writers feature; writer CI checks
    "crates/zeroclaw-gateway/src/openbao_write.rs",  # opt-in vault-writers feature; writer CI checks
    "crates/zeroclaw-tools/src/task_ssh_broker.rs",  # task-ssh-broker; explicit Test (opt-in tools) step
    "crates/zeroclaw-tools/src/bin/zeroclaw-ssh-task.rs",  # required-features = task-ssh-broker
    "apps/tauri/",  # zeroclaw-desktop, excluded from the workspace Clippy
    "firmware/",  # embedded crates outside the workspace
    "vendor/",  # vendored dependency, other platforms' sources
    "crates/zeroclaw-channels/src/voice_wake.rs",  # voice-wake feature, built by the build job
    "crates/zeroclaw-config/src/secrets/windows_key_file.rs",  # Windows only
    "crates/zeroclaw-security/src/security/seatbelt.rs",  # macOS only
)


def covers(entry: str, rel: str) -> bool:
    return rel == entry or (entry.endswith("/") and rel.startswith(entry))


def find_problems(root: Path, target: Path, allowed: tuple[str, ...]) -> list[str]:
    patterns = ("deps/*.d", "examples/*.d", "build/*/*.d", "build/*/*/out/*.d")
    dep_infos = [path for pattern in patterns for path in target.glob(f"debug/{pattern}")]
    if not dep_infos:
        raise SystemExit(f"FATAL: no dep-info files under {target}/debug; run {GATE} after the workspace Clippy.")
    compiled = set()
    for dep_info in dep_infos:
        for line in dep_info.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.endswith(".rs:"):  # one `path:` line per source file, spaces escaped
                compiled.add(os.path.relpath(root / line[:-1].replace("\\ ", " "), root))
    listed = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z", "*.rs"], check=True, capture_output=True, text=True
    ).stdout
    sources = [rel for rel in listed.split("\0") if "/src/" in f"/{rel}"]
    uncompiled = [rel for rel in sources if rel not in compiled]
    problems = [
        f"{rel} is not compiled by any target in the workspace Clippy. Delete it, declare it with `mod`, "
        f"or, if another platform or feature compiles it, add it to ALLOWED in {GATE}."
        for rel in uncompiled
        if not any(covers(entry, rel) for entry in allowed)
    ]
    problems += [
        f"{GATE}: ALLOWED entry '{entry}' covers no tracked source file under a src/ directory. Remove it."
        for entry in allowed
        if not any(covers(entry, rel) for rel in sources)
    ]
    return problems


def main() -> int:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else ".").resolve()
    if len(sys.argv) > 2:
        target = Path(sys.argv[2])
    else:
        metadata = subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--no-deps"], cwd=root, check=True, capture_output=True, text=True
        ).stdout
        target = Path(json.loads(metadata)["target_directory"])
    problems = find_problems(root, target, ALLOWED)
    for problem in problems:
        print(f"::error::{problem}")
    if problems:
        return 1
    print(f"Orphan Rust sources gate passed ({len(ALLOWED)} allowlist entries).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
