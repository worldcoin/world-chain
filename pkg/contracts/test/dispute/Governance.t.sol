// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Governance, CheckGovernance} from "../../scripts/devnet/Governance.s.sol";
import {OPStackFixtures} from "./OPStackFixtures.sol";
import {SafeProxyFactory} from "@safe-global/safe-contracts/contracts/proxies/SafeProxyFactory.sol";
import {
    CompatibilityFallbackHandler
} from "@safe-global/safe-contracts/contracts/handler/CompatibilityFallbackHandler.sol";
import {GameType} from "@optimism-bedrock/src/dispute/lib/Types.sol";
import {Safe} from "@safe-global/safe-contracts/contracts/Safe.sol";
import {Enum} from "@safe-global/safe-contracts/contracts/common/Enum.sol";

abstract contract TestGovernanceConfig is Governance {
    bool internal safeMode;
    address internal safeAddress;
    uint256 internal firstKey = 0xA11CE;
    uint256 internal secondKey = 0xB0B;
    string internal safeTxOut;

    function configure(bool mode, address account, uint256 first, uint256 second) public {
        safeMode = mode;
        safeAddress = account;
        firstKey = first;
        secondKey = second;
    }

    function setSafeTxOut(string memory path) public {
        safeTxOut = path;
    }

    // Process-wide environment mutations race between parallel Forge tests.
    function _safeTxOut() internal view virtual override returns (string memory) {
        return safeTxOut;
    }

    function _safeMode() internal view virtual override returns (bool) {
        return safeMode;
    }

    function _safeAddress() internal view virtual override returns (address) {
        return safeAddress;
    }

    function _signerKeys() internal view virtual override returns (uint256, uint256) {
        return (firstKey, secondKey);
    }

    function _relayerKey() internal pure virtual override returns (uint256) {
        return 0xCAFE;
    }
}

contract GovernanceHarness is TestGovernanceConfig {
    function execute(uint256 key, address target, bytes calldata data) external {
        _executeGovernance(key, target, data);
    }

    function signatures(bytes32 digest) external view returns (bytes memory) {
        return _safeSignatures(digest);
    }

    function fail() external pure {
        revert("deliberate failure");
    }
}

contract GovernanceTest is OPStackFixtures {
    uint256 internal constant FIRST_KEY = 0xA11CE;
    uint256 internal constant SECOND_KEY = 0xB0B;
    uint256 internal constant RELAYER_KEY = 0xCAFE;
    GovernanceHarness internal executor;
    Safe internal safe;

    function setUp() public override {
        super.setUp();
        executor = new GovernanceHarness();
        address[] memory owners = new address[](2);
        owners[0] = vm.addr(FIRST_KEY);
        owners[1] = vm.addr(SECOND_KEY);
        bytes memory initializer = abi.encodeCall(
            Safe.setup,
            (owners, 2, address(0), "", address(new CompatibilityFallbackHandler()), address(0), 0, payable(address(0)))
        );
        safe = Safe(payable(address(new SafeProxyFactory().createProxyWithNonce(address(new Safe()), initializer, 0))));
        executor.configure(true, address(safe), FIRST_KEY, SECOND_KEY);
        dgf.transferOwnership(address(safe));
    }

    function test_safeSignsInOwnerOrderAndExecutes() public {
        executor.execute(
            0, address(dgf), abi.encodeWithSignature("setInitBond(uint32,uint256)", uint32(1), uint256(42))
        );
        assertEq(dgf.initBonds(GameType.wrap(1)), 42);
        assertEq(safe.nonce(), 1);
    }

    function test_safeExecutesWithReversedSignerConfiguration() public {
        executor.configure(true, address(safe), SECOND_KEY, FIRST_KEY);
        executor.execute(
            0, address(dgf), abi.encodeWithSignature("setInitBond(uint32,uint256)", uint32(1), uint256(42))
        );
        assertEq(dgf.initBonds(GameType.wrap(1)), 42);
    }

    function test_environmentSafeConfiguration() public {
        vm.setEnv("GOVERNANCE_MODE", "safe");
        vm.setEnv("GOVERNANCE_SAFE", vm.toString(address(safe)));
        vm.setEnv("GOVERNANCE_SIGNER_1_PRIVATE_KEY", "");
        vm.setEnv("GOVERNANCE_SIGNER_2_PRIVATE_KEY", "");
        CheckGovernance checker = new CheckGovernance();
        checker.run();
        vm.setEnv("GOVERNANCE_MODE", "invalid");
        vm.expectRevert("Governance: invalid mode");
        checker.run();
        vm.setEnv("GOVERNANCE_MODE", "eoa");
    }

    function test_preparesSafeCallsWithoutKeysOrExecution() public {
        executor.setSafeTxOut("cache/governance-test.safe.json");
        executor.configure(true, address(safe), 0, 0);
        bytes memory data = abi.encodeWithSignature("setInitBond(uint32,uint256)", uint32(1), uint256(42));
        uint256 beforeBond = dgf.initBonds(GameType.wrap(1));
        executor.execute(0, address(dgf), data);
        executor.execute(0, address(dgf), data);
        string memory json = vm.readFile("cache/governance-test.safe.json");
        assertEq(vm.parseJsonString(json, ".chainId"), vm.toString(block.chainid));
        assertEq(vm.parseJsonAddress(json, ".meta.createdFromSafeAddress"), address(safe));
        assertEq(vm.parseJsonAddress(json, ".transactions[0].to"), address(dgf));
        assertEq(vm.parseJsonBytes(json, ".transactions[1].data"), data);
        assertEq(dgf.initBonds(GameType.wrap(1)), beforeBond);
        assertEq(safe.nonce(), 0);
        executor.setSafeTxOut("");
    }

    function test_safeRejectsDuplicateSigners() public {
        executor.configure(true, address(safe), FIRST_KEY, FIRST_KEY);
        vm.expectRevert("Governance: two distinct keys required");
        executor.execute(0, address(dgf), hex"1234");
    }

    function test_safeRejectsNonOwnerSigner() public {
        executor.configure(true, address(safe), FIRST_KEY, RELAYER_KEY);
        vm.expectRevert("Governance: signer mismatch");
        executor.execute(0, address(dgf), hex"1234");
    }

    function test_safeRejectsThresholdChange() public {
        vm.prank(address(safe));
        safe.changeThreshold(1);
        vm.expectRevert("Governance: expected 2-of-2 Safe");
        executor.execute(0, address(dgf), hex"1234");
    }

    function test_safeRejectsModules() public {
        vm.prank(address(safe));
        safe.enableModule(vm.addr(RELAYER_KEY));
        vm.expectRevert("Governance: modules bypass threshold");
        executor.execute(0, address(dgf), hex"1234");
    }

    function test_safeRejectsSingleSignature() public {
        bytes memory data = abi.encodeWithSignature("setInitBond(uint32,uint256)", uint32(1), uint256(42));
        bytes32 digest =
            safe.getTransactionHash(address(dgf), 0, data, Enum.Operation.Call, 0, 0, 0, address(0), address(0), 0);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(FIRST_KEY, digest);
        vm.expectRevert("GS020");
        safe.execTransaction(
            address(dgf),
            0,
            data,
            Enum.Operation.Call,
            0,
            0,
            0,
            address(0),
            payable(address(0)),
            abi.encodePacked(r, s, v)
        );
    }

    function test_safeRejectsDirectDeployerAdministration() public {
        vm.prank(vm.addr(RELAYER_KEY));
        vm.expectRevert("Ownable: caller is not the owner");
        dgf.setInitBond(GameType.wrap(1), 42);
    }

    function test_safePropagatesExecutionFailure() public {
        vm.expectRevert("GS013");
        executor.execute(0, address(executor), abi.encodeCall(GovernanceHarness.fail, ()));
        assertEq(safe.nonce(), 0);
    }

    function test_eoaExecution() public {
        executor.configure(false, address(0), FIRST_KEY, SECOND_KEY);
        vm.prank(address(safe));
        dgf.transferOwnership(vm.addr(FIRST_KEY));
        executor.execute(
            FIRST_KEY, address(dgf), abi.encodeWithSignature("setInitBond(uint32,uint256)", uint32(1), uint256(42))
        );
        assertEq(dgf.initBonds(GameType.wrap(1)), 42);
    }

    function test_eoaPropagatesExecutionFailure() public {
        executor.configure(false, address(0), FIRST_KEY, SECOND_KEY);
        vm.expectRevert("deliberate failure");
        executor.execute(FIRST_KEY, address(executor), abi.encodeCall(GovernanceHarness.fail, ()));
    }
}
