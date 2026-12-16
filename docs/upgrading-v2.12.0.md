# Upgrading to World Chain v2.12.0-rc.1

This candidate uses [op-reth v2.12.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.12.0) ([source](https://github.com/ethereum-optimism/optimism/commit/1f6ece6047a088756618670394508505591cfcc6)) and [Reth op-v2.8.1-1](https://github.com/ethereum-optimism/reth/commit/da2e2c8ce84762f04788860d4c55ef1b5a13071a). [World Chain’s Reth backports](https://github.com/worldcoin/reth/pull/4) bound discovery packet counters and apply the blocking I/O limit to `eth_createAccessList`. The World Chain schedule retains Karst and does not activate Lagoon or interop. The bundled OP services have separate versions. Qualify the exact execution and consensus binaries together before rollout.

## Follower upgrade and recovery

For a canary, retain an untouched follower or a consistent offline snapshot of the execution database, static files, RocksDB, proof history and op-node data. Start the new pair on a copy. Keep the existing storage layout. Check unsafe, safe and finalized heads, compare the safe output root with a trusted follower, and verify historical state and proofs before and after restart. Check transaction forwarding, WebSocket connectivity and error rates before routing traffic. If any check fails, return traffic to the untouched follower or restore the complete snapshot with the previous binaries. An unchanged database marker does not guarantee downgrade safety.

**Rollback limitation.** In a synthetic test, v2.9.0-rc.1 (`ed6a716`) reopened both DBv1 and DBv2 after v2.12.0-rc.1 imported a deposit with a mint of `2^128 + 10`. On both layouts, the old client returned `-32603` for `eth_getTransactionByHash` on that deposit. The test bypassed the L1 portal. Restore the pre-upgrade snapshot before starting the previous client and verify historical reads before serving traffic.

[op-reth v2.11.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.11.0) includes a fix for a storage-v2 full-node restart failure. [Historical proof fixes](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.10.0) preserve the 1,024-key limit and correct new unwinds. If a previous unwind damaged the proof store, preserve it and initialize a fresh proof directory with `world-chain proofs init` while the node is stopped. Verify the available history window before serving requests. See the [earlier upgrade guide](upgrading-v2.9.0.md) for changes since v2.8.3.

## RPC and node settings

| Flag | Operator action |
| --- | --- |
| `--chain` | Specify `worldchain`, `worldchain-sepolia`, `dev` or a custom genesis file. The previous implicit `optimism` default and other OP presets are unsupported. Local `--dev` still selects the dev chain. |
| `--snap.v2` | Remove this flag. World Chain rejects snap/2 because OP blocks lack canonical block access lists. Flashblock access lists cannot supply them. |
| `--ws.origins` | Check browser origins on shared and dedicated listeners. Disallowed and duplicate origins return HTTP 403. |
| `--gpo.ignoreprice` | The default is now 2 wei. Use 0 to retain the previous sampling threshold. |
| `--txpool.minimum-priority-fee` | Check legacy and EIP-2930 admission against the configured floor. |
| `--txpool.enforce-tracked-nonce` | Leave disabled where reorgs can lower a sender nonce. |
| `--rollup.block-time` | Set the block interval in seconds for custom chains. Pending execution uses the chain hint or a two-second fallback when unset. |
| `--proofs-history.prefetch-threads` | Optional cache warming for proof history. Defaults to 0, with a maximum of 64. |

Review [Reth v2.8.0](https://github.com/paradigmxyz/reth/releases/tag/v2.8.0) for trace output, loopback HTTP compression and thread settings. The OP upgrade also [widens deposit mint values to 256 bits](https://github.com/ethereum-optimism/optimism/pull/24257). Protected builders target [signer v0.2.1](signer-integration.md). JSON-RPC remains the default and binary transport is opt-in.

## Proof-history RPC

Enable the `eth` namespace on the transport used for `eth_getProof`. The authenticated Engine endpoint continues to serve that method with JWT authentication. Enable `debug` on a private transport for any proof client that uses `debug_executePayload`, `debug_executionWitness` or `debug_proofsSyncStatus`. Verify each client can reach its intended transport before switching traffic. Keep access to the IPC socket restricted by filesystem permissions.

## Dispute game compatibility

The v2.12.0-rc.1 source distribution retires the custom WIP-1006 game and workers. The native devnet and withdrawal helper use the OP Stack permissioned dispute game (type 1). The node upgrade does not change deployed contracts, respected game types or signer configuration.

Before replacing any proof services, inventory existing games, pending withdrawals and unsettled bonds. Retain the matching [historical release and worker artifacts](https://github.com/worldcoin/world-chain/blob/edd0e69795073162276865689f408c22c794ddfb/docs/proof/release.md) and continue servicing those games through finality, withdrawal completion and settlement. Changing the respected game type requires a separate governance decision. The independent KMS signer and execution proof history are unaffected by this retirement.
