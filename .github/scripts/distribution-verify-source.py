"""Check the release source using only the trusted workflow checkout."""

import os
import re
import subprocess


# Set only through review on main after verifying the signed release commit and its full diff.
RC1_SOURCE = "c4d4f83a0b49087f24cb920b4fdd985f8ea5e3ba"


def git(*args):
    return subprocess.check_output(["git", "--no-replace-objects", *args], text=True, timeout=30).strip()


def verify(version, source, workflow):
    if not re.fullmatch(r"[a-f0-9]{40}", source) or git("rev-parse", "HEAD") != workflow:
        raise ValueError("expected an immutable source and the dispatch checkout")
    if git("cat-file", "-t", source) != "commit":
        raise ValueError("the source must be a commit")
    ancestor = source
    if version == "v2.12.0-rc.1":
        if source != RC1_SOURCE:
            raise ValueError("RC1 requires the exact source reviewed on main")
        parents = git("show", "--no-show-signature", "-s", "--format=%P", source).split()
        if len(parents) != 1:
            raise ValueError("RC1 requires one cleanup commit on a main ancestor")
        ancestor = parents[0]
    git("merge-base", "--is-ancestor", ancestor, workflow)


if __name__ == "__main__":
    if os.environ["GITHUB_REF"] != "refs/heads/main":
        raise SystemExit("Dispatch release verification from main")
    verify("v" + os.environ["INPUT_VERSION"].removeprefix("v"), os.environ["INPUT_REF"], os.environ["GITHUB_SHA"])
