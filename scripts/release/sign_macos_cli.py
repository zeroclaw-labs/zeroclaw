"""Sign the stable Mac executables and require Apple acceptance before packaging."""

import base64
import json
import os
from pathlib import Path
import plistlib
import re
import secrets
import subprocess
import sys
import tempfile
import zipfile

from apple_preflight import SIGNING, NOTARY


BINARIES = ("zeroclaw", "zerocode", "zerorelay")


def run(*args, timeout=120):
    # Secret-bearing arguments and tool diagnostics must not reach Actions logs.
    try:
        return subprocess.run(
            args, check=True, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout,
        ).stdout
    except (OSError, subprocess.SubprocessError):
        raise RuntimeError(f"{args[0]} failed or timed out") from None


def sign(directory, tmp, credentials):
    certificate = tmp / "developer.p12"
    certificate.write_bytes(base64.b64decode(credentials["APPLE_CERTIFICATE"], validate=True))
    keychain = tmp / "signing.keychain-db"
    password = secrets.token_hex(32)
    run("security", "create-keychain", "-p", password, keychain)
    try:
        run("security", "unlock-keychain", "-p", password, keychain)
        run("security", "import", certificate, "-k", keychain, "-P",
            credentials["APPLE_CERTIFICATE_PASSWORD"], "-T", "/usr/bin/codesign")
        certificate.unlink()
        run("security", "set-key-partition-list", "-S", "apple-tool:,apple:", "-s",
            "-k", password, keychain)

        # Wasmtime uses mprotect, not MAP_JIT, to execute Cranelift code.
        # Only the plugin host needs this exception to hardened runtime.
        entitlements = tmp / "host.plist"
        entitlements.write_bytes(plistlib.dumps({
            "com.apple.security.cs.allow-unsigned-executable-memory": True,
        }))
        team = credentials["APPLE_TEAM_ID"]
        # codesign -R treats a requirement without a leading "=" as a file path.
        requirement = (
            "=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists "
            "and certificate leaf[field.1.2.840.113635.100.6.1.13] exists "
            f'and certificate leaf[subject.OU] = "{team}"'
        )
        for name in BINARIES:
            binary = directory / name
            binary.chmod(0o755)  # Actions artifacts lose the executable bit.
            print(f"Signing and verifying {name}", flush=True)
            extra = ["--entitlements", entitlements] if name == "zeroclaw" else []
            run("codesign", "--force", "--timestamp", "--options", "runtime", "--keychain",
                keychain, "--sign", credentials["APPLE_SIGNING_IDENTITY"], *extra, binary)
            run("codesign", "--verify", "--strict", "-R", requirement, binary)
    finally:
        run("security", "delete-keychain", keychain)


def notarize(directory, tmp, credentials):
    # notarytool accepts ZIP, not tar.gz. Apple records the code signatures
    # of the enclosed tools. Standalone Mach-O files cannot be stapled.
    archive = tmp / "cli.zip"
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as bundle:
        for name in BINARIES:
            bundle.write(directory / name, name)
    result = json.loads(run(
        "xcrun", "notarytool", "submit", archive, "--wait", "--output-format", "json",
        "--apple-id", credentials["APPLE_ID"], "--password", credentials["APPLE_PASSWORD"],
        "--team-id", credentials["APPLE_TEAM_ID"], timeout=1800,
    ))
    if result.get("status") != "Accepted":
        raise RuntimeError("Apple did not accept the CLI submission. Check notarytool history.")
    print("Apple accepted the signed CLI binaries.")


def main(directory):
    credentials = {key: os.environ.pop(key, "") for key in SIGNING + NOTARY}
    for key, value in credentials.items():
        if not value and key == "APPLE_CERTIFICATE_PASSWORD":
            continue
        if not value.strip() or "\n" in value or "\r" in value:
            raise RuntimeError(f"Missing or invalid {key}")
    if not re.fullmatch(r"[A-Z0-9]{10}", credentials["APPLE_TEAM_ID"]):
        raise RuntimeError("Invalid Apple team identifier")
    for name in BINARIES:
        binary = directory / name
        if binary.is_symlink() or not binary.is_file():
            raise RuntimeError(f"Missing or invalid CLI executable: {name}")
    with tempfile.TemporaryDirectory() as scratch:
        sign(directory, Path(scratch), credentials)
        notarize(directory, Path(scratch), credentials)


if __name__ == "__main__":
    try:
        main(Path(sys.argv[1]))
    except RuntimeError as error:
        sys.exit(f"::error::{error}")
    except (ValueError, OSError, AttributeError):
        sys.exit("::error::Invalid signing inputs or notarization response.")
