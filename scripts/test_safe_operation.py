import argparse
import importlib.util
import json
from pathlib import Path
import subprocess
import unittest
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location("safe_operation", Path(__file__).with_name("safe-operation.py"))
operation = importlib.util.module_from_spec(spec)
spec.loader.exec_module(operation)

SAFE = "0x" + "11" * 20
GAME = "0x" + "22" * 20
VERIFIER = "0x" + "33" * 20


class SafeOperationTest(unittest.TestCase):
    owners = ["0x" + "44" * 20, "0x" + "55" * 20]

    def test_rejects_malformed_addresses_and_hex(self):
        for value in (operation.ZERO, "0x1234", "$(command)", None):
            with self.assertRaises(ValueError):
                operation.address(value)
        for value in ("0x1", "0xzz", "12", "0x"):
            with self.assertRaises(ValueError):
                operation.hex_bytes(value, 48)

    def test_cast_failure_redacts_rpc(self):
        failure = subprocess.CompletedProcess([], 1, "", "failed: https://rpc.example/credential")
        with patch.object(operation.subprocess, "run", return_value=failure):
            with self.assertRaisesRegex(ValueError, "cast call failed") as error:
                operation.cast("call", "--rpc-url", "https://rpc.example/credential")
        self.assertNotIn("credential", str(error.exception))

    def test_decodes_current_and_legacy_cast_json(self):
        chain = operation.Chain.__new__(operation.Chain)
        chain.rpc = "local-test"
        for response in ('["42"]', '{"schema_version":1,"success":true,"data":["42"]}'):
            with patch.object(operation, "cast", return_value=response):
                self.assertEqual(chain.call(SAFE, "getThreshold()(uint256)"), "42")
        for response in ('[true]', '{"schema_version":1,"success":true,"data":[true]}'):
            with patch.object(operation, "cast", return_value=response):
                self.assertEqual(chain.call(VERIFIER, "verify(bytes,bytes32,bytes)(bool)"), "true")

    def test_chain_rejects_wrong_threshold_and_modules(self):
        args = argparse.Namespace(rpc_url="local-test", chain_id=11155111, safe=SAFE)
        def fake_cast(*args):
            if args[0] == "chain-id":
                return "11155111"
            if args[0] == "code":
                return "0x1234"
            if args[2] == "getOwners()(address[])":
                return json.dumps([self.owners])
            if args[2] == "getThreshold()(uint256)":
                return '["1"]'
            raise AssertionError(args)
        with patch.object(operation, "cast", side_effect=fake_cast):
            with self.assertRaisesRegex(ValueError, "2-of-2"):
                operation.Chain(args)
        def module_cast(*args):
            if args[0] == "call" and args[2] == "getThreshold()(uint256)":
                return '["2"]'
            if args[0] == "call" and args[2].startswith("getModulesPaginated"):
                return json.dumps([[VERIFIER], operation.ZERO])
            return fake_cast(*args)
        with patch.object(operation, "cast", side_effect=module_cast):
            with self.assertRaisesRegex(ValueError, "modules"):
                operation.Chain(args)
        with patch.object(operation, "cast", return_value="1"):
            with self.assertRaisesRegex(ValueError, "chain ID"):
                operation.Chain(args)

    def test_builder_exports_call_fields(self):
        data = operation.cast("calldata", "setImplementation(uint32,address,bytes)", 1, VERIFIER, "0x")
        output = operation.builder(Mock(chain_id=11155111, safe=SAFE), GAME, data, "Register game")
        self.assertEqual(output["chainId"], "11155111")
        self.assertEqual(output["meta"]["createdFromSafeAddress"], SAFE)
        self.assertEqual(output["transactions"][0]["value"], "0")
        self.assertEqual(output["transactions"][0]["data"], data)


if __name__ == "__main__":
    unittest.main()
