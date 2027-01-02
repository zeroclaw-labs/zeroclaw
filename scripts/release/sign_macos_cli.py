"""Sign the stable Mac executables and require Apple acceptance before packaging."""

import base64
import json
import os
from pathlib import Path
import plistlib
import re
import secrets
import shlex
import shutil
import subprocess
import sys
import tempfile
import zipfile

from apple_preflight import SIGNING, NOTARY


BINARIES = ("zeroclaw", "zerocode", "zerorelay")


def run(*args, timeout=120):
    # Secret-bearing arguments and tool diagnostics must not reach Actions logs.
    step = args[0]
    if step == "codesign":
        step = "codesign verification" if args[1] == "--verify" else "codesign signing"
    elif step == "security":
        step = f"security {args[1]}"
    try:
        return subprocess.run(
            args, check=True, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout,
        ).stdout
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"{step} timed out after {timeout}s") from None
    except subprocess.CalledProcessError as error:
        # Only emit fixed categories, never the identity, tool output or argv.
        reason = ""
        if args[0] == "codesign":
            reason = " (unclassified)"
            stderr = error.stderr.lower() if isinstance(error.stderr, bytes) else b""
            for marker, category in (
                (b"ambiguous", "ambiguous identity"),
                (b"no identity found", "identity not found"),
                (b"no such identity", "identity not found"),
                (b"could not be found in the keychain", "keychain item not found"),
                (b"interaction is not allowed", "keychain access denied"),
                (b"unable to build chain", "certificate chain unavailable"),
                (b"timestamp service", "timestamp service failure"),
                (b"invalid requirement specification", "invalid signing requirement"),
                (b"failed to satisfy", "signing requirement rejected"),
                (b"entitlements", "entitlements error"),
                (b"errsecinternalcomponent", "keychain or trust failure"),
            ):
                if marker in stderr:
                    reason = f" ({category})"
                    break
        raise RuntimeError(f"{step} failed with exit {error.returncode}{reason}") from None
    except OSError:
        raise RuntimeError(f"Could not run {step}") from None


def identity_diagnostic(keychain, selector):
    # Inspect only the temporary import, never the runner's other identities.
    # A name match is a hint. Only codesign decides whether the key is usable.
    try:
        listing = run("security", "find-identity", "-v", "-p", "codesigning", keychain)
    except RuntimeError:
        return "identity check unavailable"
    rows = re.findall(rb'^\s*\d+\)\s+([A-Fa-f0-9]{40})\s+"([^"\n]+)"', listing, re.M)
    if not rows:
        if re.search(rb"(?m)^\s*0 valid identities found\s*$", listing):
            return "no valid signing identity"
        return "identity check inconclusive"
    hint = selector.encode().lower()
    count = sum(hint == digest.lower() or hint in name.lower() for digest, name in rows)
    if count == 0:
        return "valid identity present, selector unmatched"
    if count > 1:
        return "multiple matching identities"
    return "one matching identity"


def restore_keychains(original, keychain, created, *, succeeded):
    errors = []
    try:
        run("security", "list-keychains", "-d", "user", "-s", *original)
    except RuntimeError as error:
        errors.append(str(error))
    if created or keychain.exists():
        try:
            run("security", "delete-keychain", keychain)
        except RuntimeError as error:
            errors.append(str(error))
    if errors:
        message = "Keychain cleanup failed: " + ", ".join(errors)
        if succeeded:
            raise RuntimeError(message)
        # Keep the original failure and report cleanup separately.
        print(f"::error::{message}", file=sys.stderr)


def sign(directory, tmp, credentials, *, preflight=False):
    certificate = tmp / "developer.p12"
    certificate.write_bytes(base64.b64decode(credentials["APPLE_CERTIFICATE"], validate=True))
    keychain = tmp / "signing.keychain-db"
    password = secrets.token_hex(32)
    # On a dedicated ephemeral runner, follow the desktop signer's search
    # list setup for chain building. Keep identity lookup scoped to this keychain.
    original = shlex.split(run("security", "list-keychains", "-d", "user").decode())
    if not original or any(not path.startswith("/") or "\n" in path for path in original):
        raise RuntimeError("Cannot safely restore the keychain search list")
    created = False
    succeeded = False
    try:
        run("security", "create-keychain", "-p", password, keychain)
        created = True
        run("security", "unlock-keychain", "-p", password, keychain)
        run("security", "import", certificate, "-k", keychain, "-P",
            credentials["APPLE_CERTIFICATE_PASSWORD"], "-T", "/usr/bin/codesign")
        certificate.unlink()
        run("security", "set-key-partition-list", "-S", "apple-tool:,apple:,codesign:", "-s",
            "-k", password, keychain)
        run("security", "list-keychains", "-d", "user", "-s", *original, keychain)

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
            print("Testing CLI signing access" if preflight else f"Signing {name}", flush=True)
            extra = ["--entitlements", entitlements] if name == "zeroclaw" else []
            if preflight:
                extra.append("--dryrun")
            selector = credentials["APPLE_SIGNING_IDENTITY"]
            try:
                run("codesign", "--force", "--timestamp", "--options", "runtime", "--keychain",
                    keychain, "--sign", selector, *extra, binary)
            except RuntimeError as error:
                raise RuntimeError(f"{error} ({identity_diagnostic(keychain, selector)})") from None
            if preflight:
                break
            print(f"Verifying {name}", flush=True)
            run("codesign", "--verify", "--strict", "-R", requirement, binary)
        succeeded = True
    finally:
        restore_keychains(original, keychain, created, succeeded=succeeded)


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
    preflight = directory is None
    credentials = {key: os.environ.pop(key, "") for key in SIGNING + NOTARY}
    required = SIGNING if preflight else SIGNING + NOTARY
    for key in required:
        value = credentials[key]
        if not value and key == "APPLE_CERTIFICATE_PASSWORD":
            continue
        if not value.strip() or "\n" in value or "\r" in value:
            raise RuntimeError(f"Missing or invalid {key}")
    if credentials["APPLE_SIGNING_IDENTITY"].strip() == "-":
        raise RuntimeError("A Developer ID signing identity is required")
    if preflight:
        with tempfile.TemporaryDirectory() as scratch:
            tmp = Path(scratch)
            # The dry run exercises key access without writing a signature.
            # Never accept a repository file or an artifact as the probe.
            shutil.copyfile("/usr/bin/true", tmp / BINARIES[0])
            sign(tmp, tmp, credentials, preflight=True)
        print("CLI signing dry run succeeded.")
        return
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
        if len(sys.argv) != 2:
            raise RuntimeError("Expected --preflight or the CLI release directory")
        main(None if sys.argv[1] == "--preflight" else Path(sys.argv[1]))
    except RuntimeError as error:
        sys.exit(f"::error::{error}")
    except (ValueError, OSError, AttributeError):
        sys.exit("::error::Invalid signing inputs or notarization response.")
