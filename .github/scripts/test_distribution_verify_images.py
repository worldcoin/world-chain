import argparse
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "verify_images", Path(__file__).with_name("distribution-verify-images.py")
)
verify_images = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify_images)

VERSION = "v2.12.0-rc.1"
COMMIT = "b" * 40


def digest(number):
    return f"sha256:{number:064x}"


class ReleaseImageReceipts(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.args = argparse.Namespace(candidate_run="123", version=VERSION, commit=COMMIT,
                                       output=Path(temporary.name) / "output")
        self.receipts = {
            arch: {
                "schema_version": 1,
                "commit": COMMIT,
                "version": VERSION,
                "platform": f"linux/{arch}",
                "input_digest": digest(10),
                "payload_digest": digest(11 + offset),
                "payload_tree_digest": digest(15 + offset),
                "images": {
                    variant: digest(20 + offset + index)
                    for index, variant in enumerate(verify_images.candidate.inputs.VARIANTS)
                },
            }
            for arch, offset in (("amd64", 0), ("arm64", 3))
        }

    def download(self, repo, run, name, directory):
        self.assertEqual((repo, run), ("worldcoin/world-chain", "123"))
        directory.mkdir()
        (directory / "receipt.json").write_text(json.dumps(self.receipts[name.removeprefix("candidate-")]))

    def resolve(self):
        with patch.object(verify_images.candidate, "action_run") as action_run, patch.object(
            verify_images.candidate, "download", side_effect=self.download
        ):
            verify_images.resolve(self.args)
        action_run.assert_called_once_with("worldcoin/world-chain", "123")

    def test_reads_both_platforms_from_the_selected_run(self):
        self.resolve()
        for arch, receipt in self.receipts.items():
            self.assertEqual(receipt, json.loads((self.args.output / f"{arch}.json").read_bytes()))

    def test_rejects_mixed_inputs_before_writing_evidence(self):
        self.receipts["arm64"]["input_digest"] = digest(99)
        with self.assertRaisesRegex(ValueError, "same build inputs"):
            self.resolve()
        self.assertFalse(self.args.output.exists())

    def test_rejects_a_receipt_for_a_different_release(self):
        self.receipts["arm64"]["commit"] = "c" * 40
        with self.assertRaisesRegex(ValueError, "different release or platform"):
            self.resolve()
        self.assertFalse(self.args.output.exists())

    def test_rejects_reused_image_indexes(self):
        self.receipts["arm64"]["images"]["op"] = self.receipts["amd64"]["images"]["op"]
        with self.assertRaisesRegex(ValueError, "digests must be distinct"):
            self.resolve()


class DockerPlatformReference(unittest.TestCase):
    registry = "registry.example/staging"
    pins = {"manifest_digest": digest(1), "config_digest": digest(2)}
    reference = f'{registry}@{pins["manifest_digest"]}'

    def test_pulls_and_returns_the_manifest_reference(self):
        with patch.object(verify_images, "docker", side_effect=["", json.dumps([self.reference]), "linux/arm64"]) as docker:
            self.assertEqual(self.reference, verify_images.pull_platform(self.registry, "linux/arm64", self.pins))
        self.assertEqual(docker.call_args_list[0].args, ("pull", "--platform", "linux/arm64", self.reference))
        self.assertTrue(all(call.args[-1] == self.reference for call in docker.call_args_list))

    def test_rejects_an_image_without_the_verified_manifest(self):
        different = self.registry + "@" + self.pins["config_digest"]
        with patch.object(verify_images, "docker", side_effect=["", json.dumps([different])]):
            with self.assertRaisesRegex(ValueError, "verified platform manifest"):
                verify_images.pull_platform(self.registry, "linux/arm64", self.pins)

    def test_rejects_the_wrong_image_platform(self):
        with patch.object(verify_images, "docker", side_effect=["", json.dumps([self.reference]), "linux/amd64"]):
            with self.assertRaisesRegex(ValueError, "platform does not match"):
                verify_images.pull_platform(self.registry, "linux/arm64", self.pins)


if __name__ == "__main__":
    unittest.main()
