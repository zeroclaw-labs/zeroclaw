#!/usr/bin/env python3
"""Report the mutants in a change's own lines that no test catches.

cargo-mutants rewrites one expression or function body at a time and reruns
the tests of the crate it is in. A mutant that every test still passes with is
a line the change added or edited that no test pins down.

This is a report. It exits 0 whatever the tests catch, and exits 1 only when
the tool itself could not run.

Only mutants inside the diff against `--base` are tried. A change that yields
more than `--budget` mutants is sampled with one cargo-mutants shard, and the
run stops at `--time-limit-minutes`; the summary says how many were tried.

A mutant in code behind a feature that the crate's default test build leaves
out is never compiled, so it is reported as not caught.
"""

from __future__ import annotations

import argparse
import math
import os
import signal
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

OUTCOMES = ("caught", "missed", "timeout", "unviable")

# cargo-mutants exit statuses that still describe a completed report.
ALL_CAUGHT = 0
SOME_MISSED = 2
SOME_TIMED_OUT = 3
BASELINE_FAILED = 4
REPORTED = {ALL_CAUGHT, SOME_MISSED, SOME_TIMED_OUT, BASELINE_FAILED}

MAX_LISTED = 50


class ToolError(Exception):
    """cargo-mutants or git could not run."""


@dataclass
class Report:
    listed: int
    shard: str | None = None
    status: int | None = None
    stopped_at_limit: bool = False
    outcomes: dict[str, list[str]] = field(default_factory=lambda: {name: [] for name in OUTCOMES})

    @property
    def tried(self) -> int:
        return sum(len(lines) for lines in self.outcomes.values())


def shard_for(listed: int, budget: int) -> str | None:
    """Pick one shard so that about `budget` mutants are tried."""
    if budget <= 0:
        raise ValueError("budget must be positive")
    if listed <= budget:
        return None
    return f"0/{math.ceil(listed / budget)}"


def read_outcomes(mutants_out: Path) -> dict[str, list[str]]:
    outcomes: dict[str, list[str]] = {}
    for name in OUTCOMES:
        path = mutants_out / f"{name}.txt"
        lines = path.read_text().splitlines() if path.is_file() else []
        outcomes[name] = [line.strip() for line in lines if line.strip()]
    return outcomes


def render(report: Report, base: str) -> str:
    lines = ["## Mutation report", ""]
    if report.listed == 0:
        lines.append(f"No mutants in the lines changed against `{base}`.")
        return "\n".join(lines) + "\n"

    if report.status == BASELINE_FAILED:
        lines.append(
            "The tests fail before any mutant is applied, so no mutant was tried. "
            "See the test jobs for the failure."
        )
        return "\n".join(lines) + "\n"

    lines.append(
        f"{report.tried} of {report.listed} mutants in the lines changed against "
        f"`{base}` were tried."
    )
    if report.shard:
        lines.append(f"The change was sampled with shard `{report.shard}`.")
    if report.stopped_at_limit:
        lines.append("The run stopped at its time limit.")
    lines += ["", "| Outcome | Mutants |", "|---|---|"]
    for name in OUTCOMES:
        lines.append(f"| {name} | {len(report.outcomes[name])} |")

    for name, heading in (
        ("missed", "Not caught by any test"),
        ("timeout", "Timed out"),
    ):
        found = report.outcomes[name]
        if not found:
            continue
        lines += ["", f"### {heading}", ""]
        lines += [f"- `{line}`" for line in found[:MAX_LISTED]]
        if len(found) > MAX_LISTED:
            lines.append(f"- and {len(found) - MAX_LISTED} more in `{name}.txt`")

    lines += [
        "",
        "A mutant that is not caught is an edit to the changed code that every test "
        "still passes with. Unviable mutants did not compile. This report does not "
        "affect `CI Required Gate`.",
    ]
    return "\n".join(lines) + "\n"


def write_diff(base: str, path: Path) -> bool:
    result = subprocess.run(
        ["git", "diff", base, "HEAD", "--", "*.rs"],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise ToolError(f"git diff against {base} failed: {result.stderr.strip()}")
    path.write_text(result.stdout)
    return bool(result.stdout.strip())


def list_mutants(diff: Path) -> int:
    result = subprocess.run(
        ["cargo", "mutants", "--workspace", "--in-diff", str(diff), "--list", "--colors", "never"],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise ToolError(f"cargo mutants --list failed: {result.stderr[-2000:]}")
    return sum(1 for line in result.stdout.splitlines() if line.strip())


def run_mutants(
    diff: Path, output: Path, shard: str | None, in_place: bool, jobs: int, limit_seconds: int
) -> tuple[int, bool]:
    command = [
        "cargo",
        "mutants",
        "--workspace",
        "--in-diff",
        str(diff),
        "--colors",
        "never",
        "--output",
        str(output),
    ]
    # cargo-mutants refuses --jobs with --in-place: one checkout, one job.
    command += ["--in-place"] if in_place else ["--jobs", str(jobs)]
    if shard:
        command += ["--shard", shard]

    process = subprocess.Popen(command)
    try:
        return process.wait(timeout=limit_seconds), False
    except subprocess.TimeoutExpired:
        # An interrupt lets cargo-mutants finish writing its outcome files.
        process.send_signal(signal.SIGINT)
        try:
            process.wait(timeout=120)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        return SOME_TIMED_OUT, True


def build_report(args: argparse.Namespace) -> Report:
    args.output.mkdir(parents=True, exist_ok=True)
    diff = args.output / "change.diff"
    if not write_diff(args.base, diff):
        return Report(listed=0)

    listed = list_mutants(diff)
    if listed == 0:
        return Report(listed=0)

    shard = shard_for(listed, args.budget)
    status, stopped = run_mutants(
        diff, args.output, shard, args.in_place, args.jobs, args.time_limit_minutes * 60
    )
    if status not in REPORTED:
        raise ToolError(f"cargo mutants exited {status}")
    return Report(
        listed=listed,
        shard=shard,
        status=status,
        stopped_at_limit=stopped,
        outcomes=read_outcomes(args.output / "mutants.out"),
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", required=True, help="commit the change is compared against")
    parser.add_argument("--output", type=Path, default=Path("target/mutants-report"))
    parser.add_argument("--budget", type=int, default=40, help="most mutants to try")
    parser.add_argument("--time-limit-minutes", type=int, default=40)
    parser.add_argument("--jobs", type=int, default=1, help="ignored with --in-place")
    parser.add_argument(
        "--in-place",
        action="store_true",
        help="mutate this checkout instead of a copy, so one target directory is reused",
    )
    args = parser.parse_args(argv)

    try:
        report = build_report(args)
    except ToolError as error:
        print(f"::error::Mutation report did not run: {error}")
        return 1

    summary = render(report, args.base)
    print(summary)
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as handle:
            handle.write(summary)
    return 0


if __name__ == "__main__":
    sys.exit(main())
