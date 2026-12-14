#!/usr/bin/env python3
"""Prepare a zero-value Safe call for Transaction Builder without executing it."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

ZERO = "0x" + "00" * 20


def address(value):
    if not re.fullmatch(r"0x[0-9a-fA-F]{40}", value or "") or value.lower() == ZERO:
        raise ValueError("expected a nonzero 20-byte address")
    return value.lower()


def hex_bytes(value, size=None):
    if not re.fullmatch(r"0x(?:[0-9a-fA-F]{2})*", value or ""):
        raise ValueError("expected 0x-prefixed bytes")
    if size is not None and len(value) != 2 + size * 2:
        raise ValueError(f"expected {size} bytes")
    return value.lower()


def cast(*args):
    # Cast failures can echo authenticated RPC URLs, so do not relay raw stderr.
    try:
        result = subprocess.run(["cast", *map(str, args)], capture_output=True, text=True, timeout=60)
    except subprocess.TimeoutExpired as error:
        raise ValueError(f"cast {args[0]} timed out after 60 seconds") from error
    if result.returncode:
        raise ValueError(f"cast {args[0]} failed; check inputs, contract ABI and RPC availability")
    return result.stdout.strip()


class Chain:
    def __init__(self, args):
        self.rpc = args.rpc_url
        if not self.rpc:
            raise ValueError("set L1_RPC_URL or --rpc-url")
        self.chain_id = int(cast("chain-id", "--rpc-url", self.rpc, "--rpc-timeout", 50))
        if self.chain_id != args.chain_id:
            raise ValueError(f"RPC chain ID {self.chain_id} differs from expected {args.chain_id}")
        self.safe = address(args.safe)
        self.require_code(self.safe)
        self.owners = sorted(address(owner) for owner in self.call(self.safe, "getOwners()(address[])", json_result=True))
        if len(self.owners) != 2 or len(set(self.owners)) != 2 or int(self.call(self.safe, "getThreshold()(uint256)")) != 2:
            raise ValueError("expected a 2-of-2 Safe with two distinct owners")
        modules, _ = self.call(self.safe, "getModulesPaginated(address,uint256)(address[],address)", "0x" + "0" * 39 + "1", 1, json_result=True)
        if modules:
            raise ValueError("Safe modules can bypass the threshold; disable them first")

    def call(self, target, signature, *args, json_result=False):
        result = cast("call", target, signature, *args, "--rpc-url", self.rpc, "--rpc-timeout", 50, "--json")
        values = json.loads(result)
        if isinstance(values, dict):
            if values.get("success") is not True or not isinstance(values.get("data"), list):
                raise ValueError("unexpected cast call JSON response")
            values = values["data"]
        if not isinstance(values, list) or not values:
            raise ValueError("expected ABI outputs from cast call")
        # Cast JSON is an array of ABI outputs, including a nested array for address[].
        value = values[0] if len(values) == 1 else values
        if not json_result and isinstance(value, bool):
            return "true" if value else "false"
        return value if json_result else str(value)

    def require_code(self, target):
        if cast("code", address(target), "--rpc-url", self.rpc, "--rpc-timeout", 50) in ("0x", "0x0"):
            raise ValueError(f"no contract code at {target}")


def write_json(path, value):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2) + "\n")
    print(f"Wrote {path}")


def builder(chain, target, data, name):
    chain.require_code(target)
    return {
        "version": "1.0", "chainId": str(chain.chain_id), "createdAt": int(time.time() * 1000),
        "meta": {"name": name, "description": "Review targets and calldata before signing.", "createdFromSafeAddress": chain.safe},
        "transactions": [{"to": address(target), "value": "0", "data": hex_bytes(data), "contractMethod": None, "contractInputsValues": None}],
    }


def prepare(args):
    chain = Chain(args)
    data = args.data or cast("calldata", args.signature, *args.arguments)
    output = builder(chain, args.target, data, args.signature or "Administrative call")
    print(f"Target: {address(args.target)}\nFunction: {args.signature or 'raw calldata'}\nArguments: {args.arguments}")
    write_json(args.out, output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--safe", default=os.environ.get("GOVERNANCE_SAFE"))
    parser.add_argument("--rpc-url", default=os.environ.get("L1_RPC_URL"))
    parser.add_argument("--chain-id", type=int, default=os.environ.get("L1_CHAIN_ID", "11155111"))
    parser.add_argument("--out", required=True, help="Output file for preparation commands")
    sub = parser.add_subparsers(dest="operation", required=True)
    call = sub.add_parser("call", help="Prepare any zero-value contract CALL by ABI or raw calldata")
    call.add_argument("target")
    call.add_argument("signature", nargs="?")
    call.add_argument("arguments", nargs="*")
    call.add_argument("--data")
    args = parser.parse_args()
    if bool(args.signature) == bool(args.data) or (args.data and args.arguments):
        parser.error("provide either a function signature with arguments or --data")
    try:
        prepare(args)
    except (ValueError, OSError, KeyError, TypeError) as error:
        # File and parse errors contain public inputs; cast errors are redacted above.
        print(f"Error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
