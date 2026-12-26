"""Smoke-test the distribution from the current committed revision."""
import json
from pathlib import Path
import subprocess
import tempfile
import tomllib

from PIL import Image

from prepare import checkout_snapshot, export, ROOT


def check_snapshot(tmp):
    repo = tmp / "repo"
    repo.mkdir()

    def git(*args):
        return subprocess.check_output(["git", "-c", "user.name=Test",
                                        "-c", "user.email=test@example.invalid", *args], cwd=repo)

    git("init", "-q")
    file = repo / "source"
    file.write_text("committed")
    (repo / "internal").symlink_to("source")
    git("add", "source", "internal")
    git("commit", "-qm", "test: create snapshot")
    file.write_text("staged")
    git("add", "source")
    file.write_text("unstaged")
    checkout_snapshot(repo, tmp / "snapshot")
    assert (tmp / "snapshot/internal").read_text() == "committed"
    assert git("show", ":source") == b"staged" and file.read_text() == "unstaged"
    (repo / "external").symlink_to("../source")
    git("add", "external")
    git("commit", "-qm", "test: add external link")
    try:
        checkout_snapshot(repo, tmp / "unsafe")
    except ValueError as error:
        assert "Unsafe export link" in str(error)
    else:
        raise AssertionError("Export accepted an external symlink")


def check(out):
    export(out)
    brand = tomllib.loads((out / "branding/brand.toml").read_text())
    name = brand["name"]
    for file in ("web/index.html", "web/src/components/auth/SignInScreen.tsx",
                 "web/src/lib/i18n.ts", "apps/tauri/splash/index.html",
                 "apps/zerorelay/src/frontdoor_assets.rs", "docs/book/book.toml",
                 "apps/zerocode/locales/en/zerocode.ftl",
                 "crates/zeroclaw-i18n/locales/en/cli.ftl", "branding/IDENTITY.md"):
        assert name in (out / file).read_text(), file
    for file in ("src/main.rs", "src/commands/update.rs", "Cargo.toml", "Cargo.lock",
                 "web/src/lib/auth.ts", "crates/zeroclaw-kernel/src/agent/system_prompt.rs"):
        original = subprocess.check_output(["git", "show", f"HEAD:{file}"], cwd=ROOT)
        assert original == (out / file).read_bytes(), file
    i18n = "crates/zeroclaw-i18n/src/lib.rs"
    original = subprocess.check_output(["git", "show", f"HEAD:{i18n}"], cwd=ROOT)
    assert original.split(b"#[cfg(test)]")[0] == (out / i18n).read_bytes().split(b"#[cfg(test)]")[0]
    assert "ZeroClawEnrollmentTls" in (out / "apps/zerorelay/src/frontdoor_assets.rs").read_text()
    desktop = json.loads((out / "apps/tauri/tauri.conf.json").read_text())
    assert desktop["productName"] == name and desktop["identifier"] == "ai.zeroclawlabs.desktop"
    for file in desktop["bundle"]["icon"]:
        with Image.open(out / "apps/tauri" / file) as icon:
            icon.verify()
    for path in (out / "web/src").rglob("*.tsx"):
        for line in path.read_text().splitlines():
            if "ZeroClaw" in line and not line.strip().startswith(("//", "*", "console.")):
                raise ValueError(f"Review new upstream branding in {path}: {line}")
    launcher = out / "branding/launcher.sh"
    stub = launcher.with_name("zeroclaw")
    stub.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\nexit 17\n')
    stub.chmod(0o700)
    run = subprocess.run([launcher, "agent", "-m", "hello world"], capture_output=True)
    assert (run.returncode, run.stdout, run.stderr) == (17, b"agent\n-m\nhello world\n", b"")
    assert subprocess.run([launcher, "update"], capture_output=True).returncode == 2
    print("Branding, icons, compatibility and launcher checks passed.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        check_snapshot(Path(tmp))
        check(Path(tmp) / "export")
