"""Compare serial and split builds of the universal macOS desktop kernel."""

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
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


def timings_dir():
    return Path(os.environ["RUNNER_TEMP"]) / "sidecar-timings"


def targets(job):
    return [SLICES[name][0] for name in (SLICES if job == "serial" else [job])]


def measure(command):
    # This mode runs in a fresh interpreter for each invocation. Cargo is
    # the only child, so RUSAGE_CHILDREN does not include an earlier slice.
    import resource

    job = os.environ["GITHUB_JOB"]
    target = command[command.index("--target") + 1]
    if target not in targets(job) or command[:2] not in (["cargo", "run"], ["cargo", "build"]):
        raise ValueError("Unexpected sidecar timing command")
    phase = "compile" if command[1] == "build" else "resolve"
    root = timings_dir()
    if phase == "compile":
        # Cargo overwrites this alias during the second serial build.
        html = Path("target/cargo-timings/cargo-timing.html")
        if html.exists() or html.is_symlink():
            raise ValueError("Stale Cargo timing report")
        command = [*command, "--timings"]
    start = time.monotonic_ns()
    result = subprocess.run(command)
    wall_ms = (time.monotonic_ns() - start) // 1_000_000
    if result.returncode:
        raise SystemExit(result.returncode)
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    # Darwin reports ru_maxrss in bytes. It is not aggregate process-tree RSS.
    rss = usage.ru_maxrss if sys.platform == "darwin" and usage.ru_maxrss > 0 else None
    row = dict(target=target, phase=phase, wall_ms=wall_ms,
               cpu_ms=round((usage.ru_utime + usage.ru_stime) * 1000), maxrss_bytes=rss)
    if phase == "compile":
        name = f"{job}-{target}.html"
        # Preserve the report itself even if Cargo uses a relative alias.
        shutil.copyfile(html, root / name)
        html.unlink()
        row.update(html=name, sha256=digest(root / name))
    with (root / "phases.jsonl").open("a", encoding="utf-8") as stream:
        print(json.dumps(row), file=stream)


def timing_rows(context, job, receipt):
    rows = receipt["rows"]
    if receipt != dict(context, producer=job, rows=rows):
        raise ValueError("Unexpected timing source, dashboard or attempt")
    expected = [(target, phase) for target in targets(job) for phase in ("resolve", "compile")]
    if [(r["target"], r["phase"]) for r in rows] != expected:
        raise ValueError("Missing, repeated or out-of-order sidecar phase")
    for row in rows:
        fields = {"target", "phase", "wall_ms", "cpu_ms", "maxrss_bytes"}
        if row["phase"] == "compile":
            fields.update(("html", "sha256"))
            if (row["html"] != f"{job}-{row['target']}.html"
                    or not re.fullmatch("[0-9a-f]{64}", row["sha256"])):
                raise ValueError("Invalid Cargo timing report reference")
        if set(row) != fields:
            raise ValueError("Unexpected timing fields")
        for key in ("wall_ms", "cpu_ms", "maxrss_bytes"):
            value = row[key]
            if key == "maxrss_bytes" and value is None:
                continue
            if type(value) is not int or value < 0:
                raise ValueError("Invalid sidecar measurement")
    return rows


def build(context, job):
    if context["dashboard"] != dashboard_digest(DASHBOARD):
        raise ValueError("Unexpected dashboard contents")
    root = timings_dir()
    root.mkdir()
    target = UNIVERSAL if job == "serial" else SLICES[job][0]
    subprocess.run(
        ["bash", "scripts/desktop/prepare-kernel.sh", "--target", target,
         "--distribution", "dist", "--features", "embedded-web", "--trial-timings"],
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
    rows = [json.loads(line) for line in (root / "phases.jsonl").read_text().splitlines()]
    receipt = dict(context, producer=job, rows=rows)
    reports = {row["html"]: row["sha256"] for row in timing_rows(context, job, receipt)
               if row["phase"] == "compile"}
    if {p.name: digest(p) for p in root.glob("*.html")} != reports:
        raise ValueError("Mismatched Cargo timing reports")
    encoded = json.dumps(receipt, sort_keys=True)
    (root / "timings.json").write_text(encoded + "\n", encoding="utf-8")
    output("timings", encoded)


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
    phases = {job: timing_rows(context, job, json.loads(os.environ[f"{job.upper()}_TIMINGS"]))
              for job in ("serial", "arm", "intel")}
    print("## macOS sidecar trial")
    print(f"\nSource `{context['source']}`, run {context['run']}, attempt {context['attempt']}\n")
    print("| Method | Seconds from dashboard completion | macOS job-seconds |")
    print("| --- | ---: | ---: |")
    print(f"| Serial | {serial} | {runner('Serial control')} |")
    print(f"| Parallel | {parallel} | {work} |")
    print(f"\nElapsed seconds saved: {serial - parallel}.")
    print(f"Parallel seconds outside the longer slice stage: {overhead}.")
    print("\n| Job | Target | Cargo phase | Wall s | CPU s | Max RSS MiB |")
    print("| --- | --- | --- | ---: | ---: | ---: |")
    for job, rows in phases.items():
        for row in rows:
            rss = row["maxrss_bytes"]
            memory = f"{rss / 2**20:.1f}" if rss is not None else "unavailable"
            print(f"| {job} | {row['target']} | {row['phase']} | "
                  f"{row['wall_ms'] / 1000:.3f} | {row['cpu_ms'] / 1000:.3f} | {memory} |")
    print("\nMax RSS is Darwin's child resource statistic. Concurrent memory usage may differ.")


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
    if sys.argv[1] == "measure":
        measure(sys.argv[2:])
    else:
        main(sys.argv[1])
