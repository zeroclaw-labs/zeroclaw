#!/usr/bin/env python3
"""Measure a disposable Docker dist candidate and verify its local OCI graph."""

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import tarfile
import tempfile
import time
import tomllib
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
MATRIX = ROOT / "dev/ci/docker-tags.toml"
REVISION = "org.opencontainers.image.revision"
OCI = "application/vnd.oci.image."
INDEX = OCI + "index.v1+json"
MANIFEST = OCI + "manifest.v1+json"
CONFIG = OCI + "config.v1+json"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def recipe(matrix):
    rows = [row for row in matrix["tags"] if row["stem"] == "dist"]
    require(len(rows) == 1, "Expected exactly one dist recipe")
    row = rows[0]
    require(row["dockerfile"] == "Dockerfile" and
            row["platforms"] == "linux/amd64,linux/arm64" and
            row["pinned_tag"] == "dist-v" + matrix["version"] and
            row["flags"] == "--no-default-features --features " + row["features"] and
            row["features"], "Review the new dist recipe before measuring it")
    return row


def build_command(row, source, platforms, directory):
    # Use the release build inputs. Export only to a disposable local OCI layout.
    return [
        "docker", "buildx", "build", "--platform", ",".join(platforms),
        "--file", row["dockerfile"],
        "--build-arg", "ZEROCLAW_CARGO_FLAGS=" + row["flags"],
        "--build-arg", "ZEROCLAW_BUILD_ID=" + source,
        "--label", REVISION + "=" + source, "--provenance=false",
        "--metadata-file", str(directory / "metadata.json"),
        "--output", f"type=oci,dest={directory / 'candidate.tar'}", ".",
    ]


def verify(candidate, expected_digest, source, platforms):
    """Verify references from the Buildx root through every config and layer."""
    with tarfile.open(candidate, "r:") as archive:
        entries = archive.getmembers()
        require(len({m.name for m in entries}) == len(entries), "Duplicate OCI entries")
        require(all(m.isfile() or m.isdir() for m in entries), "Unexpected OCI member type")

        def read_json(name):
            item = archive.getmember(name)
            require(item.isfile() and item.size <= 4 * 1024 * 1024, "Invalid OCI metadata size")
            with archive.extractfile(item) as stream:
                return json.load(stream)

        def blob(desc, media):
            digest = desc["digest"]
            require(re.fullmatch("sha256:[0-9a-f]{64}", digest), "Invalid OCI digest")
            require(desc["mediaType"] in media, "Unexpected OCI media type")
            name = "blobs/sha256/" + digest[7:]
            item = archive.getmember(name)
            require(item.isfile() and 0 < item.size == desc["size"], "OCI size mismatch")
            with archive.extractfile(item) as stream:
                actual = hashlib.file_digest(stream, "sha256").hexdigest()
            require(actual == digest[7:], "OCI blob digest mismatch")
            return name

        require(read_json("oci-layout")["imageLayoutVersion"] == "1.0.0", "Unknown OCI layout")
        layout = read_json("index.json")
        require(layout["schemaVersion"] == 2 and len(layout["manifests"]) == 1,
                "Expected one exported root")
        root = layout["manifests"][0]
        require(root["digest"] == expected_digest, "Export differs from Buildx digest")
        if root["mediaType"] == INDEX:
            index = read_json(blob(root, {INDEX}))
            require(index["schemaVersion"] == 2, "Invalid OCI index")
            images = index["manifests"]
        else:
            images = [root]

        children = {}
        for image in images:
            manifest = read_json(blob(image, {MANIFEST}))
            require(manifest["schemaVersion"] == 2 and manifest["layers"], "Invalid image manifest")
            cfg = read_json(blob(manifest["config"], {CONFIG}))
            target = cfg["os"] + "/" + cfg["architecture"]
            require(target in platforms and target not in children, "Wrong or duplicate platform")
            if "platform" in image or root["mediaType"] == INDEX:
                p = image["platform"]
                require(target == p["os"] + "/" + p["architecture"], "Platform mismatch")
            require(cfg["config"]["Labels"][REVISION] == source, "Source revision mismatch")
            for layer in manifest["layers"]:
                blob(layer, {OCI + "layer.v1.tar", OCI + "layer.v1.tar+gzip", OCI + "layer.v1.tar+zstd"})
            children[target] = image["digest"]
        require(set(children) == set(platforms), "Missing platform")
        return children


def rehearse(profile, source, directory):
    require(re.fullmatch("[0-9a-f]{40}", source), "Expected a full commit SHA")
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    require(source == head, "Checkout differs from dispatch")
    require(not subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT), "Dirty checkout")
    row = recipe(tomllib.loads(MATRIX.read_text()))
    host = {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()]
    require(host == ("arm64" if profile == "arm64" else "amd64"), "Wrong runner architecture")
    platforms = row["platforms"].split(",") if profile == "cross" else ["linux/" + profile]
    start = time.monotonic()
    subprocess.run(build_command(row, source, platforms, directory), cwd=ROOT, check=True)
    built = time.monotonic()
    digest = json.loads((directory / "metadata.json").read_text())["containerimage.digest"]
    require(re.fullmatch("sha256:[0-9a-f]{64}", digest), "Invalid Buildx digest")
    candidate = directory / (digest[7:] + ".tar")
    shutil.copyfile(directory / "candidate.tar", candidate)
    copied = time.monotonic()
    children = verify(candidate, digest, source, platforms)
    done = time.monotonic()
    return {
        "source": source, "profile": profile, "recipe": row["pinned_tag"],
        "root": digest, "manifests": children, "bytes": candidate.stat().st_size,
        "build_and_export_s": round(built - start, 3),
        "local_copy_s": round(copied - built, 3),
        "verify_s": round(done - copied, 3),
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile", choices=["cross", "amd64", "arm64"])
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=os.environ["RUNNER_TEMP"]) as tmp:
        result = rehearse(args.profile, os.environ["GITHUB_SHA"], Path(tmp))
    result.update(run=os.environ["GITHUB_RUN_ID"], attempt=os.environ["GITHUB_RUN_ATTEMPT"])
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
        print("### Docker dist rehearsal\n\n```json", file=summary)
        print(json.dumps(result, indent=2), file=summary)
        print("```", file=summary)
