"""Offline deployment fixtures. Do not contact a repository or a messaging service."""

import contextlib
import io
import json
from datetime import datetime, timedelta, timezone
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import release_handoff as handoff

NOW = datetime(2026, 1, 1, tzinfo=timezone.utc)
SHA = "a" * 40
RUN = {"id": 9, "run_attempt": 1, "head_sha": SHA, "event": "workflow_dispatch",
       "head_branch": "master", "path": handoff.WORKFLOW, "repository": {"full_name": handoff.REPO},
       "status": "waiting", "conclusion": None}
GATE = {"environment": {"name": "github-releases"}, "reviewers": [{"reviewer": {"login": "reviewer"}}]}
DOCKER = {**GATE, "environment": {"name": "docker"}}
POLICY = handoff.reviewer_policy(["reviewer"], [])
DECISION = {"user": {"login": "reviewer"}, "state": "approved", "comment": "omit this",
            "environments": [{"name": "docker"}]}
ARTIFACTS = {"total_count": 1, "artifacts": [
    {"name": "web-dist", "expires_at": "2026-01-02T00:00:00Z", "expired": False}]}


def snapshot(gates=None, decisions=None, run=None, after=None, refreshed=None, policy=POLICY):
    run = run or RUN
    gates = [GATE] if gates is None else gates
    with patch.object(handoff, "read", side_effect=[
        run, gates, [DECISION] if decisions is None else decisions,
        ARTIFACTS, gates if refreshed is None else refreshed, after or run,
    ]):
        return handoff.collect(9, SHA, policy)


class HandoffTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.folder = self.root / "9" / "1"
        self.stdout = io.StringIO()
        redirect = contextlib.redirect_stdout(self.stdout)
        redirect.__enter__()
        self.addCleanup(redirect.__exit__, None, None, None)

    def observe(self, minute, notifier=None, sample=None):
        hold, _ = handoff.observe(self.root, sample or snapshot(), NOW + timedelta(minutes=minute), notifier)
        return hold

    def test_preview_records_facts_without_contacting_anyone(self):
        with patch.object(handoff, "send") as send:
            self.observe(0)
            send.assert_not_called()
        entry = json.loads(next(self.folder.glob("*.json")).read_text())
        self.assertNotIn("omit this", str(entry))
        self.assertFalse(entry["pending"]["github-releases"]["reviewer_mismatch"])
        self.assertEqual(entry["earliest_artifact_expiry"], "2026-01-02T00:00:00Z")

    def test_all_github_calls_are_reads_for_the_expected_run(self):
        responses = (RUN, [GATE], [DECISION], ARTIFACTS, [GATE], RUN)
        def reply(command, **kwargs):
            self.assertEqual(command[:4], ["gh", "api", "--method", "GET"])
            self.assertTrue(command[4].startswith("repos/zeroclaw-labs/zeroclaw/actions/runs/9"))
            return subprocess.CompletedProcess(command, 0, json.dumps(next(rows)))
        rows = iter(responses)
        with patch.object(handoff.subprocess, "run", side_effect=reply) as gh:
            handoff.collect(9, SHA, POLICY)
        self.assertEqual(gh.call_count, 6)
        self.assertEqual(sum(c.args[0][-1].endswith("/pending_deployments") for c in gh.call_args_list), 2)

    def test_refuses_wrong_source_workflow_fork_and_branch(self):
        for invalid in ({"head_sha": "b"*40}, {"path": ".github/workflows/other.yml"},
                        {"repository": {"full_name": "elsewhere/repo"}}, {"head_branch": "feature"},
                        {"event": "push", "head_branch": "v1.2.3"}, {"event": "push", "head_branch": None}):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                snapshot(run={**RUN, **invalid})

    def test_reviewer_drift_and_unexpected_approver_are_visible(self):
        extra = {"reviewer": {"slug": "another-team"}}
        result = snapshot([{**GATE, "reviewers": GATE["reviewers"]+[extra]}],
                          [{**DECISION, "user": {"login": "other"}}])
        self.assertTrue(result["pending"]["github-releases"]["reviewer_mismatch"])
        self.assertTrue(result["pending"]["github-releases"]["team_membership_unverified"])
        self.assertTrue(result["decisions"][0]["unexpected_actor"])

    def test_per_gate_reviewers_replace_defaults_and_apply_to_each_decision(self):
        policy = handoff.reviewer_policy(["Reviewer"], ["docker=builder", "docker=backup"])
        self.assertEqual(policy["crates-io"], {"reviewer"})
        docker = {**DOCKER, "reviewers": [{"reviewer": {"login": name}} for name in ["BACKUP", "builder"]]}
        joint = {**DECISION, "environments": [GATE["environment"], DOCKER["environment"]]}
        sample = snapshot([GATE, docker], [], refreshed=[docker, GATE], policy=policy)
        self.assertFalse(any(g["reviewer_mismatch"] for g in sample["pending"].values()))
        self.assertEqual(snapshot([], [joint], policy=policy)["decisions"][0]["unexpected_gates"], ["docker"])
        for invalid in ["docker=team/operators", "other=owner", "docker=", "docker"]:
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                handoff.reviewer_policy(["owner"], [invalid])
        with self.assertRaises(ValueError):
            handoff.reviewer_policy([], ["docker=operator"])

    def test_gate_approved_while_another_stays_pending_discards_stale_snapshot(self):
        with self.assertRaises(ConnectionError):
            snapshot([GATE, DOCKER], refreshed=[GATE])
        with patch.object(handoff, "send") as send:
            self.observe(0, "/adapter", snapshot([GATE]))
        self.assertEqual([c.args[1]["gate"] for c in send.call_args_list], ["github-releases"])

    def test_race_and_retry_do_not_erase_previous_decisions(self):
        again = {**RUN, "run_attempt": 2}
        self.observe(0)
        with self.assertRaises(ConnectionError):
            snapshot(after=again)
        self.observe(1, sample=snapshot(run=again, decisions=[], gates=[]))
        self.assertIn("approved", next(self.folder.glob("*.json")).read_text())
        self.assertNotIn("approved", next((self.root / "9" / "2").glob("*.json")).read_text())

    def test_reminders_are_one_shot_until_hold(self):
        with patch.object(handoff, "send") as send:
            for minute in (0, 1, 5, 10, 15, 20, 25):
                self.assertFalse(self.observe(minute, "/adapter"))
            self.assertTrue(self.observe(30, "/adapter"))
        self.assertEqual([c.args[1]["route"] for c in send.call_args_list],
                         ["primary", "fallback", "escalate"])
        self.assertNotIn("ack_file", send.call_args.args[1])

    def test_ack_mutes_reminders_without_approving(self):
        with patch.object(handoff, "send") as send:
            self.observe(0, "/adapter")
            (self.folder / "github-releases.ack").touch()
            self.observe(5, "/adapter")
            self.assertTrue(self.observe(30, "/adapter"))
            self.assertEqual(send.call_count, 1)
        self.assertIn("acknowledged", self.stdout.getvalue())

    def test_ambiguous_delivery_holds_across_routes_and_retries_but_other_gates_still_alert(self):
        with patch.object(handoff, "send", side_effect=[subprocess.TimeoutExpired("fixture", 1), None]) as send, \
                contextlib.redirect_stderr(io.StringIO()):
            self.assertTrue(self.observe(0, "/adapter", snapshot([GATE, DOCKER], [])))
            self.assertEqual([c.args[1]["gate"] for c in send.call_args_list], ["github-releases", "docker"])
            self.assertTrue((self.folder / "docker.primary.delivered").exists())
            self.assertFalse((self.folder / "github-releases.primary.delivered").exists())
            for minute in (1, 5, 15):
                self.assertTrue(self.observe(minute, "/adapter"))
            (self.folder / "github-releases.ack").touch()
            self.assertTrue(self.observe(16, "/adapter"))
            self.assertTrue(self.observe(17, "/adapter", snapshot(run={**RUN, "run_attempt": 2})))
            self.assertTrue((self.folder.parent / "github-releases.unconfirmed").exists())
            self.assertEqual(send.call_count, 2)

    def test_probe_and_unconfirmed_delivery(self):
        with patch("sys.argv", ["tool", "--probe", "--notifier", "/adapter"]), \
                patch.object(handoff, "read") as gh, patch.object(handoff, "send") as send:
            self.assertEqual(handoff.main(), 0)
            gh.assert_not_called()
            self.assertEqual([c.args[1]["route"] for c in send.call_args_list], list(handoff.ROUTES))
        with patch.object(handoff.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, "")):
            with self.assertRaises(ValueError):
                handoff.send("/adapter", {})

    def test_watch_stops_on_completion_after_transient_error(self):
        done = snapshot(run={**RUN, "status": "completed", "conclusion": "success"}, gates=[])
        with patch("sys.argv", ["tool", "--run", "9", "--sha", SHA, "--state-dir", str(self.root),
                                "--reviewer", "reviewer", "--watch"]), \
                patch.object(handoff, "collect", side_effect=[ConnectionError(), done]), \
                patch.object(handoff.time, "sleep") as sleep, contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(handoff.main(), 0)
        sleep.assert_called_once_with(300)

    def test_watch_holds_after_three_unavailable_reads(self):
        with patch("sys.argv", ["tool", "--run", "9", "--sha", SHA, "--state-dir", str(self.root),
                                "--reviewer", "reviewer", "--watch"]), \
                patch.object(handoff, "collect", side_effect=ConnectionError()), \
                patch.object(handoff.time, "sleep") as sleep, contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(handoff.main(), 2)
        self.assertEqual(sleep.call_count, 2)

    def test_outage_does_not_extend_observed_gate_deadline(self):
        with patch("sys.argv", ["tool", "--run", "9", "--sha", SHA, "--state-dir", str(self.root),
                                "--reviewer", "reviewer", "--watch"]), \
                patch.object(handoff, "collect", side_effect=[snapshot(), ConnectionError()]), \
                patch.object(handoff, "datetime", wraps=datetime) as clock, \
                patch.object(handoff.time, "sleep") as sleep, contextlib.redirect_stderr(io.StringIO()):
            clock.now.side_effect = [NOW, NOW + timedelta(minutes=30)]
            self.assertEqual(handoff.main(), 2)
        sleep.assert_called_once_with(300)


if __name__ == "__main__":
    unittest.main()
