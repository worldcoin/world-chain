"""Verify exact staged release images and exercise persisted state on an isolated dev node."""

import argparse
import base64
import hmac
import importlib.util
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import tempfile
import time
import uuid


spec = importlib.util.spec_from_file_location(
    "distribution_candidate", Path(__file__).with_name("distribution-candidate.py")
)
candidate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(candidate)

NATIVE_MACHINES = {"linux/amd64": "x86_64", "linux/arm64": "aarch64"}
REGISTRY = re.compile(r"[0-9]{12}\.dkr\.ecr\.[a-z0-9-]+\.amazonaws\.com/[a-z0-9][a-z0-9/_-]*")
REPO = "worldcoin/world-chain"
ZERO_HASH = "0x" + "00" * 32
DEV_GENESIS = {
    "config": {
        "chainId": 31337, "terminalTotalDifficulty": "0x0",
        "homesteadBlock": 0, "eip150Block": 0, "eip155Block": 0, "eip158Block": 0,
        "byzantiumBlock": 0, "constantinopleBlock": 0, "petersburgBlock": 0,
        "istanbulBlock": 0, "berlinBlock": 0, "londonBlock": 0, "mergeNetsplitBlock": 0,
        "bedrockBlock": 0, "regolithTime": 0, "canyonTime": 0, "ecotoneTime": 0,
        "fjordTime": 0, "graniteTime": 0, "holoceneTime": 0, "isthmusTime": 0,
        "jovianTime": 0, "karstTime": 0,
        "optimism": {"eip1559Denominator": 50, "eip1559Elasticity": 6, "eip1559DenominatorCanyon": 50},
    },
    "difficulty": "0x0", "timestamp": "0x0", "gasLimit": "0x1c9c380", "alloc": {},
}


def docker(*args, timeout=60):
    return subprocess.check_output(["docker", *args], text=True, timeout=timeout).strip()


def native(target):
    if platform.system() != "Linux" or platform.machine() != NATIVE_MACHINES[target]:
        raise ValueError(f"{target} verification requires a native Linux runner")
    if docker("version", "--format", "{{.Server.Os}}/{{.Server.Arch}}") != target:
        raise ValueError(f"Docker server must use {target}")


def rpc(container, method, params=(), *, key=None):
    request = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    if key is not None:
        def encode(data):
            return base64.urlsafe_b64encode(data).rstrip(b"=")
        claims = encode(b'{"alg":"HS256","typ":"JWT"}') + b"." + encode(
            json.dumps({"iat": int(time.time())}).encode()
        )
        token = (claims + b"." + encode(hmac.digest(key, claims, "sha256"))).decode()
        raw = subprocess.check_output(
            ["docker", "exec", "-i", container, "curl", "--silent", "--fail", "--max-time", "7",
             "--header", "Content-Type: application/json", "--data", request,
             "--config", "-", "http://127.0.0.1:8551"],
            input=f'header = "Authorization: Bearer {token}"\n', text=True, timeout=10,
        )
    else:
        raw = docker("exec", container, "curl", "--silent", "--fail", "--max-time", "2",
                     "--header", "Content-Type: application/json", "--data", request,
                     "http://127.0.0.1:8545", timeout=5)
    response = json.loads(raw)
    if response.get("id") != 1 or response.get("jsonrpc") != "2.0" or "result" not in response:
        raise ValueError(f"dev node returned an invalid response for {method}")
    return response["result"]


def wait_for_rpc(container):
    deadline = time.monotonic() + 55
    while time.monotonic() < deadline:
        try:
            return rpc(container, "eth_getBlockByNumber", ("latest", False))
        except subprocess.CalledProcessError as error:
            if error.returncode not in {7, 28}:
                raise
        time.sleep(0.5)
    raise TimeoutError("synthetic dev node RPC was unavailable")


def advance(container, parent, genesis):
    key = bytes.fromhex(docker("exec", container, "cat", "/app/state/jwt.hex").removeprefix("0x"))
    attrs = {
        "timestamp": hex(int(parent["timestamp"], 16) + 2),
        "prevRandao": ZERO_HASH, "suggestedFeeRecipient": "0x" + "00" * 20,
        "withdrawals": [], "parentBeaconBlockRoot": ZERO_HASH, "transactions": [],
        "noTxPool": True, "gasLimit": DEV_GENESIS["gasLimit"],
        "eip1559Params": "0x0000003200000006", "minBaseFee": 0,
    }

    def select(head, attributes):
        state = {"headBlockHash": head, "safeBlockHash": genesis, "finalizedBlockHash": genesis}
        result = rpc(container, "engine_forkchoiceUpdatedV3", (state, attributes), key=key)
        if result["payloadStatus"]["status"] != "VALID":
            raise ValueError("synthetic forkchoice was rejected")
        return result["payloadId"]

    identifier = select(parent["hash"], attrs)
    payload = rpc(container, "engine_getPayloadV5", (identifier,), key=key)["executionPayload"]
    result = rpc(container, "engine_newPayloadV4", (payload, [], ZERO_HASH, []), key=key)
    if result["status"] != "VALID":
        raise ValueError("synthetic payload was rejected")
    select(payload["blockHash"], None)
    head = rpc(container, "eth_getBlockByNumber", ("latest", False))
    if head["hash"] != payload["blockHash"] or int(head["number"], 16) != int(parent["number"], 16) + 1:
        raise ValueError("selected synthetic block did not become the RPC head")
    return head


def dev_smoke(image, target):
    """Reopen the same data directory with the candidate after a clean stop."""
    identifier = "wc-release-" + uuid.uuid4().hex
    volume = docker("volume", "create", identifier)
    containers = []
    try:
        for attempt in (1, 2):
            container = docker(
                "create", "--platform", target, "--pull", "never", "--network", "none",
                "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
                "--pids-limit", "384", "--memory", "4g", "--cpus", "4",
                "--mount", f"type=volume,source={volume},target=/app", "--tmpfs", "/tmp",
                "--entrypoint", "/usr/local/bin/world-chain", image,
                "node", "--chain", json.dumps(DEV_GENESIS), "--datadir", "/app/state", "--ipcdisable",
                "--disable-discovery",
                "--http", "--http.addr", "127.0.0.1", "--http.api", "eth",
            )
            containers.append(container)
            docker("start", container)
            head = wait_for_rpc(container)
            if attempt == 1:
                if head["number"] != "0x0":
                    raise ValueError("synthetic fixture started with an existing chain")
                genesis = head["hash"]
                block = advance(container, head, genesis)
                checkpoint = advance(container, block, genesis)
            else:
                if head["hash"] != checkpoint["hash"]:
                    raise ValueError("dev node did not reopen at the recorded checkpoint")
                historical = rpc(container, "eth_getBlockByNumber", ("0x1", False))
                if not isinstance(historical, dict) or historical.get("hash") != block["hash"]:
                    raise ValueError("dev node changed a historical block after restarting")
                final = advance(container, head, genesis)
            docker("stop", "--timeout", "15", container, timeout=25)
            if docker("inspect", "--format", "{{.State.ExitCode}}", container) != "0":
                raise ValueError("dev node did not shut down cleanly")
    finally:
        try:
            if containers:
                docker("rm", "--force", *containers)
        finally:
            docker("volume", "rm", volume)
    return {"first_height": int(checkpoint["number"], 16), "final_height": int(final["number"], 16),
            "historical_block": block["hash"]}


def resolve(args):
    candidate.action_run(REPO, args.candidate_run)
    with tempfile.TemporaryDirectory(prefix="distribution-verify-images-") as directory:
        receipts = {}
        for target in NATIVE_MACHINES:
            arch = target.split("/")[1]
            root = Path(directory) / arch
            candidate.download(REPO, args.candidate_run, f"candidate-{arch}", root)
            receipts[arch] = candidate.candidate_receipt(root / "receipt.json", target, args.version, args.commit)
        if receipts["amd64"]["input_digest"] != receipts["arm64"]["input_digest"]:
            raise ValueError("qualification requires the same build inputs on both architectures")
        indexes = {
            variant: {f"linux/{arch}": receipt["images"][variant] for arch, receipt in receipts.items()}
            for variant in candidate.inputs.VARIANTS
        }
        candidate.images.validate_inputs(args.version, args.commit, indexes)
        args.output.mkdir()
        for arch, receipt in receipts.items():
            candidate.package.atomic_write(args.output / f"{arch}.json", candidate.package.json_bytes(receipt))


def pull_platform(registry, target, pins):
    reference = f'{registry}@{pins["manifest_digest"]}'
    docker("pull", "--platform", target, reference, timeout=480)
    repo_digests = json.loads(docker("image", "inspect", "--format", "{{json .RepoDigests}}", reference))
    if not isinstance(repo_digests, list) or reference not in repo_digests:
        raise ValueError("loaded image does not have the verified platform manifest reference")
    if docker("image", "inspect", "--format", "{{.Os}}/{{.Architecture}}", reference) != target:
        raise ValueError("loaded image platform does not match the qualification target")
    return reference


def verify(args):
    if not REGISTRY.fullmatch(args.registry):
        raise ValueError("expected a private ECR repository")
    target = args.platform
    version = args.version
    native(target)
    receipt = candidate.candidate_receipt(args.receipt, target, version, args.commit)
    with tempfile.TemporaryDirectory(prefix="distribution-verify-images-") as directory:
        root = Path(directory)
        payload = root / "payload"
        candidate.private_copy(args.registry, receipt["payload_digest"], target, payload)
        manifest, plan, _ = candidate.carrier_inputs(payload, version, args.commit)
        hashes = candidate.normalized_payload(payload / "payload", root / "checked", plan["binaries"], target)
        if candidate.tree_digest(hashes) != receipt["payload_tree_digest"]:
            raise ValueError("qualification payload changed from the build receipt")

        observed = {}
        for variant, index in receipt["images"].items():
            pins = candidate.images.platform_manifest(args.registry, index, target)
            reference = pull_platform(args.registry, target, pins)
            candidate.check_image(variant, reference, variant, target, hashes, version, args.commit,
                                  manifest["components"])
            observed[variant] = {"index_digest": index, **pins}
        smoke = dev_smoke(f'{args.registry}@{observed["combined"]["manifest_digest"]}', target)
        candidate.package.atomic_write(args.output, candidate.package.json_bytes({
            "schema_version": 1,
            "kind": "release-image-verification",
            "candidate_run_id": args.candidate_run,
            "qualification_run_id": os.environ["GITHUB_RUN_ID"],
            "qualification_run_attempt": os.environ["GITHUB_RUN_ATTEMPT"],
            "version": version,
            "commit": args.commit,
            "platform": target,
            "input_digest": receipt["input_digest"],
            "payload_tree_digest": receipt["payload_tree_digest"],
            "images": observed,
            "executables_sha256": {name: hashes[f"bin/{name}"] for name in plan["binaries"]},
            "dev_restart": smoke,
        }))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate-run", required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--output", required=True, type=Path)
    modes = parser.add_subparsers(dest="mode", required=True)
    modes.add_parser("resolve", help="read both candidate receipts from the trusted build run")
    job = modes.add_parser("verify", help="verify the images from one validated platform receipt")
    job.add_argument("--registry", required=True)
    job.add_argument("--platform", required=True, choices=NATIVE_MACHINES)
    job.add_argument("--receipt", required=True, type=Path)
    args = parser.parse_args()
    if os.environ.get("GITHUB_REF") != "refs/heads/main" or os.environ.get("GITHUB_REPOSITORY") != REPO:
        parser.error("dispatch image verification from worldcoin/world-chain main")
    if (not candidate.RC.fullmatch(args.version) or not re.fullmatch(r"[a-f0-9]{40}", args.commit)
            or args.commit == "0" * 40 or not re.fullmatch(r"[1-9][0-9]{0,19}", args.candidate_run)):
        parser.error("expected a canonical RC version, full commit, and numeric build run ID")
    if args.mode == "resolve":
        resolve(args)
    else:
        verify(args)


if __name__ == "__main__":
    main()
