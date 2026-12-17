import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import tempfile
import textwrap
import unittest
from unittest.mock import patch
import zipfile

from test_distribution_inputs import component_source_inputs
from test_distribution_package import payloads

spec = importlib.util.spec_from_file_location(
    "candidate", Path(__file__).with_name("distribution-candidate.py")
)
candidate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(candidate)

VERSION = "v2.12.0-rc.2"
COMMIT = "1" * 40
DIGEST = "sha256:" + "a" * 64


class CandidateTest(unittest.TestCase):
    def test_stage_uses_attested_registry_export_and_pulls_the_verified_manifest(self):
        registry = "staging.example/repo"
        public = "ghcr.io/worldcoin/world-chain:combined-v2.12.0-rc.2"
        staged = f"{registry}:candidate-42-1-arm64-combined"
        platform = "linux/arm64"
        child = "sha256:" + "b" * 64
        reference = f"{registry}@{child}"

        def fake_run(*args, **_):
            if args[:3] == ("docker", "buildx", "build"):
                metadata = Path(args[args.index("--metadata-file") + 1])
                metadata.write_text(json.dumps({"containerimage.digest": DIGEST}))

        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            with patch.object(candidate, "run", side_effect=fake_run) as run, \
                    patch.object(candidate.images, "inspect", return_value=(DIGEST[7:], {})) as readback, \
                    patch.object(candidate.images, "platform_manifest", return_value={"manifest_digest": child}) as inspect, \
                    patch.object(candidate.images, "attestation_manifest") as attest:
                self.assertEqual(
                    candidate.stage_image(root, registry, "candidate-42-1-arm64", "combined", platform, root, public),
                    (DIGEST, reference),
                )
                build, load, tag, push, pull = run.call_args_list
                self.assertEqual(build.args[:4], ("docker", "buildx", "build", "--output"))
                self.assertEqual(build.args[4], f"type=oci,dest={load.args[3]}")
                self.assertEqual(load.args[:3], ("docker", "load", "--input"))
                self.assertIn("--provenance=mode=min", build.args)
                self.assertIn(public, build.args)
                self.assertNotIn(staged, build.args)
                self.assertEqual(tag.args, ("docker", "tag", public, staged))
                self.assertEqual(push.args, ("docker", "push", staged))
                self.assertEqual(pull.args, ("docker", "pull", "--platform", platform, reference))
                readback.assert_called_once_with(staged)
                inspect.assert_called_once_with(registry, DIGEST, platform)
                attest.assert_called_once_with(registry, DIGEST, child)

                run.reset_mock()
                attest.side_effect = ValueError("unbound attestation")
                with self.assertRaisesRegex(ValueError, "unbound attestation"):
                    candidate.stage_image(root, registry, "candidate-42-1-arm64", "combined", platform, root, public)
                self.assertEqual(run.call_count, 4)

    def test_receipt_rejects_platform_or_image_swap(self):
        value = {
            "schema_version": 1, "commit": COMMIT, "version": VERSION,
            "platform": "linux/arm64", "input_digest": DIGEST, "payload_digest": DIGEST,
            "images": dict.fromkeys(candidate.inputs.VARIANTS, DIGEST), "payload_tree_digest": DIGEST,
        }
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "receipt.json"
            path.write_text(json.dumps(value))
            self.assertEqual(candidate.candidate_receipt(path, "linux/arm64", VERSION, COMMIT), value)
            with self.assertRaisesRegex(ValueError, "different release or platform"):
                candidate.candidate_receipt(path, "linux/amd64", VERSION, COMMIT)
            value["images"]["op"] = "untagged"
            path.write_text(json.dumps(value))
            with self.assertRaisesRegex(ValueError, "immutable OCI"):
                candidate.candidate_receipt(path, "linux/arm64", VERSION, COMMIT)

    def test_private_review_archive_cannot_reach_draft(self):
        inputs = component_source_inputs()
        inputs["bundle_version"] = VERSION
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            for name in ("sources.zip", "examples.zip"):
                with zipfile.ZipFile(root / name, "w") as archive:
                    archive.writestr("release-metadata/sources.json", json.dumps({
                        "inputs": inputs, "export_selection": {"requires_publication_review": True},
                    }))
            with self.assertRaisesRegex(ValueError, "marked for private publication review"):
                candidate.sources(root, inputs)

    def test_unknown_draft_bytes_abort_without_upload(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            names = ["release-manifest.json", *[f"asset-{i}" for i in range(9)]]
            for name in names:
                (root / name).write_bytes(b"reviewed artifact")
            old = {"draft": True, "prerelease": True, "target_commitish": COMMIT,
                   "assets": [{"name": "release-manifest.json", "size": 1, "digest": DIGEST}]}
            with patch.object(candidate, "find_draft", return_value=old), patch.object(candidate, "run") as run:
                with self.assertRaisesRegex(ValueError, "unexpected asset or checksum"):
                    candidate.stage_draft("worldcoin/world-chain", VERSION, COMMIT, root)
                run.assert_not_called()

    def test_assemble_binds_opaque_carriers_to_promoted_images(self):
        manifest = component_source_inputs()
        manifest["sources"]["world_chain"] = COMMIT
        manifest["bundle_version"] = VERSION
        plan = candidate.inputs.release_plan(manifest)
        record = {"schema_version": 1, "inputs": manifest, "materials": {"toolchain": "fixture"}}

        def pin(name):
            return "sha256:" + hashlib.sha256(name.encode()).hexdigest()

        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            payload_root = root / "payloads"
            payloads(payload_root)
            common_zip = root / "common.zip"
            with zipfile.ZipFile(common_zip, "w") as archive:
                archive.writestr("release-metadata/sources.json", json.dumps({"inputs": manifest}))
            expected = {variant: {} for variant in plan["images"]}
            receipts = {}
            for platform in candidate.PLATFORMS:
                arch = platform.split("/")[1]
                for variant in expected:
                    expected[variant][platform] = pin(f"{variant}/{arch}")
                local = payload_root / f"linux-{arch}"
                inventory = {member.as_posix(): candidate.package.file_digest(local / member)
                             for member in candidate.package.payload_files(local, plan["binaries"])}
                receipts[arch] = {"schema_version": 1, "commit": COMMIT, "version": VERSION,
                                  "platform": platform, "input_digest": DIGEST, "payload_digest": pin(arch),
                                  "payload_tree_digest": candidate.tree_digest(inventory),
                                  "images": {variant: pins[platform] for variant, pins in expected.items()}}
            binding = {
                "version": VERSION, "source_commit": COMMIT, "staging_digests": expected,
                "images": {variant: {"reference": plan["images"][variant]["reference"],
                                     "index_digest": pin(variant),
                                     "platforms": {p: {"manifest_digest": pin(variant + p + "manifest"),
                                                       "config_digest": pin(variant + p + "config")}
                                                   for p in candidate.PLATFORMS}}
                           for variant in expected},
                "attestation_manifests": {variant: {} for variant in expected},
            }

            def copy(_registry, digest, platform, destination):
                arch = platform.split("/")[1]
                self.assertEqual(digest, pin(arch))
                shutil.copytree(payload_root / f"linux-{arch}", destination / "payload")
                (destination / "distribution-inputs.json").write_text(json.dumps(manifest))
                (destination / "build-record.json").write_text(json.dumps(record))
                for name in ("sources.zip", "examples.zip"):
                    shutil.copyfile(common_zip, destination / name)

            def download(_repo, run_id, name, directory):
                directory.mkdir()
                if name == "ghcr-image-bindings":
                    self.assertEqual(run_id, "43")
                    (directory / "ghcr-image-bindings.json").write_text(json.dumps(binding))
                else:
                    self.assertEqual(run_id, "42")
                    (directory / "receipt.json").write_text(json.dumps(receipts[name.removeprefix("candidate-")]))

            def verify(reference, _platforms, _attestations):
                return next(row["index_digest"] for row in binding["images"].values()
                            if row["reference"] == reference)

            args = argparse.Namespace(repo="worldcoin/world-chain", candidate_run="42", images_run="43",
                                      registry="staging.invalid/release", commit=COMMIT, version=VERSION,
                                      output=root / "unsigned")
            with patch.object(candidate, "action_run"), patch.object(candidate, "download", download), \
                    patch.object(candidate, "private_copy", copy), patch.object(candidate, "run", return_value="1700000000"), \
                    patch.object(candidate.images, "verify_published", verify):
                candidate.assemble_draft(args)
                result = json.loads((args.output / "release-manifest.json").read_bytes())
                self.assertEqual(result["images"], binding["images"])
                self.assertEqual(len(result["assets"]), 8)
                self.assertEqual(len(list(args.output.iterdir())), 10)
                binding["staging_digests"]["op"]["linux/arm64"] = pin("different image")
                args.output = root / "bad"
                with self.assertRaisesRegex(ValueError, "not promoted from the selected build"):
                    candidate.assemble_draft(args)
                self.assertFalse(args.output.exists())

    def test_both_release_workflow_run_ids_are_exclusive(self):
        workflow = Path(__file__).resolve().parents[1] / "workflows/release.yml"
        validation = textwrap.dedent(workflow.read_text().split("python3 - <<'PY'\n", 1)[1].split("\n          PY", 1)[0])
        with tempfile.TemporaryDirectory() as work:
            result = Path(work) / "outputs"
            env = {"INPUT_VERSION": VERSION, "INPUT_REF": COMMIT, "GITHUB_REF": "refs/heads/main",
                   "GITHUB_OUTPUT": str(result), "PREPARED_RELEASE_ID": "", "PREPARED_MANIFEST_SHA256": "",
                   "QUALIFIED_IMAGE_DIGESTS": "", "CANDIDATE_INPUTS_DIGEST": DIGEST,
                   "CANDIDATE_RUN_ID": "", "IMAGE_RUN_ID": ""}
            for change in ({"CANDIDATE_RUN_ID": "42", "IMAGE_RUN_ID": "43"}, {"PREPARED_RELEASE_ID": "1"},
                           {"GITHUB_REF": "refs/heads/another"}, {"QUALIFIED_IMAGE_DIGESTS": "{}"}):
                with self.subTest(change=change), patch.dict(os.environ, env | change, clear=True):
                    with self.assertRaises(SystemExit):
                        exec(validation, {})
            with patch.dict(os.environ, env, clear=True):
                exec(validation, {})
            self.assertEqual(result.read_text(), "mode=prepare-candidate\n")
            result.unlink()
            with patch.dict(os.environ, env | {
                "CANDIDATE_INPUTS_DIGEST": "", "CANDIDATE_RUN_ID": "42", "IMAGE_RUN_ID": "43",
            }, clear=True):
                exec(validation, {})
            self.assertEqual(result.read_text(), "mode=assemble-candidate-draft\n")


if __name__ == "__main__":
    unittest.main()
