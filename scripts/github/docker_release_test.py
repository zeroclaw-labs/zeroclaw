"""Exercise Docker Publish's real Bash steps without a repository or network."""

import json
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path


WORKFLOW = (Path(__file__).resolve().parents[2] /
            ".github/workflows/docker-publish.yml").read_text()
REPO = "zeroclaw-labs/zeroclaw"
TAG = "v0.8.6"
SHA = "a" * 40
OTHER = "b" * 40
REF = "refs/heads/master"
STABLE = f"{REPO}/.github/workflows/release-stable-manual.yml@{REF}"
DIGEST = "sha256:" + "c" * 64


def body(marker):
    # Keep the indentation of an anchored run and never spill into a later step.
    offset = WORKFLOW.index(marker)
    start = WORKFLOW.rindex("\n      - ", 0, offset)
    step = WORKFLOW[start + 1:].split("\n      - ", 1)[0] + "\n"
    block = re.search(r"(?m)^        run: (?:&[\w-]+ )?\|\n((?: {10}.*\n|\n)+)", step)
    if not block:
        raise AssertionError(f"Missing shell body for {marker}")
    return textwrap.dedent(block[1])


# Limit subprocesses to known commands. A network command not covered by a
# fixture fails even if the host running this test has real credentials.
STUBS = r"""
git() {
    case "$1" in
        ls-remote)
            [[ "$*" == "ls-remote --exit-code --tags $GITHUB_SERVER_URL/$GITHUB_REPOSITORY.git refs/tags/$RELEASE_REF refs/tags/$RELEASE_REF^{}" ]] || return 2
            [[ -n "$REFS" ]] || return 2
            printf '%s\n' "$REFS"
            ;;
        rev-parse) [[ "$2" == HEAD ]] && echo "$HEAD_SHA" ;;
        *) return 3 ;;
    esac
}
gh() {
    [[ "$*" == "api repos/$GITHUB_REPOSITORY/releases/latest --jq .tag_name" && -n "$LATEST" ]] || return 1
    echo "$LATEST"
}
yq() { echo "$INCLUDE"; }
docker() { printf '%s\n' "$*" >> "$DOCKER_LOG"; }
"""


class DockerReleaseTest(unittest.TestCase):
    def exercise(self, marker, *, ok=True, **overrides):
        with tempfile.TemporaryDirectory() as root:
            tools = Path(root)
            for tool in ["awk", "jq"]:
                (tools / tool).symlink_to(shutil.which(tool))
            output = tools / "outputs"
            log = tools / "docker"
            env = dict(PATH=root, GITHUB_OUTPUT=str(output), DOCKER_LOG=str(log),
                       GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_SERVER_URL="https://example.invalid",
                       GITHUB_REPOSITORY=REPO, GITHUB_REF=REF, GITHUB_SHA=OTHER, GITHUB_REF_PROTECTED="true",
                       GITHUB_WORKFLOW_REF=f"{REPO}/.github/workflows/docker-publish.yml@{REF}",
                       PUSH="true", FLOATING="false", RELEASE_REF=TAG, LATEST="",
                       REFS=f"{SHA}\trefs/tags/{TAG}", STEMS="", HEAD_SHA=SHA,
                       SOURCE_REF=SHA, SOURCE_SHA=SHA, DIGEST=DIGEST,
                       IMAGE_NAME="ghcr.io/" + REPO, FLOATING_TAG="dist")
            env.update(overrides)
            result = subprocess.run(
                ["/bin/bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", STUBS + body(marker)],
                cwd=root, env=env, capture_output=True, text=True, timeout=5,
            )
            self.assertEqual(result.returncode == 0, ok, result.stderr)
            outputs = dict(line.split("=", 1) for line in output.read_text().splitlines()) if output.exists() else {}
            writes = log.read_text().splitlines() if log.exists() else []
            if not ok:
                self.assertEqual((outputs, writes), ({}, []))
            return outputs, writes, result.stderr

    def test_manual_publish_rejects_unverified_input_before_checkout(self):
        for value in ["", "master", SHA, "refs/tags/" + TAG, TAG + "-beta.1",
                      "v1.2.3\n::warning::injected", "v1.2.3"]:
            with self.subTest(value=value):
                _, _, error = self.exercise("id: resolve", ok=False, RELEASE_REF=value)
                self.assertEqual(error.splitlines(), [
                    "::error::Publishing requires an existing vX.Y.Z release tag in this repository."])
        for refs in ["", f"{SHA}\trefs/heads/{TAG}", f"bad\trefs/tags/{TAG}"]:
            with self.subTest(refs=refs):
                self.exercise("id: resolve", ok=False, REFS=refs)

    def test_recovery_peels_tags_and_keeps_old_builds_pinned(self):
        for refs in [f"{SHA}\trefs/tags/{TAG}",
                     f"{OTHER}\trefs/tags/{TAG}\n{SHA}\trefs/tags/{TAG}^{{}}"]:
            outputs, _, _ = self.exercise("id: resolve", REFS=refs)
            self.assertEqual(outputs, {"source_ref": SHA, "floating": "none"})
        # This release is older than Latest. A pinned repair is allowed.
        row = {"stem": "dist", "pinned_tag": "dist-" + TAG, "floating_tag": "dist"}
        outputs, _, _ = self.exercise("id: read", INCLUDE=json.dumps([row]), STEMS="dist")
        self.assertEqual(outputs["source_sha"], SHA)
        self.assertEqual(json.loads(outputs["include"]), [row])
        for change in [{"pinned_tag": "dist-v1.0.0"}, {"floating_tag": "other"}]:
            self.exercise("id: read", ok=False, INCLUDE=json.dumps([{**row, **change}]))
        self.exercise("id: read", ok=False, INCLUDE=json.dumps([row]), HEAD_SHA=OTHER)
        self.exercise("id: srcsha", ok=False, HEAD_SHA=OTHER)

    def test_tag_push_and_stable_caller_keep_automatic_publication(self):
        outputs, _, _ = self.exercise("id: resolve", GITHUB_EVENT_NAME="push", RELEASE_REF="",
                                      GITHUB_REF="refs/tags/v1.0.0-beta.1", PUSH="", REFS="")
        self.assertEqual(outputs, {"source_ref": OTHER, "floating": "build"})
        # A called workflow also sees a branch-push caller's original event.
        self.exercise("id: resolve", ok=False, GITHUB_EVENT_NAME="push", RELEASE_REF="master")
        outputs, _, _ = self.exercise("id: resolve", GITHUB_WORKFLOW_REF=STABLE,
                                      GITHUB_SHA=SHA, FLOATING="true")
        self.assertEqual(outputs, {"source_ref": SHA, "floating": "build"})
        self.exercise("id: resolve", ok=False, GITHUB_WORKFLOW_REF=STABLE, FLOATING="true")
        self.exercise("id: resolve", ok=False, GITHUB_WORKFLOW_REF=STABLE, FLOATING="true",
                      GITHUB_SHA=SHA, GITHUB_REF_PROTECTED="false")
        ref = "refs/heads/topic"
        self.exercise("id: resolve", ok=False, GITHUB_WORKFLOW_REF=STABLE.replace(REF, ref),
                      GITHUB_REF=ref, FLOATING="true", GITHUB_SHA=SHA, LATEST=TAG)

    def test_stable_creates_the_tag_at_the_dispatch_commit_before_calling_docker(self):
        stable = (Path(__file__).resolve().parents[2] /
                  ".github/workflows/release-stable-manual.yml").read_text()
        create = stable.split("      - name: Create tag and release\n", 1)[1].split("\n  redeploy-website:", 1)[0]
        self.assertIn("COMMIT_SHA: ${{ github.sha }}", create)
        self.assertIn('TAG: ${{ needs.validate.outputs.tag }}', create)
        self.assertIn('--target "$COMMIT_SHA"', create)
        caller = stable.split("\n  docker-matrix:\n", 1)[1].split("\n  docker:\n", 1)[0]
        self.assertIn("needs.publish.result == 'success'", caller)
        self.assertIn("release_ref: ${{ needs.validate.outputs.tag }}", caller)

    def test_dry_run_accepts_arbitrary_refs_without_a_release_lookup(self):
        for ref in ["", "testing", "feature/test", SHA]:
            outputs, _, _ = self.exercise("id: resolve", RELEASE_REF=ref, REFS="",
                                          PUSH="false", FLOATING="true")
            self.assertEqual(outputs, {"source_ref": ref or REF, "floating": "none"})

    def test_only_a_current_signed_digest_can_be_promoted(self):
        for latest in ["", "v0.8.7"]:
            self.exercise("id: resolve", ok=False, LATEST=latest, FLOATING="true")
        outputs, _, _ = self.exercise("id: resolve", LATEST=TAG, FLOATING="true")
        self.assertEqual(outputs["floating"], "promote")
        self.exercise("run: &promote-latest", ok=False, LATEST=TAG, DIGEST="")
        for suffix, alias in [("", "dist"), ("-zerorelay", "latest")]:
            image = "ghcr.io/" + REPO + suffix
            for latest in ["", "v0.8.7"]:
                self.exercise("run: &promote-latest", ok=False, IMAGE_NAME=image,
                              FLOATING_TAG=alias, LATEST=latest)
            _, writes, _ = self.exercise("run: &promote-latest", IMAGE_NAME=image,
                                         FLOATING_TAG=alias, LATEST=TAG)
            self.assertEqual(writes, [
                f"buildx imagetools create --prefer-index=false --tag {image}:{alias} {image}@{DIGEST}"])


if __name__ == "__main__":
    unittest.main()
