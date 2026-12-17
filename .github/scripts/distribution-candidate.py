"""Build and stage RC payloads on native runners, then assemble an unsigned draft."""

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile


def load_script(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


release = load_script("distribution-release")
images = load_script("distribution-publish-images")
package = release.packaging
inputs = release.distribution
PLATFORMS = inputs.TARGETS
RC = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+-rc\.[1-9][0-9]*")
SHA = re.compile(r"sha256:[a-f0-9]{64}")


def run(*arguments, capture=False, timeout=60, cwd=None):
    if capture:
        return subprocess.check_output(arguments, text=True, timeout=timeout, cwd=cwd).strip()
    subprocess.run(arguments, check=True, timeout=timeout, cwd=cwd)
    return None


def digest(value):
    if not isinstance(value, str) or not SHA.fullmatch(value):
        raise ValueError("expected an immutable OCI sha256 digest")
    return value


def regular_file(path):
    if not stat.S_ISREG(path.lstat().st_mode) or not path.stat().st_size:
        raise ValueError(f"expected a nonempty regular file at {path.name}")
    return path


def private_copy(registry, pin, platform, destination):
    """Treat the carrier as data. The image is never started."""
    reference = registry + "@" + digest(pin)
    actual, _ = images.inspect(reference)
    if f"sha256:{actual}" != pin:
        raise ValueError("private carrier changed from the approved digest")
    run("docker", "pull", "--platform", platform, reference, timeout=480)
    container = run("docker", "create", "--platform", platform, "--entrypoint", "/unused",
                    reference, capture=True)
    try:
        if not re.fullmatch(r"[a-f0-9]{64}", container):
            raise ValueError("invalid carrier container ID")
        destination.mkdir()
        run("docker", "cp", container + ":/release/.", str(destination), timeout=480)
    finally:
        if re.fullmatch(r"[a-f0-9]{64}", container):
            run("docker", "rm", "-v", container)


def carrier_inputs(root, version, commit):
    package.real_directory(root)
    manifest = inputs.load_inputs(regular_file(root / "distribution-inputs.json"))
    plan = inputs.release_plan(manifest)
    if not RC.fullmatch(version) or manifest["bundle_version"] != version:
        raise ValueError("carrier does not match the requested release candidate version")
    if manifest["sources"]["world_chain"] != commit:
        raise ValueError("carrier does not match the requested World Chain commit")
    build = release.load_record(regular_file(root / "build-record.json"))
    inputs.object_fields(build, ("schema_version", "inputs", "materials"), "build record")
    if type(build["schema_version"]) is not int or build["schema_version"] != 1 or build["inputs"] != manifest:
        raise ValueError("build record does not bind the exact distribution inputs")
    if not isinstance(build["materials"], dict) or not build["materials"]:
        raise ValueError("build record must include reviewed materials")
    return manifest, plan, build


def sources(root, manifest):
    source = regular_file(root / "sources.zip")
    examples = regular_file(root / "examples.zip")
    for archive in (source, examples):
        release.verify_zip_inputs(archive, manifest)
    return source, examples


def source_binary(source, commit, version, platform, output, temporary_tag):
    if run("git", "-C", str(source), "rev-parse", "HEAD", capture=True) != commit:
        raise ValueError("native build checkout does not match the requested commit")
    run(
        "docker", "buildx", "build", "--platform", platform, "--target", "runtime",
        "--tag", temporary_tag, "--load", "--build-arg", f"WORLD_CHAIN_RELEASE_VERSION={version}",
        "--build-arg", f"VERGEN_GIT_SHA={commit}", str(source), timeout=3000,
    )
    container = run("docker", "create", "--platform", platform, temporary_tag, capture=True)
    try:
        run("docker", "cp", container + ":/usr/local/bin/world-chain", str(output), timeout=120)
    finally:
        run("docker", "rm", "-v", container)


def normalized_payload(source, destination, binaries, platform):
    hashes = {}
    for member in package.payload_files(source, binaries):
        hashes[member.as_posix()] = package.snapshot_file(
            source / member, destination / member, member.parts[0] == "bin", platform
        )
    for directory, _, _ in os.walk(destination):
        Path(directory).chmod(0o755)
    return hashes


def tree_digest(hashes):
    return "sha256:" + hashlib.sha256(package.json_bytes(hashes)).hexdigest()


def op_hashes(record, platform):
    expected = record["materials"]["op_executables_sha256"][platform]
    inputs.object_fields(expected, inputs.OP_BINARIES, "OP executable digest map")
    if any(not isinstance(value, str) or not re.fullmatch(r"[a-f0-9]{64}", value)
           for value in expected.values()):
        raise ValueError("OP executable hashes must be canonical SHA-256 values")
    return expected


def check_image(reference, image, variant, platform, file_hashes, version, commit, components):
    probe = (
        "docker", "run", "--rm", "--pull", "never", "--platform", platform,
        "--network", "none", "--read-only", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--pids-limit", "180", "--memory", "1g",
    )
    paths = {f"/usr/local/bin/{name}": file_hashes[f"bin/{name}"] for name in inputs.VARIANTS[variant][2]}
    paths.update({"/usr/share/" + name.replace("licenses/", "licenses/world-chain/", 1): value
                  for name, value in file_hashes.items() if name.startswith("licenses/")})
    check = "".join(f"{value}  {path}\n" for path, value in sorted(paths.items()))
    subprocess.run((*probe, "-i", "--entrypoint", "sha256sum", image, "--quiet", "-c", "-"),
                   input=check, text=True, check=True, timeout=90)
    if variant != "op":
        cli = run(*probe, "--entrypoint", "/usr/local/bin/world-chain", image, "--version", capture=True)
        for expected in (f"World Chain Version: {version[1:]}", f"Commit SHA: {commit}", "Build Profile: maxperf"):
            if expected not in cli.splitlines():
                raise ValueError(f"release identity is incorrect for {reference}")

    if variant != "world-chain":
        for name, entry in components.items():
            output = run(*probe, "--entrypoint", f"/usr/local/bin/{name}", image, "--version", capture=True)
            version = re.escape(entry["version"])
            if not re.search(rf"(?<![A-Za-z0-9]){version}(?![A-Za-z0-9.])", output):
                raise ValueError(f"{name} did not report the pinned version")


def stage_image(source, registry, tag, variant, platform, payload, public_reference):
    # Export attested OCI bytes under the public name before applying the private staging tag.
    with tempfile.TemporaryDirectory(prefix="distribution-oci-") as directory:
        archive = Path(directory) / "image.tar"
        metadata = Path(directory) / "image.json"
        run("docker", "buildx", "build", "--output", f"type=oci,dest={archive}", "--provenance=mode=min",
            "--platform", platform, "--target", f"distribution-{variant}",
            "--no-cache-filter", "distribution-world-chain,distribution-op",
            "--build-context", f"qualified-payload={payload}", "--tag", public_reference,
            "--metadata-file", str(metadata), str(source), timeout=900)
        record = release.load_record(regular_file(metadata))
        index = digest(record.get("containerimage.digest"))
        run("docker", "load", "--input", str(archive), timeout=480)
    staged = f"{registry}:{tag}-{variant}"
    run("docker", "tag", public_reference, staged)
    run("docker", "push", staged, timeout=600)
    actual, _ = images.inspect(staged)
    if index != f"sha256:{actual}":
        raise ValueError("private registry changed the staged OCI index")
    pins = images.platform_manifest(registry, index, platform)
    images.attestation_manifest(registry, index, pins["manifest_digest"])
    reference = f'{registry}@{pins["manifest_digest"]}'
    run("docker", "pull", "--platform", platform, reference, timeout=480)
    return index, reference


def prepare(args):
    machine = run("uname", "-m", capture=True)
    if run("uname", "-s", capture=True) != "Linux" or machine != {
        "linux/amd64": "x86_64", "linux/arm64": "aarch64",
    }[args.platform]:
        raise ValueError("candidate preparation requires its native Linux runner")
    storage = dict(json.loads(run("docker", "info", "--format", "{{json .DriverStatus}}", capture=True)) or [])
    if storage.get("driver-type") != "io.containerd.snapshotter.v1":
        raise ValueError("candidate preparation requires the Docker containerd image store")
    with tempfile.TemporaryDirectory(prefix="distribution-candidate-") as directory:
        root = Path(directory)
        platform = args.platform
        arch = platform.split("/")[1]
        run_id = os.environ["GITHUB_RUN_ID"]
        attempt = os.environ["GITHUB_RUN_ATTEMPT"]
        if not re.fullmatch(r"[1-9][0-9]*", run_id) or not re.fullmatch(r"[1-9][0-9]*", attempt):
            raise ValueError("invalid candidate run identity")
        tag = f"candidate-{run_id}-{attempt}-{arch}"
        inbound = root / "inbound"
        private_copy(args.registry, args.input_digest, platform, inbound)
        manifest, plan, record = carrier_inputs(inbound, args.version, args.commit)
        sources(inbound, manifest)
        payload = inbound / "payload"
        package.payload_files(payload, inputs.OP_BINARIES)
        source_binary(args.source, args.commit, args.version, platform, payload / "bin/world-chain",
                      f"world-chain-execution:{tag}")
        dest = root / "carrier"
        hashes = normalized_payload(payload, dest / "release" / "payload", plan["binaries"], platform)
        for name, value in op_hashes(record, platform).items():
            if hashes[f"bin/{name}"] != value:
                raise ValueError(f"{name} bytes do not match the reviewed platform build record")
        image_payload = dest / "release" / "payload"
        (image_payload / "distribution-inputs.json").write_bytes(package.json_bytes(manifest))
        staged = {}
        for variant, data in plan["images"].items():
            index, reference = stage_image(args.source, args.registry, tag, variant, platform,
                                           image_payload, data["reference"])
            check_image(data["reference"], reference, variant, platform, hashes, args.version,
                        args.commit, manifest["components"])
            staged[variant] = index
        (image_payload / "distribution-inputs.json").unlink()

        # Keep release payloads in the private registry. Only the small digest receipt is public.
        (dest / "release/distribution-inputs.json").write_bytes(package.json_bytes(manifest))
        for filename in ("build-record.json", "sources.zip", "examples.zip"):
            shutil.copyfile(regular_file(inbound / filename), dest / "release" / filename)
        (dest / "Dockerfile").write_text("FROM scratch\nCOPY release/ /release/\n")
        carrier = f"{args.registry}:{tag}-payload"
        run("docker", "buildx", "build", "--platform", platform, "--push", "--provenance=false", "--tag",
            carrier, str(dest), timeout=900)
        carrier_hash, _ = images.inspect(carrier)
        package.atomic_write(args.output, package.json_bytes({
            "schema_version": 1, "commit": args.commit, "version": args.version, "platform": platform,
            "input_digest": args.input_digest, "payload_digest": digest(f"sha256:{carrier_hash}"),
            "images": staged, "payload_tree_digest": tree_digest(hashes),
        }))


def action_run(repo, run_id):
    if not re.fullmatch(r"[1-9][0-9]{0,19}", run_id):
        raise ValueError("invalid workflow run ID")
    workflow = json.loads(run("gh", "api", f"repos/{repo}/actions/workflows/release.yml", capture=True))
    observed = json.loads(run("gh", "api", f"repos/{repo}/actions/runs/{run_id}", capture=True))
    if observed["head_repository"]["full_name"] != repo:
        raise ValueError("release workflow must run in this repository")
    if (observed["workflow_id"], observed["event"], observed["head_branch"], observed["conclusion"]) != (
        workflow["id"], "workflow_dispatch", "main", "success"
    ):
        raise ValueError("expected a successful dispatch of the release workflow on main")


def download(repo, run_id, name, directory):
    run("gh", "run", "download", run_id, "--repo", repo, "--name", name,
        "--dir", str(directory), timeout=120)


def candidate_receipt(path, platform, version, commit):
    receipt = release.load_record(regular_file(path))
    inputs.object_fields(receipt, ("schema_version", "commit", "version", "platform",
                                  "input_digest", "payload_digest", "images", "payload_tree_digest"),
                         "candidate receipt")
    if (type(receipt["schema_version"]) is not int
            or (receipt["schema_version"], receipt["commit"], receipt["version"], receipt["platform"]) != (
                1, commit, version, platform)):
        raise ValueError("candidate receipt belongs to a different release or platform")
    inputs.object_fields(receipt["images"], inputs.VARIANTS, "candidate images")
    for value in (receipt["input_digest"], receipt["payload_digest"], receipt["payload_tree_digest"],
                  *receipt["images"].values()):
        digest(value)
    return receipt


def summarize_candidate(args):
    staged = {variant: {} for variant in inputs.VARIANTS}
    approved = None
    for platform in PLATFORMS:
        arch = platform.split("/")[1]
        receipt = candidate_receipt(args.receipts / f"candidate-{arch}/receipt.json",
                                    platform, args.version, args.commit)
        if approved is not None and approved != receipt["input_digest"]:
            raise ValueError("candidate architectures do not share the approved OCI input digest")
        approved = receipt["input_digest"]
        for variant in staged:
            staged[variant][platform] = receipt["images"][variant]
    package.atomic_write(args.output, package.json_bytes(staged))


def verified_bindings(bindings, prepared, plan, version, commit):
    if bindings["version"] != version or bindings["source_commit"] != commit:
        raise ValueError("GHCR bindings belong to another release")
    if bindings["staging_digests"] != prepared:
        raise ValueError("GHCR images were not promoted from the selected build")
    for variant, data in plan["images"].items():
        published = bindings["images"][variant]
        if published["reference"] != data["reference"]:
            raise ValueError("unexpected published image reference")
        actual = images.verify_published(published["reference"], published["platforms"],
                                         bindings["attestation_manifests"][variant])
        if actual != published["index_digest"]:
            raise ValueError("published image index changed from the promotion receipt")


def assemble_draft(args):
    action_run(args.repo, args.candidate_run)
    action_run(args.repo, args.images_run)
    with tempfile.TemporaryDirectory(prefix="distribution-draft-") as directory:
        root = Path(directory)
        payloads = root / "payloads"
        payloads.mkdir()
        staged = {variant: {} for variant in inputs.VARIANTS}
        first = None
        for platform in PLATFORMS:
            arch = platform.split("/")[1]
            receipts = root / f"receipt-{arch}"
            download(args.repo, args.candidate_run, f"candidate-{arch}", receipts)
            receipt = candidate_receipt(receipts / "receipt.json", platform, args.version, args.commit)
            incoming = root / f"carrier-{arch}"
            private_copy(args.registry, receipt["payload_digest"], platform, incoming)
            manifest, plan, record = carrier_inputs(incoming, args.version, args.commit)
            source, examples = sources(incoming, manifest)
            identity = (manifest, record, digest(receipt["input_digest"]),
                        package.file_digest(source), package.file_digest(examples))
            if first is not None and identity != first:
                raise ValueError("candidate architectures do not share the approved inputs")
            first = identity
            observed = normalized_payload(incoming / "payload", payloads / f"linux-{arch}",
                                          plan["binaries"], platform)
            if tree_digest(observed) != receipt["payload_tree_digest"]:
                raise ValueError("private payload did not match the candidate receipt")
            for variant in staged:
                staged[variant][platform] = digest(receipt["images"][variant])

        bindings_dir = root / "bindings"
        download(args.repo, args.images_run, "ghcr-image-bindings", bindings_dir)
        bindings = release.load_record(regular_file(bindings_dir / "ghcr-image-bindings.json"))
        verified_bindings(bindings, staged, plan, args.version, args.commit)
        epoch = int(run("git", "show", "--no-show-signature", "-s", "--format=%ct",
                        args.commit, capture=True))
        assembly = root / "assembly"
        package.package(manifest, payloads, assembly, epoch)
        manifest_out = args.output
        record["materials"]["candidate_workflow_run"] = args.candidate_run
        record["materials"]["candidate_input_digest"] = first[2]
        release.finalize(assembly, source, examples, record,
                         {"schema_version": 1, "inputs": manifest, "images": bindings["images"]},
                         manifest_out)


def find_draft(repo, version):
    # The release-by-tag REST route can omit drafts. Use the authenticated release listing.
    rows = run("gh", "api", f"repos/{repo}/releases", "--paginate", "--jq",
               f'.[] | select(.tag_name == "{version}")', capture=True, timeout=90)
    if not rows:
        return None
    decoder = json.JSONDecoder()
    match, end = decoder.raw_decode(rows)
    if rows[end:].strip():
        raise ValueError("multiple releases already use the requested candidate tag")
    return match


def stage_draft(repo, version, commit, directory):
    if not RC.fullmatch(version):
        raise ValueError("the candidate draft must be an RC")
    if (directory / "INCOMPLETE").exists():
        raise ValueError("candidate assets are incomplete")
    expected = {p.name: (p.stat().st_size, "sha256:" + package.file_digest(p))
                for p in directory.iterdir()}
    if len(expected) != 10:
        raise ValueError("expected six binaries, two ZIPs, the manifest and checksums")

    def missing_assets(draft):
        if not draft["draft"] or not draft["prerelease"] or draft["target_commitish"] != commit:
            raise ValueError("existing release does not match the candidate draft")
        found = {}
        for asset in draft["assets"]:
            name = asset["name"]
            value = (asset["size"], asset["digest"])
            if name in found or name not in expected or value != expected[name]:
                raise ValueError("existing draft has an unexpected asset or checksum")
            found[name] = value
        return sorted(expected.keys() - found.keys())

    draft = find_draft(repo, version)
    if draft is None:
        run("gh", "release", "create", version, "--repo", repo, "--draft", "--prerelease",
            "--target", commit, "--title", f"World Chain {version}",
            "--notes", "The distribution is prepared for manifest review and signing.")
        draft = find_draft(repo, version)
        if draft is None:
            raise ValueError("created draft could not be read back")
    missing = missing_assets(draft)
    if missing:
        run("gh", "release", "upload", version, "--repo", repo,
            *(str(directory / name) for name in missing), timeout=900)
    verified = find_draft(repo, version)
    if verified is None or missing_assets(verified):
        raise ValueError("remote draft asset readback is incomplete")
    return {"draft_id": verified["id"], "draft_url": verified["html_url"],
            "manifest_sha256": expected["release-manifest.json"][1][7:]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    for mode in ("prepare", "summarize", "assemble-draft"):
        command = modes.add_parser(mode)
        for field in ("version", "commit"):
            command.add_argument(f"--{field}", required=True)
        command.add_argument("--output", required=True, type=Path)
        if mode == "summarize":
            command.add_argument("--receipts", required=True, type=Path)
            continue
        command.add_argument("--registry", required=True)
        if mode == "prepare":
            command.add_argument("--platform", required=True, choices=PLATFORMS)
            command.add_argument("--input-digest", required=True, type=digest)
            command.add_argument("--source", required=True, type=Path)
        else:
            for field in ("repo", "candidate-run", "images-run", "receipt"):
                command.add_argument(f"--{field}", required=True)
    args = parser.parse_args()
    inputs.commit(args.commit, "release source")
    if args.mode == "prepare":
        prepare(args)
    elif args.mode == "summarize":
        summarize_candidate(args)
    else:
        assemble_draft(args)
        receipt = stage_draft(args.repo, args.version, args.commit, args.output)
        package.atomic_write(Path(args.receipt), package.json_bytes(receipt))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"Candidate preparation failed: {error}", file=sys.stderr)
        sys.exit(1)
