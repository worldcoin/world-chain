import importlib.util
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("distribution-verify-source.py")
spec = importlib.util.spec_from_file_location("verify_source", SCRIPT)
policy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(policy)


class SourcePolicyTest(unittest.TestCase):
    workflow = "a" * 40
    parent = "b" * 40
    release = "c" * 40
    rc1 = "v2.12.0-rc.1"

    def test_only_the_reviewed_rc1_can_use_the_parent(self):
        with patch.object(policy, "RC1_SOURCE", self.release), patch.object(policy, "git") as git:
            git.side_effect = [self.workflow, "commit", self.parent, ""]
            policy.verify(self.rc1, self.release, self.workflow)
            git.assert_called_with("merge-base", "--is-ancestor", self.parent, self.workflow)
            for other in ("v2.12.0", "v2.12.0-rc.2", "v2.9.0-rc.1"):
                git.side_effect = [self.workflow, "commit", subprocess.CalledProcessError(1, "git")]
                with self.assertRaises(subprocess.CalledProcessError):
                    policy.verify(other, self.release, self.workflow)
                git.assert_called_with("merge-base", "--is-ancestor", self.release, self.workflow)

    def test_rejects_missing_or_different_pin_merge_root_tag_and_wrong_checkout(self):
        for pin, replies in [
            ("", [self.workflow, "commit"]),
            (self.parent, [self.workflow, "commit"]),
            (self.release, [self.workflow, "commit", self.parent + " " + self.workflow]),
            (self.release, [self.workflow, "commit", ""]),
            (self.release, [self.workflow, "tag"]),
            (self.release, [self.parent]),
        ]:
            with self.subTest(pin=pin, replies=replies), patch.object(policy, "RC1_SOURCE", pin), \
                    patch.object(policy, "git", side_effect=replies), self.assertRaises(ValueError):
                policy.verify(self.rc1, self.release, self.workflow)

    def test_rejects_detached_parent_and_non_hash_ref(self):
        with patch.object(policy, "RC1_SOURCE", self.release), patch.object(policy, "git") as git:
            git.side_effect = [self.workflow, "commit", self.parent, subprocess.CalledProcessError(1, "git")]
            with self.assertRaises(subprocess.CalledProcessError):
                policy.verify(self.rc1, self.release, self.workflow)
            with self.assertRaises(ValueError):
                policy.verify(self.rc1, "release/v2.12.0-rc.1", self.workflow)
