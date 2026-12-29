"""Read-only Stable handoff. Record approval evidence and alert a private operator route."""

import argparse
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

REPO = "zeroclaw-labs/zeroclaw"
WORKFLOW = ".github/workflows/release-stable-manual.yml"
GATES = {
    "github-releases": "Create the public tag and GitHub release",
    "docker": "Push container images and floating tags",
    "crates-io": "Publish verified workspace packages",
}
ROUTES = ("primary", "fallback", "escalate")
MAX_FAILURES = 3
WAIT_LIMIT = timedelta(minutes=30)


def require(ok, message):
    if not ok:
        raise ValueError(message)


def read(path):
    result = subprocess.run(
        ["gh", "api", "--method", "GET", f"repos/{REPO}/{path}"],
        capture_output=True, text=True, timeout=45,
    )
    if result.returncode:
        raise ConnectionError("GitHub read failed. No decision inferred.")
    return json.loads(result.stdout)


def reviewer_policy(defaults, overrides):
    def login(name):
        require(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]*", name), "Expected a GitHub login.")
        return name.casefold()

    common = {login(name) for name in defaults}
    specific = {}
    for item in overrides:
        gate, sep, name = item.partition("=")
        require(sep and gate in GATES, "Expected ENVIRONMENT=LOGIN for a release gate.")
        specific.setdefault(gate, set()).add(login(name))
    policy = {gate: specific.get(gate, common) for gate in GATES}
    require(all(policy.values()), "Supply expected reviewers for every release environment.")
    return policy


def pending_gates(base, policy):
    pending = {}
    for row in read(base + "/pending_deployments"):
        gate = row["environment"]["name"]
        require(gate in GATES and gate not in pending, "Unknown or repeated release environment.")
        actors = [item["reviewer"] for item in row.get("reviewers", [])]
        names = sorted(a.get("login") or "team/" + a["slug"] for a in actors)
        pending[gate] = {
            "effect": GATES[gate], "reviewers": names, "expected_reviewers": sorted(policy[gate]),
            "reviewer_mismatch": {name.casefold() for name in names} != policy[gate],
            "team_membership_unverified": any(name.startswith("team/") for name in names),
        }
    return pending


def collect(run_id, sha, policy):
    base = f"actions/runs/{run_id}"
    run = read(base)
    require(run["id"] == run_id and run["repository"]["full_name"] == REPO
            and run["path"] == WORKFLOW and run["head_sha"] == sha,
            "Wrong run, repository, workflow or source SHA.")
    require(run["event"] == "workflow_dispatch" and run["head_branch"] == "master",
            "Expected a manual Stable dispatch on master.")
    attempt = run["run_attempt"]
    require(type(attempt) is int and attempt > 0, "Invalid run attempt.")
    pending = pending_gates(base, policy)
    decisions = []
    for entry in read(base + "/approvals"):
        actor = entry["user"]["login"]
        gates = sorted(e["name"] for e in entry["environments"])
        require(gates and set(gates) <= GATES.keys(), "Unknown or missing approval environment.")
        unexpected = [gate for gate in gates if actor.casefold() not in policy[gate]]
        decisions.append({"actor": actor, "state": entry["state"], "gates": gates,
                          "unexpected_actor": bool(unexpected), "unexpected_gates": unexpected})
    artifacts = read(base + "/artifacts?per_page=100")
    if len(artifacts["artifacts"]) != artifacts["total_count"]:
        raise ConnectionError("Incomplete artifact inventory.")
    expiry = min((a["expires_at"] for a in artifacts["artifacts"]), default=None)
    # The run can stay waiting while one of several pending gates is approved.
    refreshed = pending_gates(base, policy)
    after = read(base)
    require(after["head_sha"] == sha, "Source changed during collection.")
    if after["run_attempt"] != attempt or after["status"] != run["status"] or refreshed != pending:
        raise ConnectionError("Run changed during collection. Refresh the handoff.")
    return {"run": run_id, "attempt": attempt, "sha": sha,
            "url": f"https://github.com/{REPO}/actions/runs/{run_id}/attempts/{attempt}",
            "status": run["status"], "conclusion": run["conclusion"], "pending": pending,
            "decisions": decisions, "earliest_artifact_expiry": expiry,
            "expired_inputs": sorted(a["name"] for a in artifacts["artifacts"] if a["expired"])}


def send(program, payload):
    # Only the operator-supplied adapter knows where to deliver the private message.
    result = subprocess.run([str(program)], input=json.dumps(payload), text=True,
                            capture_output=True, timeout=30)
    require(result.returncode == 0 and result.stdout.strip() == "delivered",
            "Delivery unconfirmed. Check the private route before retrying.")


def deliver(folder, name, route, notifier, packet):
    # One reservation for all routes. An ambiguous primary must also block
    # fallback and escalation when the watcher restarts minutes later.
    reservation = folder.parent / (name + ".unconfirmed")
    marker = folder / f"{name}.{route}.delivered"
    if marker.exists():
        return True
    try:
        with reservation.open("x") as f:
            f.write(f"{folder.name} {route}\n")
        if marker.exists():
            reservation.unlink()
        else:
            send(notifier, packet)
            reservation.rename(marker)
        return True
    except (ValueError, OSError, subprocess.TimeoutExpired):
        print(f"HOLD. Confirm delivery for {name} before retrying. Inspect {reservation}.", file=sys.stderr)
        return False


def observe(root, snapshot, now, notifier=None):
    folder = root / str(snapshot["run"]) / str(snapshot["attempt"])
    folder.mkdir(parents=True, exist_ok=True, mode=0o700)
    observation = {**snapshot, "observed_at": now.isoformat()}
    # A later retry may return an empty approvals list. Keep each earlier read.
    with (folder / f"{now.strftime('%Y%m%dT%H%M%S%fZ')}.json").open("x") as f:
        json.dump(observation, f, indent=2)
    deadline = None
    hold = False
    for name, info in snapshot["pending"].items():
        first = folder / (name + ".waiting")
        try:
            with first.open("x") as f:
                f.write(now.isoformat())
        except FileExistsError:
            pass
        started = datetime.fromisoformat(first.read_text())
        gate_deadline = started + WAIT_LIMIT
        deadline = min(deadline, gate_deadline) if deadline else gate_deadline
        age = (now - started).total_seconds()
        # Local acknowledgement suppresses reminders, never approves a deployment.
        ack = folder / (name + ".ack")
        if now >= gate_deadline or (folder.parent / (name + ".unconfirmed")).exists():
            route = "hold"
            hold = True
        elif ack.exists():
            route = "acknowledged"
        else:
            route = "escalate" if age >= 900 else "fallback" if age >= 300 else "primary"
        packet = {"kind": "gate", "gate": name, "route": route, **info,
                  "first_seen": started.isoformat(),
                  **{key: snapshot[key] for key in ("url", "sha", "attempt", "earliest_artifact_expiry")}}
        print(json.dumps({**packet, "ack_file": str(ack)}), flush=True)
        if notifier and route in ROUTES and not deliver(folder, name, route, notifier, packet):
            hold = True  # Still process the other environments in this snapshot.
    return hold, deadline


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", type=int)
    parser.add_argument("--sha")
    parser.add_argument("--reviewer", action="append", default=[], metavar="LOGIN",
                        help="default expected login, repeat for alternatives")
    parser.add_argument("--gate-reviewer", action="append", default=[], metavar="ENVIRONMENT=LOGIN",
                        help="replace the default list for this gate, repeat for alternatives")
    parser.add_argument("--state-dir", type=Path)
    parser.add_argument("--notifier", type=Path, help="absolute path to a trusted private delivery adapter")
    parser.add_argument("--probe", action="store_true", help="test the three routes without accessing GitHub")
    parser.add_argument("--watch", action="store_true", help="observe every five minutes until terminal or hold")
    args = parser.parse_args()
    if args.notifier:
        require(args.notifier.is_absolute(), "The notifier path must be absolute.")
    if args.probe:
        require(args.notifier and not args.watch, "Probes require --notifier and cannot watch.")
        for route in ROUTES:
            send(args.notifier, {"kind": "probe", "route": route})
            print(f"{route} delivery confirmed by adapter")
        return 0
    require(args.run and args.run > 0 and re.fullmatch("[0-9a-f]{40}", args.sha or ""),
            "Supply a run ID and full source SHA.")
    require(args.state_dir, "Supply --state-dir.")
    policy = reviewer_policy(args.reviewer, args.gate_reviewer)
    failures = 0
    deadline = None
    while True:
        try:
            snapshot = collect(args.run, args.sha, policy)
        except (subprocess.TimeoutExpired, ConnectionError, json.JSONDecodeError):
            if not args.watch:
                raise
            failures += 1
            if failures >= MAX_FAILURES or (deadline and datetime.now(timezone.utc) >= deadline):
                print("HOLD. No consistent GitHub snapshot. Inspect the run before resuming.", file=sys.stderr)
                return 2
            print("Read failed or run changed. No decision inferred. Retrying in five minutes.", file=sys.stderr)
            time.sleep(300)
            continue
        failures = 0
        print(json.dumps(snapshot), flush=True)
        hold, deadline = observe(args.state_dir, snapshot, datetime.now(timezone.utc), args.notifier)
        if hold:
            print("HOLD. Arrange a fresh review. This tool makes no GitHub changes.", file=sys.stderr)
            return 2
        if snapshot["status"] == "completed" or not args.watch:
            return 0
        time.sleep(300)


if __name__ == "__main__":
    os.umask(0o077)
    try:
        sys.exit(main())
    except (ValueError, KeyError, OSError, subprocess.TimeoutExpired) as exc:
        raise SystemExit(f"Release handoff stopped: {exc}") from None
