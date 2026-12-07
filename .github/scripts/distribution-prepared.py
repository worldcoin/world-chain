"""Verify staged distribution assets and public OCI bindings before release signing."""

import argparse
import base64
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import selectors
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import zipfile


spec = importlib.util.spec_from_file_location("distribution_release", Path(__file__).with_name("distribution-release.py"))
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)
REPOSITORY = "worldcoin/world-chain"
RC2_BACKFILL = (
    "469230088",
    "v2.9.0-rc.2",
    "17c766bb9e4e60314cd5ea7892a893876e1f2a92",
    "0371c74271f58982a958dd6297a6971b8808173e1e1adcc27ce7818d7ad98f3b",
)
# SHA-256 of the sorted [name, id, size, digest] rows for the 20 verified public assets.
RC2_ASSETS_SHA256 = "320b91f794740a83c7addcaf4c739c6db2e443996ed300814aa5abaf94e148dc"
MAX_ASSET = 2 * 1024**3
MAX_TOTAL = 10 * 1024**3
PQC_CHECKSUMS = "release-checksums.sha512"
PQC_SIGNATURE = PQC_CHECKSUMS + ".mldsa65.sig"
PQC_ASSETS = {PQC_CHECKSUMS, PQC_SIGNATURE}
PQC_ALGORITHM = "ML_DSA_SHAKE_256"
INDEX_TYPES = {"application/vnd.oci.image.index.v1+json", "application/vnd.docker.distribution.manifest.list.v2+json"}
MANIFEST_TYPES = {"application/vnd.oci.image.manifest.v1+json", "application/vnd.docker.distribution.manifest.v2+json"}


def bounded_command(command, output, limit, timeout):
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    deadline, size, errors = time.monotonic() + timeout, 0, bytearray()
    completed = False
    try:
        with selectors.DefaultSelector() as selector:
            selector.register(process.stdout, selectors.EVENT_READ)
            selector.register(process.stderr, selectors.EVENT_READ)
            while selector.get_map():
                remaining = deadline - time.monotonic()
                ready = selector.select(min(30, max(0, remaining)))
                if remaining <= 0 or not ready:
                    raise TimeoutError(f"{command[0]} exceeded its request deadline or 30-second idle limit")
                for key, _ in ready:
                    chunk = os.read(key.fileobj.fileno(), 64 * 1024)
                    if not chunk:
                        selector.unregister(key.fileobj)
                    elif key.fileobj is process.stderr:
                        if len(errors) + len(chunk) > 64 * 1024:
                            raise ValueError(f"{command[0]} stderr exceeded its byte budget")
                        errors.extend(chunk)
                    else:
                        size += len(chunk)
                        if size > limit:
                            raise ValueError(f"{command[0]} response exceeded its byte budget")
                        output.write(chunk)
        code = process.wait(timeout=max(0.01, deadline - time.monotonic()))
        completed = True
        if code:
            status = re.search(rb"HTTP (\d{3})", errors)
            detail = f"; HTTP {status[1].decode()}" if status else ""
            raise RuntimeError(f"{command[0]} failed with exit {code}{detail}")
    finally:
        process.stdout.close()
        process.stderr.close()
        if not completed:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass  # The group may already have exited during timeout cleanup.
            process.wait(timeout=5)


def command_record(command):
    with tempfile.TemporaryFile() as output:
        bounded_command(command, output, release.MAX_RECORD_BYTES, 120)
        output.seek(0)
        raw = output.read()
    return raw, release.parse_record(raw)


def github_release(identifier):
    if not re.fullmatch(r"[1-9][0-9]{0,19}", identifier):
        raise ValueError("release ID must be a positive decimal integer")
    return command_record(["gh", "api", "--hostname", "github.com", f"repos/{REPOSITORY}/releases/{identifier}"])[1]


def check_draft(record, identifier, version, source):
    release.distribution.commit(source, "release source")
    if not release.distribution.matches(version, release.distribution.BUNDLE_VERSION):
        raise ValueError("release version must be a canonical v-prefixed version")
    if (type(record.get("id")) is not int or str(record["id"]) != identifier
            or record.get("draft") is not True or record.get("published_at") is not None
            or record.get("tag_name") != version or record.get("target_commitish") != source):
        raise ValueError("release must remain a draft with the expected ID, version and full target commit")
    if re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+-rc\.[1-9][0-9]*", version) and record.get("prerelease") is not True:
        raise ValueError("release candidate draft must be marked as a prerelease")


def remote_draft(identifier, version, source):
    record = github_release(identifier)
    check_draft(record, identifier, version, source)
    verify_release_tag(version, source)
    return record


def verify_release_tag(version, source, required=False):
    prefix = ["gh", "api", "--hostname", "github.com"]
    refs = command_record([*prefix, f"repos/{REPOSITORY}/git/matching-refs/tags/{version}", "--jq", "{refs: .}"])[1].get("refs")
    if not isinstance(refs, list):
        raise ValueError("GitHub returned an invalid tag reference list")
    matches = [x for x in refs if isinstance(x, dict) and x.get("ref") == "refs/tags/" + version]
    if len(matches) > 1:
        raise ValueError("release tag reference is ambiguous")
    if not matches and required:
        raise ValueError("published release is missing its tag")
    if matches:
        target = matches[0].get("object")
        for _ in range(8):
            if not isinstance(target, dict) or target.get("type") not in ("commit", "tag"):
                raise ValueError("release tag must resolve to a commit")
            release.distribution.commit(target.get("sha"), "tag object")
            if target["type"] == "commit":
                if target["sha"] != source:
                    raise ValueError("existing release tag points to a different source commit")
                break
            target = command_record([*prefix, f"repos/{REPOSITORY}/git/tags/{target['sha']}"])[1].get("object")
        else:
            raise ValueError("release tag chain exceeds eight objects")


def release_assets(record):
    assets = record.get("assets")
    if not isinstance(assets, list) or len(assets) > 20 + len(PQC_ASSETS):
        raise ValueError("release has an invalid asset list")
    by_name = {}
    for asset in assets:
        if not isinstance(asset, dict) or not isinstance(asset.get("name"), str) or asset["name"] in by_name:
            raise ValueError("release has invalid or duplicate asset metadata")
        if (type(asset.get("id")) is not int or asset["id"] <= 0 or asset.get("state") != "uploaded"
                or type(asset.get("size")) is not int or not 0 < asset["size"] <= MAX_ASSET):
            raise ValueError("release has an invalid asset identity, state or size")
        by_name[asset["name"]] = asset
    return by_name


def download_asset(asset, output):
    try:
        bounded_command(["gh", "api", "--hostname", "github.com", "-H", "Accept: application/octet-stream",
                         f"repos/{REPOSITORY}/releases/assets/{asset['id']}"], output, asset["size"], 1200)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        raise RuntimeError(f"downloading release asset {asset['id']} failed: {error}") from error


def validate_manifest(manifest, version, source):
    release.distribution.object_fields(manifest, (
        "schema_version", "inputs", "source_date_epoch", "packaging_toolchain", "payloads", "assets",
        "build_materials", "images", "finalizer",
    ), "release manifest")
    plan = release.distribution.release_plan(manifest["inputs"])
    if manifest["inputs"]["bundle_version"] != version or manifest["inputs"]["sources"]["world_chain"] != source:
        raise ValueError("manifest does not match the approved release version and source")
    names = {n for platforms in plan["assets"]["binaries"].values() for n in platforms.values()}
    release.distribution.object_fields(manifest["assets"], sorted(names | {plan["assets"]["sources"], plan["assets"]["examples"]}), "release assets")
    for name, record in manifest["assets"].items():
        release.distribution.object_fields(record, ("sha256", "bytes"), name)
        release.digest(record["sha256"], name)
        if type(record["bytes"]) is not int or not 0 < record["bytes"] <= MAX_ASSET:
            raise ValueError("release asset size must be positive and at most 2 GiB")
    if sum(r["bytes"] for r in manifest["assets"].values()) > MAX_TOTAL:
        raise ValueError("release assets exceed ten GiB")
    receipt = {k: manifest[k] for k in ("schema_version", "source_date_epoch", "inputs", "packaging_toolchain", "payloads")}
    receipt["archives"] = {n: manifest["assets"][n]["sha256"] for n in names}
    release.validate_receipt(receipt)
    release.validate_records(manifest["inputs"], plan,
                             {"schema_version": 1, "inputs": manifest["inputs"], "materials": manifest["build_materials"]},
                             {"schema_version": 1, "inputs": manifest["inputs"], "images": manifest["images"]})
    release.distribution.object_fields(manifest["finalizer"], ("python", "scripts"), "finalizer")
    if not isinstance(manifest["finalizer"]["python"], str) or not manifest["finalizer"]["python"]:
        raise ValueError("finalizer Python version must be a nonempty string")
    scripts = manifest["finalizer"]["scripts"]
    release.distribution.object_fields(scripts, ("distribution-release.py", "distribution-package.py", "distribution-inputs.py"), "finalizer scripts")
    for name, value in scripts.items():
        release.digest(value, name)
    return plan, receipt


def verified_manifest(directory, expected, version, source):
    release.digest(expected, "approved manifest")
    path = directory / "release-manifest.json"
    if (not stat.S_ISREG(path.lstat().st_mode) or path.stat().st_size > release.MAX_RECORD_BYTES
            or release.packaging.file_digest(path) != expected):
        raise ValueError("release manifest is not a regular file with the approved SHA-256")
    manifest = release.load_record(path)
    plan, receipt = validate_manifest(manifest, version, source)
    return manifest, plan, receipt


def verify_checksums(directory, manifest, expected):
    sums = {name: row["sha256"] for name, row in manifest["assets"].items()}
    sums["release-manifest.json"] = expected
    wanted = "".join(f"{sha}  {name}\n" for name, sha in sorted(sums.items())).encode("ascii")
    checksums = directory / "SHA256SUMS"
    if (not stat.S_ISREG(checksums.lstat().st_mode) or checksums.stat().st_size > 4096
            or checksums.read_bytes() != wanted):
        raise ValueError("SHA256SUMS must exactly cover the eight assets and approved manifest")


def verify_assets(directory, expected, version, source):
    manifest, plan, receipt = verified_manifest(directory, expected, version, source)
    verify_checksums(directory, manifest, expected)
    for name, row in manifest["assets"].items():
        path = directory / name
        if (not stat.S_ISREG(path.lstat().st_mode) or path.stat().st_size != row["bytes"]
                or release.packaging.file_digest(path) != row["sha256"]):
            raise ValueError(f"release asset size/type/checksum mismatch: {name}")
    for variant, platforms in plan["assets"]["binaries"].items():
        for platform, name in platforms.items():
            release.verify_archive(directory / name, receipt, plan, platform, variant)
    for kind in ("sources", "examples"):
        release.verify_zip_inputs(directory / plan["assets"][kind], manifest["inputs"])
    return manifest, plan


def verify_images(images):
    def inspect(reference, expected):
        raw, data = command_record(["docker", "buildx", "imagetools", "inspect", "--raw", reference])
        if "sha256:" + hashlib.sha256(raw).hexdigest() != expected:
            raise ValueError("published OCI bytes do not match the release digest")
        return data
    for image in images.values():
        index = inspect(image["reference"], image["index_digest"])
        if index.get("schemaVersion") != 2 or index.get("mediaType") not in INDEX_TYPES:
            raise ValueError("release image must resolve to an OCI index or Docker manifest list")
        manifests = index.get("manifests")
        if not isinstance(manifests, list) or len(manifests) > 100:
            raise ValueError("image index has an invalid descriptor list")
        repository = image["reference"].rsplit(":", 1)[0]
        for platform, pins in image["platforms"].items():
            os_name, arch = platform.split("/")
            matches = [x for x in manifests if isinstance(x, dict) and isinstance(x.get("platform"), dict) and x["platform"].get("os") == os_name
                       and x.get("platform", {}).get("architecture") == arch]
            if len(matches) != 1 or matches[0].get("digest") != pins["manifest_digest"]:
                raise ValueError("image platform descriptor does not match the release manifest")
            child = inspect(repository + "@" + pins["manifest_digest"], pins["manifest_digest"])
            if (child.get("schemaVersion") != 2 or child.get("mediaType") not in MANIFEST_TYPES
                    or not isinstance(child.get("config"), dict)
                    or child["config"].get("digest") != pins["config_digest"]):
                raise ValueError("image configuration descriptor does not match the release manifest")


def render_page(plan, source, changes, pqc=False):
    template = Path(__file__).parents[2] / "docs/release-page-preview.md"
    version = plan["inputs"]["bundle_version"]
    text = template.read_text().split("\n\n", 1)[1].replace("v2.8.3", version)
    base = f"https://github.com/{REPOSITORY}"
    downloads = f"{base}/releases/download/{version}/"
    docs = f"{base}/blob/{source}/"
    deployment = docs + "examples/distribution/README.md"
    build = docs + "docs/distribution-build.md"
    links = {"MANIFEST_URL": downloads + "release-manifest.json", "CHECKSUMS_URL": downloads + "SHA256SUMS",
             "SIGNATURES_URL": f"{base}/releases/tag/{version}",
             "SOURCES_ZIP_URL": downloads + plan["assets"]["sources"],
             "EXAMPLES_ZIP_URL": downloads + plan["assets"]["examples"],
             "DEPLOYMENT_GUIDE_URL": deployment, "BUILD_GUIDE_URL": build,
             "WORLD_CHAIN_IMAGE_GUIDE_URL": deployment + "#2-individual-images",
             "OP_IMAGE_GUIDE_URL": deployment + "#2-individual-images"}
    for name in ("WORLD_CHAIN", "OP", "COMBINED"):
        links[name + "_IMAGE_URL"] = base + "/pkgs/container/world-chain"
        links[name + "_BINARY_GUIDE_URL"] = deployment + "#3-direct-binaries-and-systemd"
        for arch, platform in (("AMD64", "linux/amd64"), ("ARM64", "linux/arm64")):
            links[name + "_" + arch + "_URL"] = downloads + plan["assets"]["binaries"][name.lower().replace("_", "-")][platform]
    for name in ("VERIFICATION", "SIGNATURE", "MANIFEST"):
        links[name + "_GUIDE_URL"] = build + "#finalize-the-unsigned-release-assets"
    for key, value in links.items():
        text = text.replace("{{" + key + "}}", value)
    if re.search(r"{{[A-Z_]+}}", text):
        raise ValueError("release-page template contains an unbound link")
    if pqc:
        text = text.rstrip() + (
            f"\n| Post-quantum release signature | [Signed checksums]({downloads}{PQC_CHECKSUMS}) · "
            f"[ML-DSA-65 signature]({downloads}{PQC_SIGNATURE}) | "
            f"[Verification]({build}#post-quantum-release-signature) |\n"
        )
    start, end = text.index("## Changes\n"), text.index("**Upgrade notes:**")
    return text[:start] + "## Changes\n\n" + changes.strip() + "\n\n" + text[end:]


def prepare(identifier, expected, version, source, output, changes, documentation_commit, pqc=False):
    release.distribution.commit(documentation_commit, "documentation source")
    by_name = release_assets(remote_draft(identifier, version, source))
    output.mkdir(mode=0o700)
    marker = output / "INCOMPLETE"
    marker.write_text("Prepared release verification is incomplete; do not sign these assets.\n")
    def download(name, maximum):
        asset = by_name.get(name, {})
        if (type(asset.get("id")) is not int or asset["id"] <= 0 or asset.get("state") != "uploaded"
                or type(asset.get("size")) is not int or not 0 < asset["size"] <= maximum):
            raise ValueError(f"missing or invalid draft asset: {name}")
        with (output / name).open("xb") as destination:
            download_asset(asset, destination)
        if (output / name).stat().st_size != asset["size"]:
            raise ValueError(f"truncated draft asset: {name}")
    download("release-manifest.json", release.MAX_RECORD_BYTES)
    manifest, plan, _ = verified_manifest(output, expected, version, source)
    names = sorted([*manifest["assets"], "release-manifest.json", "SHA256SUMS"])
    optional_signatures = {n + ".asc" for n in names} | (PQC_ASSETS if pqc else set())
    if not set(names) <= set(by_name) <= set(names) | optional_signatures:
        raise ValueError("draft must contain exactly the planned assets and optional detached signatures")
    for name in names:
        if name != "release-manifest.json":
            limit = manifest["assets"][name]["bytes"] if name in manifest["assets"] else 4096
            download(name, limit)
    verify_assets(output, expected, version, source)
    verify_images(manifest["images"])
    remote_draft(identifier, version, source)
    (output / "release-files.txt").write_text("".join(n + "\n" for n in names))
    (output / "release-notes.md").write_text(render_page(plan, documentation_commit, changes, pqc))
    marker.unlink()


def pqc_checksums(directory):
    rows = []
    for name in ("release-manifest.json", "SHA256SUMS"):
        digest = hashlib.sha512()
        with (directory / name).open("rb") as artifact:
            while chunk := artifact.read(release.packaging.CHUNK):
                digest.update(chunk)
        rows.append(f"{digest.hexdigest()}  {name}\n")
    return "".join(rows).encode("ascii")


def sign_pqc(directory, key_arn, expected_key_sha256, existing_signature=None):
    key = re.fullmatch(r"arn:aws:kms:([a-z0-9-]+):[0-9]{12}:key/[0-9a-f-]{36}", key_arn)
    if key is None:
        raise ValueError("PQC signing requires an immutable KMS key ARN")
    release.digest(expected_key_sha256, "PQC public key")
    kms = ["aws", "kms", "--region", key[1], "--output", "json", "--no-cli-pager",
           "--cli-connect-timeout", "5", "--cli-read-timeout", "15"]
    _, public = command_record([*kms, "get-public-key", "--key-id", key_arn])
    if (public.get("KeyId") != key_arn or public.get("KeySpec") != "ML_DSA_65"
            or public.get("KeyUsage") != "SIGN_VERIFY" or public.get("SigningAlgorithms") != [PQC_ALGORITHM]
            or not isinstance(public.get("PublicKey"), str)
            or hashlib.sha256(base64.b64decode(public["PublicKey"], validate=True)).hexdigest() != expected_key_sha256):
        raise ValueError("KMS returned a different PQC release public key or algorithm")

    checksums = directory / PQC_CHECKSUMS
    with checksums.open("xb") as file:
        file.write(pqc_checksums(directory))
    args = ["--key-id", key_arn, "--message-type", "RAW", "--signing-algorithm", PQC_ALGORITHM,
            "--message", f"fileb://{checksums}"]
    signature = existing_signature
    if signature is None:
        _, signed = command_record([*kms, "sign", *args])
        if (signed.get("KeyId") != key_arn or signed.get("SigningAlgorithm") != PQC_ALGORITHM
                or not isinstance(signed.get("Signature"), str)):
            raise ValueError("KMS returned a signature for a different key or algorithm")
        signature = base64.b64decode(signed["Signature"], validate=True)
    if len(signature) != 3309:
        raise ValueError("invalid ML-DSA-65 signature size")
    signature_path = directory / PQC_SIGNATURE
    with signature_path.open("xb") as file:
        file.write(signature)
    _, verified = command_record([*kms, "verify", *args, "--signature", f"fileb://{signature_path}"])
    if (verified.get("KeyId") != key_arn or verified.get("SigningAlgorithm") != PQC_ALGORITHM
            or verified.get("SignatureValid") is not True):
        raise ValueError("KMS could not verify the PQC release signature")


def published_rc2_assets(identifier, version, source, expected):
    if (identifier, version, source, expected) != RC2_BACKFILL:
        raise ValueError("PQC backfill requires the approved RC2 release ID, tag, source and manifest")
    record = github_release(identifier)
    if (str(record.get("id")) != identifier or record.get("tag_name") != version
            or record.get("target_commitish") != source or record.get("draft") is not False
            or record.get("prerelease") is not True or record.get("immutable") is not False
            or not record.get("published_at")):
        raise ValueError("RC2 backfill requires the original published, editable prerelease")
    verify_release_tag(version, source, required=True)
    assets = release_assets(record)
    original = sorted(
        (name, asset["id"], asset["size"], asset.get("digest"))
        for name, asset in assets.items() if name not in PQC_ASSETS
    )
    if hashlib.sha256(json.dumps(original, separators=(",", ":")).encode()).hexdigest() != RC2_ASSETS_SHA256:
        raise ValueError("published RC2 assets differ from the reviewed snapshot")
    if PQC_SIGNATURE in assets and PQC_CHECKSUMS not in assets:
        raise ValueError("published RC2 PQC signature is missing its checksums")
    return assets


def read_backfill_asset(asset, limit):
    if asset["size"] > limit:
        raise ValueError("RC2 backfill asset exceeds its size limit")
    output = io.BytesIO()
    download_asset(asset, output)
    data = output.getvalue()
    if len(data) != asset["size"] or asset.get("digest") != "sha256:" + hashlib.sha256(data).hexdigest():
        raise ValueError("RC2 backfill asset bytes differ from GitHub metadata")
    return data


def backfill_rc2(identifier, expected, version, source, directory, key_arn, public_key_sha256):
    assets = published_rc2_assets(identifier, version, source, expected)
    directory.mkdir(mode=0o700)
    for name, limit in (("release-manifest.json", release.MAX_RECORD_BYTES), ("SHA256SUMS", 4096)):
        (directory / name).write_bytes(read_backfill_asset(assets[name], limit))
    manifest, _, _ = verified_manifest(directory, expected, version, source)
    verify_checksums(directory, manifest, expected)
    verify_images(manifest["images"])

    checksums = pqc_checksums(directory)
    if PQC_CHECKSUMS in assets and read_backfill_asset(assets[PQC_CHECKSUMS], len(checksums)) != checksums:
        raise ValueError("existing RC2 PQC checksums differ from the reviewed metadata")
    existing_signature = (
        read_backfill_asset(assets[PQC_SIGNATURE], 3309) if PQC_SIGNATURE in assets else None
    )
    sign_pqc(directory, key_arn, public_key_sha256, existing_signature)

    # Upload checksums first so an interrupted upload can resume with the same bytes.
    for name in (PQC_CHECKSUMS, PQC_SIGNATURE):
        assets = published_rc2_assets(identifier, version, source, expected)
        path = directory / name
        if name not in assets:
            endpoint = f"https://uploads.github.com/repos/{REPOSITORY}/releases/{identifier}/assets?name={name}"
            command_record(["gh", "api", "--method", "POST", endpoint,
                            "-H", "Content-Type: application/octet-stream", "--input", str(path)])
            assets = published_rc2_assets(identifier, version, source, expected)
        if name not in assets or read_backfill_asset(assets[name], path.stat().st_size) != path.read_bytes():
            raise ValueError(f"published RC2 PQC asset failed readback: {name}")
    if read_backfill_asset(assets[PQC_CHECKSUMS], len(checksums)) != checksums:
        raise ValueError("published RC2 PQC checksums changed during signature upload")


def verify_uploaded(identifier, expected, version, source, directory, pqc=False):
    manifest, _, _ = verified_manifest(directory, expected, version, source)
    unsigned = sorted([*manifest["assets"], "release-manifest.json", "SHA256SUMS"])
    by_name = release_assets(remote_draft(identifier, version, source))
    signatures = {n + ".asc" for n in unsigned} | (PQC_ASSETS if pqc else set())
    if set(by_name) != set(unsigned) | signatures:
        raise ValueError("signed draft must contain exactly the verified files and required signatures")
    for name, asset in by_name.items():
        path = directory / name
        if not stat.S_ISREG(path.lstat().st_mode) or path.stat().st_size != asset["size"]:
            raise ValueError("uploaded asset type/size differs from the verified local file")
        expected_sha = release.packaging.file_digest(path)
        if asset.get("digest") is not None:
            if asset["digest"] != "sha256:" + expected_sha:
                raise ValueError("uploaded asset digest differs from the verified local file")
        with tempfile.TemporaryFile() as downloaded:
            download_asset(asset, downloaded)
            downloaded.seek(0)
            actual = hashlib.sha256()
            while chunk := downloaded.read(release.packaging.CHUNK):
                actual.update(chunk)
            if actual.hexdigest() != expected_sha:
                raise ValueError("uploaded asset bytes differ from the verified local file")
    if pqc and (directory / PQC_CHECKSUMS).read_bytes() != pqc_checksums(directory):
        raise ValueError("PQC checksums differ from the verified release metadata")
    verify_images(manifest["images"])
    remote_draft(identifier, version, source)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("release-id", "manifest-sha256", "version", "source-commit", "output"):
        parser.add_argument("--" + name, required=True, type=Path if name == "output" else str)
    parser.add_argument("--changes", type=Path)
    parser.add_argument("--documentation-commit")
    parser.add_argument("--pqc", action="store_true", help="include the ML-DSA-65 release checksum signature")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check-draft", action="store_true")
    mode.add_argument("--verify-uploaded", action="store_true")
    mode.add_argument("--sign-pqc", action="store_true")
    mode.add_argument("--backfill-rc2-pqc", action="store_true")
    args = parser.parse_args()
    try:
        release.digest(args.manifest_sha256, "approved manifest")
        if args.check_draft:
            remote_draft(args.release_id, args.version, args.source_commit)
        elif args.verify_uploaded:
            verify_uploaded(args.release_id, args.manifest_sha256, args.version, args.source_commit, args.output, args.pqc)
        elif args.sign_pqc:
            if (args.output / "INCOMPLETE").exists():
                raise ValueError("cannot sign an unverified draft")
            verified_manifest(args.output, args.manifest_sha256, args.version, args.source_commit)
            sign_pqc(args.output, os.environ.get("PQC_SIGNING_KEY_ARN", ""), os.environ.get("PQC_PUBLIC_KEY_SHA256", ""))
        elif args.backfill_rc2_pqc:
            backfill_rc2(args.release_id, args.manifest_sha256, args.version, args.source_commit, args.output,
                         os.environ.get("PQC_SIGNING_KEY_ARN", ""), os.environ.get("PQC_PUBLIC_KEY_SHA256", ""))
            return 0
        else:
            if args.changes is None or not 0 < args.changes.stat().st_size <= 64 * 1024:
                raise ValueError("a nonempty changes file of at most 64 KiB is required")
            prepare(args.release_id, args.manifest_sha256, args.version, args.source_commit,
                    args.output, args.changes.read_text(), args.documentation_commit, args.pqc)
        print("Prepared release checks passed; no release, tag or image was published")
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError, tarfile.TarError, zipfile.BadZipFile, EOFError) as error:
        print(f"prepared release verification failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
