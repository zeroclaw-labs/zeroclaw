"""Update a fresh Scoop bucket clone without replacing a newer release."""

import json
from pathlib import Path
import re
import sys


def unique_keys(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("Duplicate Scoop manifest key")
    return fields


def release(data):
    try:
        manifest = json.loads(data.decode("utf-8-sig"), object_pairs_hook=unique_keys)
        version = manifest["version"]
        payload = manifest["architecture"]["64bit"]
        url, digest = payload["url"], payload["hash"]
    except (KeyError, TypeError, UnicodeError, json.JSONDecodeError) as error:
        raise ValueError("Invalid Scoop manifest or missing 64-bit payload") from error

    if not isinstance(version, str) or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("Invalid Scoop version, expected X.Y.Z")
    if not isinstance(url, str) or not re.fullmatch(r"https://[^/\s]+/\S+", url):
        raise ValueError("Invalid Scoop 64-bit URL")
    if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", digest):
        raise ValueError("Invalid Scoop 64-bit SHA-256")
    return tuple(map(int, version.split("."))), (url, digest.lower())


def update(candidate, current):
    data = candidate.read_bytes()
    version, payload = release(data)
    if current.parent.is_symlink() or current.is_symlink():
        raise ValueError("Refusing to follow a Scoop bucket symlink")
    try:
        existing = current.read_bytes()
    except FileNotFoundError:
        current.parent.mkdir(exist_ok=True)
    else:
        previous, previous_payload = release(existing)
        if previous > version:
            raise ValueError("Refusing to downgrade the Scoop bucket")
        if previous == version:
            if previous_payload != payload:
                raise ValueError("Conflicting 64-bit URL or SHA-256 for the same Scoop version")
            # Keep independently maintained metadata on an equivalent retry.
            return
    current.write_bytes(data)


if __name__ == "__main__":
    try:
        update(Path(sys.argv[1]), Path(sys.argv[2]))
    except (OSError, ValueError) as error:
        sys.exit(f"Scoop publication stopped: {error}")
