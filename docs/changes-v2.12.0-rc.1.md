### Upgrading from v2.8.3

World Chain v2.12.0-rc.1 includes the changes since v2.8.3, the last full release. It uses [op-reth v2.12.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.12.0) and [World Chain's Reth backports](https://github.com/worldcoin/reth/pull/4) on [Reth op-v2.8.1-1](https://github.com/ethereum-optimism/reth/commit/da2e2c8ce84762f04788860d4c55ef1b5a13071a). The release keeps the World Chain fork schedule through Karst. Lagoon and interop remain disabled.

**Before restarting**, set `--chain worldchain` or `--chain worldchain-sepolia`, remove `--snap.v2` and remove zero overrides for the three RPC concurrency flags below. Review the gas cap, historical reads and proof-history settings before routing traffic.

Keep an untouched follower or an offline snapshot of the execution database, static files, RocksDB, proof history and op-node data. Start the new pair on a copy with the existing storage layout. Use bundled `op-node v1.20.2-worldchain.6` for the first canary. Check unsafe, safe and finalized heads, compare safe output roots, and verify historical state and proofs before and after restart. Check transaction forwarding, WebSocket subscriptions, RPC latency and error rates before switching traffic.

An ordinary follower needs an execution client and op-node. Unsafe-block evidence forwarding requires the bundled op-node's evidence API. Qualify the exact upstream op-node and execution pairing separately if you use stock op-node with that feature disabled.

**Rollback requires a clean restore.** Redirect traffic to the untouched follower or restore the complete snapshot with the previous binaries. In a synthetic test that bypassed the L1 Portal, v2.9.0-rc.1 reopened both DBv1 and DBv2 but returned `-32603` for `eth_getTransactionByHash` on a deposit with a mint of `2^128 + 10`. A direct downgrade to v2.8.3 on data written by this release remains unqualified. [Upgrade and recovery guide](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/upgrading-v2.12.0.md)

## Changes adopted from upstream

| Area | Operator impact | Upstream |
| --- | --- | --- |
| Execution and RPC | Gas estimation now honors the RPC gas cap. Call batches, historical reads, traces, cache defaults and engine flags change as described below. | [op-reth v2.9.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.9.0), [Reth #27384](https://github.com/paradigmxyz/reth/pull/27384), [OP Reth #44](https://github.com/ethereum-optimism/reth/pull/44) |
| Historical proofs | Both proof paths accept at most 1,024 storage keys per request. New unwinds preserve proof history. If an earlier unwind damaged the store, preserve it and initialize a fresh proof directory with `world-chain proofs init` while the node is stopped. | [Reth #27716](https://github.com/paradigmxyz/reth/pull/27716), [OP proof RPC fix](https://github.com/ethereum-optimism/optimism/commit/f84988888034b4692715e528a1d9fc69de511eab), [op-reth v2.10.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.10.0) |
| Storage | Fixes a storage-v2 full-node restart failure. Keep the existing storage layout when upgrading. | [op-reth v2.11.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.11.0) |
| Execution defaults | Review trace output, loopback HTTP compression and thread settings. | [op-reth v2.12.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.12.0), [Reth v2.8.0](https://github.com/paradigmxyz/reth/releases/tag/v2.8.0) |
| Deposits | Deposit mint values now use 256 bits. Check indexers that decode this field. | [Optimism #24257](https://github.com/ethereum-optimism/optimism/pull/24257) |
| Resource limits | Bounds per-IP discovery counters and applies the existing blocking I/O limit to `eth_createAccessList`. | [Reth #28866](https://github.com/paradigmxyz/reth/pull/28866), [Reth #28755](https://github.com/paradigmxyz/reth/pull/28755) |

### Upstream flag changes

| Flag | Behavior in this release | Operator action |
| --- | --- | --- |
| `--rpc.gascap` | Also limits `eth_estimateGas`. Default 50,000,000 gas. | Set an explicit budget if needed for your RPC workload. Block and protocol limits still apply. |
| `--rpc.max-tracing-requests` | Rejects 0. Default depends on available CPUs. | Remove a zero override to use the default. Measure sync and RPC latency before raising it. |
| `--rpc.max-blocking-io-requests` | Rejects 0. Default 256. | Remove a zero override to use the default. |
| `--rpc.proof-permits` | Rejects 0. Default 25. | Remove a zero override to use the default. |
| `--rpc-cache.max-blocks` | Default falls from 5,000 to 1,000 entries. | Measure recent block-cache coverage before tuning. |
| `--rpc-cache.max-receipts` | Default falls from 2,000 to 500 entries. | Measure recent receipt-cache coverage before tuning. |
| `--rpc-cache.max-blocks-bytes` | New block-cache byte limit. Default 2 GiB. | Include the byte limit in memory and cache sizing. |
| `--rpc-cache.max-receipts-bytes` | New receipt-cache byte limit. Default 1 GiB. | Include the byte limit in memory and cache sizing. |
| `--rpc-cache.idle-timeout` | New idle eviction setting. Default one hour. | Check cache misses before changing it. |
| `--engine.sender-recovery-cache` | Enabled by default. | Set `false` to disable it. |
| `--engine.backfill-threshold` | Configurable. Default remains 32 blocks. | Keep the default unless catch-up measurements justify tuning. |
| `--ws.origins` | WebSocket upgrades reject disallowed origins and duplicate `Origin` headers with HTTP 403. | Check browser origins on shared and dedicated listeners. |
| `--gpo.ignoreprice` | Default is 2 wei. | Set 0 to retain the previous sampling threshold. |
| `--txpool.minimum-priority-fee` | The configured floor also applies to legacy and EIP-2930 admission. | Check consumers using those transaction types. |
| `--txpool.enforce-tracked-nonce` | Optional enforcement of the tracked nonce on admission. | Leave disabled where a reorg can lower a sender nonce. |
| `--rollup.block-time` | Dates pending blocks using a chain hint or a two-second fallback when unset. | Set the block interval in seconds for custom chains. |
| `--proofs-history.prefetch-threads` | Optional cache warming. Default 0, maximum 64. | Tune against proof-history persistence and memory use. |
| `--check-recent-txs-depth` | The bundled op-batcher accepts 0 through 128. Default 0 disables the startup lookup. | Check an existing override before restart. |

Use the RPC listener or gateway to restrict expensive methods when a previous zero override served that purpose. Tune tracing, blocking I/O and proof concurrency independently.

### RPC compatibility

| Request or surface | Behavior in this release |
| --- | --- |
| `eth_estimateGas` | Estimates that need more gas than `--rpc.gascap` fail. |
| Pruned historical reads | Return JSON-RPC error `4444` with the requested and earliest available blocks. Update consumers that match the previous error. |
| `trace_callMany` without a block | Defaults to `latest`. Pass `pending` or an explicit block for a different scope. |
| `trace_filter` without bounds | Defaults to the latest block only. Set both bounds for a historical range. |
| Default prestate tracer | Omits accounts that were empty before execution. |
| `eth_callMany`, `trace_callMany` and `debug_traceCallMany` | Up to 1,024 calls per request, sharing the RPC gas cap. |
| `eth_getProof` | Requests for more than 1,024 storage keys return `-32602`. Verify proofs against the requested block's state root across head changes and check both RPC configuration and underlying retention. |
| Proof-history debug methods | Enable `debug` on the private transport used by `debug_executePayload`, `debug_executionWitness` and `debug_proofsSyncStatus`. JWT-authenticated `eth_getProof` remains available on the Engine endpoint. |
| `eth_sendRawTransaction` | Verify sequencer receipt separately from local pool admission. |

### Bundled OP changes

| Component | Bundled version | Notable changes |
| --- | --- | --- |
| op-node | `v1.20.2-worldchain.6` | Optional signed unsafe-block evidence, remote sequencing signatures, L1 and payload validation, and bounded receipt prefetch. [Optimism #24215](https://github.com/ethereum-optimism/optimism/pull/24215), [#24361](https://github.com/ethereum-optimism/optimism/pull/24361), [#24362](https://github.com/ethereum-optimism/optimism/pull/24362) |
| op-batcher | `v1.18.1-worldchain.5` | Remote transaction signing supports calldata and blob DA. Includes L1 header checks and bounded nonce retries. [Optimism #24366](https://github.com/ethereum-optimism/optimism/pull/24366) |
| op-proposer | `v1.17.1-worldchain.4` | Optional remote transaction signing and shared OP RPC hardening. [Optimism #24311](https://github.com/ethereum-optimism/optimism/pull/24311) |
| op-challenger | `v1.12.0-worldchain.5` | Optional remote transaction signing and L1 header checks. [Optimism #24366](https://github.com/ethereum-optimism/optimism/pull/24366) |
| op-conductor | `v0.9.6-worldchain.4` | Waits for the first health result and selects a transfer target before stopping the sequencer. [Optimism #24552](https://github.com/ethereum-optimism/optimism/pull/24552), [#24599](https://github.com/ethereum-optimism/optimism/pull/24599) |
| op-dispute-mon | `v1.6.6-worldchain.4` | Rejects malformed replies. Verify historical safe-head coverage before relying on a forecast. [Optimism #24311](https://github.com/ethereum-optimism/optimism/pull/24311) |
| Kona Host | `v1.9.0-worldchain.1` | Bounds beacon response time and size. Keep credentials out of beacon URLs. [Optimism #24253](https://github.com/ethereum-optimism/optimism/pull/24253), [#24360](https://github.com/ethereum-optimism/optimism/pull/24360), [#24584](https://github.com/ethereum-optimism/optimism/pull/24584) |
| op-deployer | `v0.9.0-worldchain.2` | Available in the OP and combined distributions with Forge and Cast. |
| Cannon | `v0.0.0-worldchain.1` | Includes historical helpers for the supported permissioned dispute tooling. |

The bundle includes OP's libp2p 0.52.0, pubsub 0.18.0, Pion and klauspost/compress 1.20.5 updates. The updated Go services use Go 1.26.12. The affected OP networking builds use x/net 0.64.0. [Optimism #24436](https://github.com/ethereum-optimism/optimism/pull/24436), [#24425](https://github.com/ethereum-optimism/optimism/pull/24425), [Go IDNA advisory](https://pkg.go.dev/vuln/GO-2026-7051), [Go reverse proxy advisory](https://pkg.go.dev/vuln/GO-2026-7052)

## World Chain changes

| Change | Operator impact |
| --- | --- |
| [Execution client](https://github.com/worldcoin/world-chain/pull/1289) | Integrates the upstream engine while preserving the World Chain fork schedule, PBH and Flashblock access lists. |
| [Consistent pending RPC](https://github.com/worldcoin/world-chain/pull/1247) | Pending requests use an executed Flashblock view. |
| [Flashblock evidence](https://github.com/worldcoin/world-chain/pull/1233) and [receipt proofs](https://github.com/worldcoin/world-chain/pull/1257) | Optional signed frames, transaction proofs and receipt proofs let consumers verify preconfirmations. Use safe and finalized heads for settlement. |
| [Unsafe-block evidence](https://github.com/worldcoin/world-chain/pull/1238) | Optional exact-hash forwarding to the paired op-node preserves the original signed payload, response version and missing or expired error. |
| [Protected signing](https://github.com/worldcoin/world-chain/pull/1234) and [publisher grants](https://github.com/worldcoin/world-chain/pull/1251) | Optional mTLS signing for PBH transactions, Flashblocks and publication grants. The client verifies returned signatures before use. |
| [Binary signing](https://github.com/worldcoin/world-chain/pull/1266) and [hybrid TLS](https://github.com/worldcoin/world-chain/pull/1286) | Targets kms-tee-signer v0.2.1. TLS 1.3 prefers X25519MLKEM768 and allows X25519. The binary transport preserves exact signing bytes and is opt-in. JSON-RPC remains the default. |
| [Publisher recovery](https://github.com/worldcoin/world-chain/pull/1261) and [handover](https://github.com/worldcoin/world-chain/pull/1288) | [Rejects stale publisher grants](https://github.com/worldcoin/world-chain/pull/1236), restores protected publication after failover and retains signer admission during handover. |
| [PBH validation](https://github.com/worldcoin/world-chain/pull/1187) and [local signing](https://github.com/worldcoin/world-chain/pull/1255) | Rejects proof coordinates outside the BN254 field and uses updated arithmetic dependencies for local PBH signing. |
| [Proof-history namespaces](https://github.com/worldcoin/world-chain/pull/1295) | Proof-history RPCs honor the per-transport namespace configuration. Keep witness and proof-monitoring methods on approved private routes. |
| Execution dependencies | Updates Rust dependencies, including the CLI parser, byte buffers and SQL driver. [#1262](https://github.com/worldcoin/world-chain/pull/1262), [Cargo updates](https://github.com/worldcoin/world-chain/commit/d2777c56d8f8d98c071f5957d36de4d84c5c47e6) |
| [AMD64 crypto](https://github.com/worldcoin/world-chain/pull/1285) | Selects the serial Dalek backend on GNU Linux x86-64. |
| [Dispute games](https://github.com/worldcoin/world-chain/pull/1283) | Removes WIP-1006 from the distribution. The withdrawal helper uses OP permissioned games (type 1). Existing contracts and respected game types are unchanged. Keep historical workers until all existing games, withdrawals and bonds settle. |
| [Distribution](https://github.com/worldcoin/world-chain/pull/1231) | Ships combined and separate World Chain and OP images, binary archives for both architectures, pinned source archives and deployment examples. |
| [Version reporting](https://github.com/worldcoin/world-chain/pull/1277) | The execution client's `web3_clientVersion` and `--version` include the exact prerelease version. Use the signed manifest to resolve an installed image digest to its bundle and component builds. |
| [Release verification](https://github.com/worldcoin/world-chain/pull/1278) | Adds optional ML-DSA-65 signing over `release-checksums.sha512`, which binds `release-manifest.json` and `SHA256SUMS`. OpenPGP verification remains available. |

### World Chain flags and signer configuration

| Option | Operator action |
| --- | --- |
| `--chain` | Select `worldchain`, `worldchain-sepolia`, `dev` or custom genesis explicitly. Local `--dev` remains available. |
| `--snap.v2` | Remove it from node, stage and P2P commands. Snap/2 requires canonical block access lists. |
| `--builder.signer-config <PATH>` | Use with `--builder.enabled` for remote PBH signing. Configure mTLS and the expected signer address. |
| `--builder.private-key` | Configure an explicit key when running the PBH builder with local signing. The embedded default was removed. |
| `--flashblocks.signer-config <PATH>` | Use with `--flashblocks.enabled` for a remote publisher. Configure mTLS and the expected publisher public key. |
| `--flashblocks.authorizer-signer-config <PATH>` | Configure remote publication grants together with the publisher signer. |
| `--flashblocks.authorizer-vk` | Pin the reviewed grant authorizer public key independently when using remote grant signing. |
| `connection.transport` | Select `binary` per signer role to opt in. Set `json-rpc` to switch back. Transport selection is explicit. |
| `--pbh.verified-blockspace-capacity` | Set 0 explicitly for protected Flashblock publication without a PBH builder. |

[Signer configuration guide](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/signer-integration.md)

### Optional RPC and WebSocket methods

| Flag | Methods | Activation |
| --- | --- | --- |
| `--rpc.flashblock-evidence` | `worldchain_getFlashblockEvidence` | Off by default. Enable Flashblocks on the serving replica. [Evidence guide](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/flashblock-evidence.md) |
| `--rpc.flashblock-receipt-proofs` | `worldchain_getFlashblockReceiptProof`, `worldchain_getFlashblockReceipts` | Off by default. Also enable Flashblock evidence and allow 33 MiB JSON responses on the intended route. |
| `--rpc.unsafe-block-evidence-url <URL>` | `optimism_unsafeBlockEvidenceCapabilities`, `optimism_getUnsafeBlockEvidence` | Off by default. Set `--rpc.unsafe-block-evidence` on the paired op-node. Set `--rpc.max-response-size` to at least 24 MiB and allow that size end to end. Preserve exact-hash routing and replica affinity. [Evidence guide](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/unsafe-block-evidence.md) |
| `--rpc.preconfirmed-logs` | `worldchain_getPreconfirmedLogs` over HTTP or WebSocket, `worldchain_subscribe("preconfirmedLogs")`, `worldchain_subscription` notifications and `worldchain_unsubscribe` over WebSocket | Available in v2.8.3 and still off by default. Enable Flashblocks and qualify WebSocket routing and reconnects. [Preconfirmed logs guide](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/preconfirmed-logs.md) |

Enable `eth` on each intended transport. Check gateway allowlists, response limits and the trusted signing identities before exposing evidence to customers. The Flashblock evidence and proof methods can be discovered with `op_supportedCapabilities`.

## Hardware recommendations

Use these as initial allocations for one execution client and op-node pair. Measure RPC load, data growth and retention in your environment. Budget separately for snapshots and backups.

| Network | Mode | vCPU | RAM | Usable NVMe |
| --- | --- | ---: | ---: | ---: |
| Mainnet | Full | 8 | 64 GiB | 3 TiB |
| Mainnet | Archive | 16 | 128 GiB | 4 TiB |
| Sepolia | Archive | 8 | 64 GiB | 256 GiB |

[Full source comparison from v2.8.3](https://github.com/worldcoin/world-chain/compare/v2.8.3...c4d4f83a0b49087f24cb920b4fdd985f8ea5e3ba)
