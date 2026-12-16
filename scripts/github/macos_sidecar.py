"""Compare serial and split builds of the universal macOS desktop kernel."""

import hashlib
import json
import os
import subprocess
import sys
from datetime import datetime
from pathlib import Path


SLICES = {"arm": ("aarch64-apple-darwin", "arm64"), "intel": ("x86_64-apple-darwin", "x86_64")}
UNIVERSAL = "universal-apple-darwin"
BIN = Path("apps/tauri/binaries")
DASHBOARD = Path("web/dist")


def digest(path, *, allow_empty=False):
    if path.is_symlink() or not path.is_file() or (not allow_empty and not path.stat().st_size):
        raise ValueError(f"Unexpected file or size: {path}")
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def dashboard_digest(root):
    files = {}
    for path in root.rglob("*"):
        # Match upload-artifact's default hidden-file exclusion in Stable.
        relative = path.relative_to(root)
        if any(part.startswith(".") for part in relative.parts):
            continue
        if path.is_symlink():
            raise ValueError("Unexpected dashboard symlink")
        if not path.is_dir():
            files[relative.as_posix()] = digest(path, allow_empty=relative.as_posix() != "index.html")
    if root.is_symlink() or "index.html" not in files:
        raise ValueError("Missing dashboard index")
    return hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()


def identity():
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    if head != os.environ["GITHUB_SHA"]:
        raise ValueError("Unexpected checkout")
    return dict(source=head, run=int(os.environ["GITHUB_RUN_ID"]), attempt=int(os.environ["GITHUB_RUN_ATTEMPT"]))


def output(key, value):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as stream:
        print(f"{key}={value}", file=stream)


def slice_receipt(context, producer, path):
    target, _ = SLICES[producer]
    return dict(context, producer=producer, target=target, sha256=digest(path))


def check_arch(path, expected):
    found = subprocess.check_output(["lipo", "-archs", path], text=True).split()
    if sorted(found) != sorted(expected):
        raise ValueError(f"Unexpected architecture for {path}: {found}")


def smoke(path):
    check_arch(path, ["arm64", "x86_64"])
    subprocess.run(["bash", "scripts/desktop/smoke-dashboard.sh", path], check=True)


def build(context, job):
    if context["dashboard"] != dashboard_digest(DASHBOARD):
        raise ValueError("Unexpected dashboard contents")
    target = UNIVERSAL if job == "serial" else SLICES[job][0]
    subprocess.run(
        ["bash", "scripts/desktop/prepare-kernel.sh", "--target", target,
         "--distribution", "dist", "--features", "embedded-web"],
        env=dict(os.environ, CARGO_PROFILE="release", ZEROCLAW_KERNEL_PATH=""),
        check=True,
    )
    kernel = BIN / f"zeroclaw-{target}"
    if job == "serial":
        smoke(kernel)
    else:
        check_arch(kernel, [SLICES[job][1]])
        output("receipt", json.dumps(slice_receipt(context, job, kernel), sort_keys=True))
        output("slice", kernel)


def join(context, receipts):
    paths = []
    for job, (target, arch) in SLICES.items():
        path = Path("slices") / job / f"zeroclaw-{target}"
        if slice_receipt(context, job, path) != receipts[job]:
            raise ValueError(f"Unexpected {job} producer or payload")
        check_arch(path, [arch])
        paths.append(path)

    BIN.mkdir(parents=True, exist_ok=True)
    kernel = BIN / f"zeroclaw-{UNIVERSAL}"
    subprocess.run(["lipo", "-create", *paths, "-output", kernel], check=True)
    kernel.chmod(0o755)
    smoke(kernel)


def seconds(begin, finish):
    def time(value):
        return datetime.fromisoformat(value.replace("Z", "+00:00"))

    elapsed = int((time(finish) - time(begin)).total_seconds())
    if elapsed < 0:
        raise ValueError("Invalid timing order")
    return elapsed


def report(context, jobs):
    expected = {"Dashboard", "Arm slice", "Intel slice", "Join and smoke", "Serial control"}
    selected = {}
    for job in jobs:
        name = job["name"]
        if name not in expected:
            continue
        if (name in selected or job["conclusion"] != "success"
                or job["head_sha"] != context["source"] or job["run_id"] != context["run"]
                or job["run_attempt"] != context["attempt"]):
            raise ValueError(f"Unexpected or repeated timing input: {name}")
        selected[name] = job
    if selected.keys() != expected:
        raise ValueError("Missing timing input")

    def elapsed(name):
        return seconds(selected["Dashboard"]["completed_at"], selected[name]["completed_at"])

    def runner(name):
        return seconds(selected[name]["started_at"], selected[name]["completed_at"])

    def stage(name):
        step, = (s for s in selected[name]["steps"] if s["name"] == "Stage embedded kernel")
        return seconds(step["started_at"], step["completed_at"])

    serial = elapsed("Serial control")
    parallel = elapsed("Join and smoke")
    work = sum(runner(name) for name in ("Arm slice", "Intel slice", "Join and smoke"))
    overhead = parallel - max(stage("Arm slice"), stage("Intel slice"))
    print("## macOS sidecar trial")
    print(f"\nSource `{context['source']}`, run {context['run']}, attempt {context['attempt']}\n")
    print("| Method | Seconds from dashboard completion | macOS job-seconds |")
    print("| --- | ---: | ---: |")
    print(f"| Serial | {serial} | {runner('Serial control')} |")
    print(f"| Parallel | {parallel} | {work} |")
    print(f"\nElapsed seconds saved: {serial - parallel}.")
    print(f"Parallel seconds outside the longer slice stage: {overhead}.")


def main(mode):
    context = identity()
    if mode == "web":
        output("receipt", json.dumps(dict(context, producer="web", dashboard=dashboard_digest(DASHBOARD))))
        return

    # A report-only rerun can list retained jobs under the new attempt.
    # The dashboard producer's original receipt still identifies the sample.
    web = json.loads(os.environ["WEB_RECEIPT"])
    context["dashboard"] = web["dashboard"]
    if web != dict(context, producer="web"):
        raise ValueError("Unexpected dashboard producer or attempt")
    if mode == "report":
        report(context, json.load(sys.stdin)["jobs"])
    elif mode == "build":
        build(context, os.environ["GITHUB_JOB"])
    elif mode == "join":
        join(context, {job: json.loads(os.environ[f"{job.upper()}_RECEIPT"]) for job in SLICES})
    else:
        raise ValueError("Expected web, build, join or report")


if __name__ == "__main__":
    main(sys.argv[1])
