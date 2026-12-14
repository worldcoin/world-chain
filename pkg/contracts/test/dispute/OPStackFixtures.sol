// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Test} from "@forge-std/Test.sol";

import {IDisputeGameFactory} from "@optimism-bedrock/interfaces/dispute/IDisputeGameFactory.sol";
import {IProxyAdmin} from "@optimism-bedrock/interfaces/universal/IProxyAdmin.sol";

/// Deploy the pinned OP factory behind its standard proxy for governance tests.
abstract contract OPStackFixtures is Test {
    IDisputeGameFactory internal dgf;

    function setUp() public virtual {
        IProxyAdmin proxyAdmin =
            IProxyAdmin(deployCode("opstack/out/ProxyAdmin.sol/ProxyAdmin.json", abi.encode(address(this))));
        address implementation = deployCode("opstack/out/DisputeGameFactory.sol/DisputeGameFactory.json");
        dgf = IDisputeGameFactory(deployCode("opstack/out/Proxy.sol/Proxy.json", abi.encode(address(proxyAdmin))));
        proxyAdmin.upgradeAndCall(
            payable(address(dgf)), implementation, abi.encodeCall(IDisputeGameFactory.initialize, (address(this)))
        );
    }
}
