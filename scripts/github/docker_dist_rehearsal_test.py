"""Offline checks for the disposable Docker dist rehearsal."""

import hashlib
import io
import json
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import docker_dist_rehearsal as dist


SOURCE = "a" * 40
PLATFORMS = ["linux/amd64", "linux/arm64"]
FLOWS = dist.ROOT / ".github/workflows"


def fixture(path, architectures=("amd64", "arm64"), *, single=False, source=SOURCE,
            damage=None, wrong_platform=False):
    """Write a Buildx-style OCI layout with a root descriptor and shared layer."""
    files = {"oci-layout": b'{"imageLayoutVersion":"1.0.0"}'}

    def blob(media, value):
        payload = value if isinstance(value, bytes) else json.dumps(value).encode()
        digest = hashlib.sha256(payload).hexdigest()
        files["blobs/sha256/" + digest] = b"0" * len(payload) if damage == media else payload
        return {"mediaType": media, "size": len(payload), "digest": "sha256:" + digest}

    layer = blob(dist.OCI + "layer.v1.tar+gzip", b"opaque layer")
    images = []
    for arch in architectures:
        platform = {"os": "linux", "architecture": arch}
        config = blob(dist.CONFIG, {**platform, "config": {"Labels": {dist.REVISION: source}}})
        image = blob(dist.MANIFEST, {"schemaVersion": 2, "config": config, "layers": [layer]})
        if not single:
            image["platform"] = dict(platform, architecture="s390x") if wrong_platform else platform
        images.append(image)
    root = images[0] if single else blob(dist.INDEX, {"schemaVersion": 2, "manifests": images})
    files["index.json"] = json.dumps({"schemaVersion": 2, "manifests": [root]}).encode()
    with tarfile.open(path, "w") as archive:
        for name, payload in files.items():
            member = tarfile.TarInfo(name)
            member.size = len(payload)
            archive.addfile(member, io.BytesIO(payload))
    return root["digest"]


class DistRehearsalTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.archive = self.tmp / "candidate.tar"

    def test_local_export_uses_published_recipe(self):
        publisher = (FLOWS / "docker-publish.yml").read_text()
        for binding in ("context: .", "file: ${{ matrix.dockerfile }}",
                        "platforms: ${{ matrix.platforms }}", "ZEROCLAW_CARGO_FLAGS=${{ matrix.flags }}",
                        "ZEROCLAW_BUILD_ID=${{ steps.srcsha.outputs.sha }}", "max-parallelism = 1"):
            self.assertIn(binding, publisher)

        row = dist.recipe(dist.tomllib.loads(dist.MATRIX.read_text()))
        with patch.object(dist.subprocess, "check_output", side_effect=[SOURCE, ""]), \
                patch.object(dist.platform, "machine", return_value="x86_64"), \
                patch.object(dist.subprocess, "run") as run:
            digest = fixture(self.archive)
            (self.tmp / "metadata.json").write_text(json.dumps({"containerimage.digest": digest}))
            receipt = dist.rehearse("cross", SOURCE, self.tmp)
        self.assertEqual(receipt["root"], digest)
        self.assertEqual(set(receipt["manifests"]), set(PLATFORMS))
        self.assertTrue((self.tmp / (digest[7:] + ".tar")).is_file())
        run.assert_called_once_with([
            "docker", "buildx", "build", "--platform", row["platforms"], "--file", row["dockerfile"],
            "--build-arg", "ZEROCLAW_CARGO_FLAGS=" + row["flags"],
            "--build-arg", "ZEROCLAW_BUILD_ID=" + SOURCE,
            "--label", dist.REVISION + "=" + SOURCE, "--provenance=false",
            "--metadata-file", str(self.tmp / "metadata.json"),
            "--output", f"type=oci,dest={self.archive}", ".",
        ], cwd=dist.ROOT, check=True)

    def test_unexpected_checkout_or_runner_stops_before_build(self):
        for answers in (["b" * 40], [SOURCE, " M Dockerfile"], [SOURCE, ""]):
            with self.subTest(answers=answers), \
                    patch.object(dist.subprocess, "check_output", side_effect=answers), \
                    patch.object(dist.platform, "machine", return_value="x86_64"), \
                    patch.object(dist.subprocess, "run") as run:
                with self.assertRaises(ValueError):
                    dist.rehearse("arm64", SOURCE, self.tmp)
                run.assert_not_called()

    def test_single_architecture_export(self):
        for arch in ("amd64", "arm64"):
            target = "linux/" + arch
            root = fixture(self.archive, [arch], single=True)
            self.assertEqual(dist.verify(self.archive, root, SOURCE, [target]), {target: root})

    def test_wrong_source_or_root(self):
        root = fixture(self.archive)
        with self.assertRaisesRegex(ValueError, "Source revision"):
            dist.verify(self.archive, root, "b" * 40, PLATFORMS)
        with self.assertRaisesRegex(ValueError, "Buildx digest"):
            dist.verify(self.archive, "sha256:" + "0" * 64, SOURCE, PLATFORMS)

    def test_every_referenced_blob_is_hashed(self):
        for media in (dist.INDEX, dist.MANIFEST, dist.CONFIG, dist.OCI + "layer.v1.tar+gzip"):
            with self.subTest(media=media):
                root = fixture(self.archive, damage=media)
                with self.assertRaisesRegex(ValueError, "blob digest"):
                    dist.verify(self.archive, root, SOURCE, PLATFORMS)

    def test_invalid_platform_set_or_descriptor(self):
        for arches in (["amd64"], ["arm64", "arm64"], ["amd64", "s390x"]):
            with self.subTest(arches=arches):
                root = fixture(self.archive, arches)
                with self.assertRaisesRegex(ValueError, "platform"):
                    dist.verify(self.archive, root, SOURCE, PLATFORMS)
        root = fixture(self.archive, wrong_platform=True)
        with self.assertRaisesRegex(ValueError, "Platform mismatch"):
            dist.verify(self.archive, root, SOURCE, PLATFORMS)

    def test_manual_workflow_keeps_outputs_local(self):
        workflow = (FLOWS / "docker-dist-rehearsal.yml").read_text()
        self.assertIn("on:\n  workflow_dispatch:", workflow)
        self.assertIn("permissions:\n  contents: read", workflow)
        self.assertIn("github.ref == 'refs/heads/master' && github.ref_protected", workflow)
        self.assertIn("persist-credentials: false", workflow)
        self.assertIn("max-parallelism = 1", workflow)
        self.assertIn('inputs.compare_native && \'["cross","amd64","arm64"]\' || \'["cross"]\'', workflow)
        self.assertIn("dist_runner_memory.sh prepare", workflow)
        self.assertIn("always() && steps.dist_memory.outcome == 'success'", workflow)
        self.assertIn("dist_runner_memory.sh cleanup", workflow)
        for forbidden in (": write", "secrets.", "login-action", "upload-artifact", "--push",
                          "workflow_call:", "push:", "pull_request:", "release:"):
            self.assertNotIn(forbidden, workflow)


if __name__ == "__main__":
    unittest.main()
