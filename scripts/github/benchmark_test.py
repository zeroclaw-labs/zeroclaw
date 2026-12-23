"""Local, offline tests for the manual benchmark boundary and build order."""
import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("benchmark", HERE / "benchmark.py")
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class GateTest(unittest.TestCase):
    def setUp(self):
        self.env = dict(GITHUB_REPOSITORY=bench.REPOSITORY, GITHUB_REF="refs/heads/master",
                        GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_RUN_ATTEMPT="1",
                        GITHUB_ACTOR="operator", GITHUB_TRIGGERING_ACTOR="operator",
                        GITHUB_ACTOR_ID="11", GITHUB_RUN_ID="123", BENCH_SUITE="models",
                        BENCH_BASELINE="a"*40, BENCH_CANDIDATE="b"*40,
                        BENCH_HARNESS="c"*40, BENCH_RUNNER="macos-15")
        self.rule = dict(type="required_reviewers", prevent_self_review=True,
                         reviewers=[dict(type="User", reviewer=dict(type="User", id=i))
                                    for i in (11, 12, 13)])
        self.deploy = dict(name=bench.ENVIRONMENT, id=77, can_admins_bypass=False,
                           deployment_branch_policy=dict(custom_branch_policies=True,
                                                         protected_branches=False),
                           protection_rules=[self.rule])
        self.branches = dict(total_count=1, branch_policies=[dict(type="branch", name="master")])
        self.reviews = [dict(user=dict(id=12), state="approved", environments=[dict(id=77)])]

    def get(self, path):
        if path == "environments/core-benchmarks":
            return self.deploy
        if path == "environments/core-benchmarks/deployment-branch-policies":
            return self.branches
        if path == "actions/runs/123/approvals":
            return self.reviews
        if path.endswith("/branches-where-head"):
            if path.split("/")[1] == self.env["BENCH_CANDIDATE"]:
                return [dict(commit=dict(sha=self.env["BENCH_CANDIDATE"]))]
            return []
        if path.startswith("compare/"):
            return dict(merge_base_commit=dict(sha="a"*40))
        self.fail(path)

    def test_protected_request_and_approval(self):
        bench.authorize(self.env, get=self.get)
        bench.authorize(self.env, after_review=True, get=self.get)
        self.reviews = []
        with self.assertRaises(ValueError):
            bench.authorize(self.env, after_review=True, get=self.get)

    def test_rejects_wrong_event_rerun_and_bad_inputs_before_api(self):
        for k, v in [("GITHUB_REPOSITORY","fork/zeroclaw"), ("GITHUB_REF","refs/tags/master"),
                     ("GITHUB_EVENT_NAME","push"), ("GITHUB_RUN_ATTEMPT","2"),
                     ("GITHUB_TRIGGERING_ACTOR","other"), ("BENCH_CANDIDATE","master"),
                     ("BENCH_BASELINE","b"*40), ("BENCH_CANDIDATE","a"*40+"\n"),
                     ("BENCH_HARNESS","$(echo invalid)"), ("BENCH_SUITE","unknown"),
                     ("BENCH_RUNNER","self-hosted")]:
            with self.subTest(key=k), self.assertRaises(ValueError):
                bench.authorize({**self.env,k:v}, get=self.fail)

    def test_rejects_unrecognized_requester_and_detached_commit(self):
        for k,v in [("GITHUB_ACTOR_ID","9"), ("BENCH_BASELINE","d"*40)]:
            with self.subTest(key=k), self.assertRaises(ValueError):
                bench.authorize({**self.env,k:v}, get=self.get)

    def test_rejects_policy_drift(self):
        for obj,key,val in [(self.deploy,"can_admins_bypass",True),
                            (self.deploy,"protection_rules",[]),
                            (self.rule,"prevent_self_review",False),
                            (self.rule["reviewers"][0],"type","Team"),
                            (self.rule["reviewers"][1]["reviewer"],"type","Bot"),
                            (self.branches,"total_count",2),
                            (self.branches["branch_policies"][0],"type","tag")]:
            with self.subTest(key=key), patch.dict(obj,{key:val}), self.assertRaises(ValueError):
                bench.authorize(self.env,get=self.get)

    def test_rejects_wrong_approval(self):
        for key,val in [("user",{"id":11}),("user",{"id":99}),("state","rejected"),
                        ("environments",[{"id":78}])]:
            with self.subTest(key=key), patch.dict(self.reviews[0],{key:val}), self.assertRaises(ValueError):
                bench.authorize(self.env, after_review=True, get=self.get)

    def test_linux_cannot_request_darwin_counters(self):
        for suite in bench.DARWIN_ONLY:
            with self.assertRaises(ValueError):
                bench.check_request(dict(self.env,BENCH_SUITE=suite,BENCH_RUNNER="ubuntu-24.04"))

    def test_builds_one_arm_at_a_time_without_action_credentials(self):
        with tempfile.TemporaryDirectory() as tmp:
            env = dict(self.env, GITHUB_WORKSPACE=tmp, HOME=tmp, PATH=os.defpath,
                       GH_TOKEN="fake", GITHUB_ENV="unused", CARGO_TARGET_DIR="unused")
            compiled = []
            def fake_build(src,harness,dest,suite,child):
                self.assertTrue(src.is_dir())
                if compiled:
                    self.assertFalse(compiled[0].exists())
                self.assertEqual(harness,Path(tmp)/"harness")
                self.assertFalse({"GH_TOKEN","GITHUB_ENV","CARGO_TARGET_DIR"} & child.keys())
                compiled.append(src)
                dest.write_text("binary")
            revs = iter([env["BENCH_BASELINE"],env["BENCH_CANDIDATE"]])
            def git(args, **kwargs):
                return next(revs) if "rev-parse" in args else ""
            with patch.object(bench, "build", fake_build), patch.object(
                    subprocess,"check_output",git), patch.object(subprocess,"run") as measure:
                bench.measure(env)
                self.assertEqual(len(compiled),2)
                self.assertIn("ci/measure.py",measure.call_args.args[0])
                self.assertTrue(measure.call_args.kwargs["check"])
                self.assertTrue(all(not d.exists() for d in compiled))

    def test_wrong_checkout_never_builds(self):
        with patch.object(subprocess,"check_output",return_value="f"*40), patch.object(bench,"build") as build:
            with self.assertRaises(ValueError):
                bench.measure(dict(self.env,GITHUB_WORKSPACE="/tmp",PATH=os.defpath,HOME="/tmp"))
            build.assert_not_called()


if __name__ == "__main__":
    unittest.main()
