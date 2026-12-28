"""Verify a normal dist producer's upload before exposing paths to a native smoke."""

import json
import os
from pathlib import Path
import re
import shutil
import sys
import tempfile
from types import SimpleNamespace
import zipfile

from verify_release_archive import digest_file, verify, write_json


def positive_number(value):
    if not re.fullmatch(r"[1-9][0-9]*", value):
        raise ValueError("missing or invalid producer identity")
    return int(value)


def unpack(env):
    # All three producer values come from the directly preceding build job,
    # never a dispatch input, a filename or the archive's own manifest.
    artifact_id = positive_number(env["ARCHIVE_ID"])
    attempt = positive_number(env["PRODUCER_ATTEMPT"])
    consumer = positive_number(env["GITHUB_RUN_ATTEMPT"])
    if attempt > consumer:
        raise ValueError("producer attempt is newer than the consumer")
    run = positive_number(env["GITHUB_RUN_ID"])
    source = env["GITHUB_SHA"]
    target = env["TARGET"]
    if not re.fullmatch(r"[a-z0-9_-]+", target) or env["DISTRIBUTION"] != "dist":
        raise ValueError("invalid standard distribution target")

    temp = Path(env["RUNNER_TEMP"])
    downloaded, = (temp / "qualification-download").iterdir()
    if not downloaded.is_file() or downloaded.is_symlink():
        raise ValueError("expected one regular artifact download")
    digest = digest_file(downloaded)
    if env["ARCHIVE_SHA256"] not in (digest, "sha256:" + digest):
        raise ValueError("artifact digest differs from the producer output")

    windows = env["RUNNER_OS"] == "Windows"
    main = "zeroclaw.exe" if windows else "zeroclaw"
    archive = "zeroclaw-" + target + (".zip" if windows else ".tar.gz")
    work = Path(tempfile.mkdtemp(prefix="zeroclaw-archive-smoke-", dir=temp))
    # Read only the canonical members into fixed paths in fresh scratch.
    # The outer ZIP's name can depend on the artifact service.
    with zipfile.ZipFile(downloaded) as package:
        for name, filename in (
            (archive, archive),
            ("archive-evidence/input-manifest.json", "manifest.json"),
            ("archive-evidence/validation.json", "producer.json"),
        ):
            if package.namelist().count(name) != 1:
                raise ValueError("missing or duplicate artifact member: " + name)
            with package.open(name) as reader, (work / filename).open("xb") as writer:
                shutil.copyfileobj(reader, writer)

    evidence = work / "verified.json"
    verify(SimpleNamespace(
        archive=work / archive,
        manifest=work / "manifest.json",
        extract_dir=work / "extracted",
        expected_source=source,
        expected_target=target,
        expected_run=run,
        expected_attempt=attempt,
        evidence=evidence,
    ))
    if evidence.read_bytes() != (work / "producer.json").read_bytes():
        raise ValueError("native verification differs from producer verification")
    validation = json.loads(evidence.read_text(encoding="utf-8"))
    if validation["main"] != main:
        raise ValueError("incorrect main executable")
    write_json(Path("archive-validation-" + target + ".json"), validation)
    write_json(Path("archive-producer-" + target + ".json"), {
        "source": source, "target": target, "run": run,
        "producer_attempt": attempt, "consumer_attempt": consumer,
        "artifact_id": artifact_id, "artifact_sha256": digest,
        "archive_sha256": validation["archive_sha256"],
    })
    return work / "extracted" / main, work / archive


if __name__ == "__main__":
    try:
        binary, archive = unpack(os.environ)
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            print("binary=" + binary.as_posix(), file=output)
            print("archive=" + archive.as_posix(), file=output)
    except (KeyError, OSError, ValueError, zipfile.BadZipFile) as error:
        sys.exit("qualification download: " + str(error))
