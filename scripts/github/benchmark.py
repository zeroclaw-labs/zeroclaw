"""Validate a Core request, then build and compare two reviewed ZeroClaw commits."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time


REPOSITORY = "zeroclaw-labs/zeroclaw"
ENVIRONMENT = "core-benchmarks"
SHA = re.compile("[0-9a-f]{40}")
SUITES = ("models", "resources", "listeners", "endurance", "size", "permissions")
DARWIN_ONLY = {"resources", "listeners", "endurance"}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def api(endpoint):
    # Retry only read-only requests. An unavailable API never grants access.
    for delay in (1, 2, 0):
        try:
            data = subprocess.check_output(
                ["gh", "api", "--hostname", "github.com", f"repos/{REPOSITORY}/{endpoint}"],
                timeout=25,
            )
            return json.loads(data)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            if not delay:
                raise
            time.sleep(delay)


def check_request(env):
    require(env["GITHUB_REPOSITORY"] == REPOSITORY and env["GITHUB_REF"] == "refs/heads/master"
            and env["GITHUB_EVENT_NAME"] == "workflow_dispatch", "Use Run workflow on master.")
    require(env["GITHUB_RUN_ATTEMPT"] == "1"
            and env["GITHUB_TRIGGERING_ACTOR"] == env["GITHUB_ACTOR"],
            "Re-runs are disabled. Submit a new request for approval.")
    require(env["GITHUB_ACTOR_ID"].isdecimal() and env["GITHUB_RUN_ID"].isdecimal(),
            "Invalid event identity.")
    suite = env["BENCH_SUITE"]
    runner = env["BENCH_RUNNER"]
    require(suite in SUITES and runner in {"macos-15", "ubuntu-24.04"}, "Invalid suite or runner.")
    require(runner == "macos-15" or suite not in DARWIN_ONLY, "This sampler needs macos-15.")
    for name in ("BENCH_BASELINE", "BENCH_CANDIDATE", "BENCH_HARNESS"):
        require(SHA.fullmatch(env[name]), "Use complete lowercase commit IDs.")
    require(env["BENCH_BASELINE"] != env["BENCH_CANDIDATE"], "Choose two different commits.")


def authorize(env, *, after_review=False, get=api):
    check_request(env)
    endpoint = f"environments/{ENVIRONMENT}"
    deployment = get(endpoint)
    require(deployment["name"] == ENVIRONMENT and deployment["can_admins_bypass"] is False,
            "Disable administrator bypass for the benchmark environment.")
    policy = deployment["deployment_branch_policy"]
    require(policy == {"custom_branch_policies": True, "protected_branches": False},
            "Use a custom deployment branch rule.")
    branches = get(f"{endpoint}/deployment-branch-policies")
    require(branches["total_count"] == 1 and
            [(b["type"], b["name"]) for b in branches["branch_policies"]] == [("branch", "master")],
            "Only the master branch may run benchmarks.")
    rules = [r for r in deployment["protection_rules"] if r["type"] == "required_reviewers"]
    require(len(rules) == 1 and rules[0]["prevent_self_review"] is True,
            "Enable independent approval by designated Core operators.")
    # Keep one operator list in the protected environment. Team membership,
    # collaborator permissions and labels are not evidence of Core admission.
    operators = set()
    for item in rules[0]["reviewers"]:
        user = item["reviewer"]
        require(item["type"] == "User" and user["type"] == "User", "Only individual human reviewers.")
        operators.add(user["id"])
    requester = int(env["GITHUB_ACTOR_ID"])
    require(len(operators) >= 2 and requester in operators, "A designated Core operator must request the run.")
    if after_review:
        reviews = get(f"actions/runs/{env['GITHUB_RUN_ID']}/approvals")
        require(any(
            review["state"] == "approved" and review["user"]["id"] in operators - {requester}
            and any(e["id"] == deployment["id"] for e in review["environments"])
            for review in reviews
        ), "No independent Core approval for this environment.")
    # GitHub can resolve a fork's commit through the parent repository.
    # Verify the candidate first. A baseline can also be an earlier revision
    # of the same upstream work, including work not yet merged into master.
    for key in ("BENCH_CANDIDATE", "BENCH_BASELINE"):
        rev = env[key]
        tips = get(f"commits/{rev}/branches-where-head")
        if not any(b["commit"]["sha"] == rev for b in tips):
            refs = ["master"]
            if key == "BENCH_BASELINE":
                refs.insert(0, env["BENCH_CANDIDATE"])
            # Page two omits the potentially large patch listing on page one.
            require(any(get(f"compare/{rev}...{head}?per_page=1&page=2")["merge_base_commit"]["sha"]
                        == rev for head in refs),
                    "Use upstream tips, master history or an ancestor of the reviewed candidate.")
        print(f"{key} {rev}", flush=True)


def build(src, harness, dest, suite, env):
    cargo = ["cargo", "+1.98.0", "build", "--release", "--locked", "-j", "3"]
    if suite == "permissions":
        binary = "zc_live_checks"
        probe = src / "crates/zeroclaw-config/src/bin" / binary
        probe.mkdir(parents=True, exist_ok=False)
        for name in ("main.rs", "acl.rs"):
            shutil.copyfile(harness / "findings/v4-live-checks" / name, probe / name)
        cargo += ["-p", "zeroclaw-config", "--bin", binary]
    else:
        binary = "zeroclaw"
        cargo += ["-p", binary, "--bin", binary, "--no-default-features",
                  "--features", "agent-runtime,gateway,channel-filesystem,channel-telegram,channel-slack"]
    subprocess.run(cargo, cwd=src, env=env, check=True)
    shutil.copy2(src / "target/release" / binary, dest)


def measure(env):
    check_request(env)
    workspace = Path(env["GITHUB_WORKSPACE"])
    harness = workspace / "harness"
    suite = env["BENCH_SUITE"]
    # No token, signing materials, persistent checkout credentials or writable
    # Actions command files in the environment of either build or probe.
    child = {k: env[k] for k in ("HOME", "PATH", "TMPDIR", "RUSTUP_HOME", "CARGO_HOME",
                                  "SDKROOT", "DEVELOPER_DIR", "LANG") if k in env}
    child.update(CARGO_INCREMENTAL="0", GIT_TERMINAL_PROMPT="0")
    with tempfile.TemporaryDirectory(prefix="zc-bench-", dir="/tmp") as tmp:
        root = Path(tmp)
        for arm in ("baseline", "candidate"):
            revision = env["BENCH_" + arm.upper()]
            # One target directory at a time on the hosted runner's small disk.
            with tempfile.TemporaryDirectory(dir=root) as source:
                src = Path(source)
                def git(*args):
                    return subprocess.check_output(["git", *args], cwd=src, text=True, env=child).strip()
                git("init", "-q")
                git("fetch", "--no-tags", "--depth=1", f"https://github.com/{REPOSITORY}.git", revision)
                git("checkout", "--detach", "FETCH_HEAD")
                require(git("rev-parse", "HEAD") == revision, "Fetched commit does not match request.")
                print(f"Building {arm} at {revision}", flush=True)
                build(src, harness, root / arm, suite, child)
        subprocess.run([sys.executable, "-B", "ci/measure.py", "--suite", suite,
                        "--baseline", root / "baseline", "--candidate", root / "candidate",
                        "--out", workspace / "out"], env=child, cwd=harness, check=True)


if __name__ == "__main__":
    mode, = sys.argv[1:]
    if mode in {"authorize", "approved"}:
        authorize(os.environ, after_review=mode == "approved")
    elif mode == "measure":
        measure(os.environ)
    else:
        raise SystemExit("Expected authorize, approved or measure.")
