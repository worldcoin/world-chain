### Upgrading from v2.9.0-rc.2

**Set `--chain` before restarting.** Use `--chain worldchain` for Mainnet or `--chain worldchain-sepolia` for Sepolia. Remove `--snap.v2`. This release keeps the World Chain fork schedule through Karst. It does not activate Lagoon or interop.

Keep an untouched follower or an offline snapshot of the database, static files, RocksDB, proof history and op-node data. Upgrade one copy with the bundled `op-node v1.20.2-worldchain.6`. Compare safe output roots, head progression, historical proofs, transaction forwarding and WebSocket subscriptions with a trusted follower before routing traffic. Test other op-node builds separately. The earlier upstream op-node v1.20.2 result covered v2.9.0-rc.1 on Sepolia.

**Rollback requires a clean restore.** Redirect traffic to the untouched follower or restore the complete snapshot with the previous binaries. In a synthetic test that bypassed the L1 Portal, v2.9.0-rc.1 reopened both DBv1 and DBv2 but returned `-32603` for `eth_getTransactionByHash` on a deposit with a mint of `2^128 + 10`.

[Upgrade and recovery guide](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/upgrading-v2.12.0.md) · [Earlier changes since v2.8.3](https://github.com/worldcoin/world-chain/releases/tag/v2.9.0-rc.1)

## Changes adopted from upstream

| Area | Operator impact | Upstream |
| --- | --- | --- |
| Execution | Review trace output, loopback HTTP compression and thread settings. | [op-reth v2.12.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.12.0), [Reth v2.8.0](https://github.com/paradigmxyz/reth/releases/tag/v2.8.0) |
| Deposits | Deposit mint values now use 256 bits. Check indexers that decode this field. | [Optimism #24257](https://github.com/ethereum-optimism/optimism/pull/24257) |
| Storage | Includes a storage-v2 full-node restart fix. Keep the existing storage layout. | [op-reth v2.11.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.11.0) |
| Historical proofs | Corrects future unwinds. Rebuild previously damaged proof history in a fresh directory. Verify the retained window and the state root at the requested hash. The 1,024-key limit remains. | [op-reth v2.10.0](https://github.com/ethereum-optimism/optimism/releases/tag/op-reth%2Fv2.10.0) |
| Resource limits | Bounds per-IP discovery counters and applies the existing blocking I/O limit to `eth_createAccessList`. | [Reth #28866](https://github.com/paradigmxyz/reth/pull/28866), [Reth #28755](https://github.com/paradigmxyz/reth/pull/28755), [backports](https://github.com/worldcoin/reth/pull/4) |

### Bundled OP backports

| Component | Version | Operator impact | Upstream |
| --- | --- | --- | --- |
| op-node | `v1.20.2-worldchain.6` | Validates L1 and payload inputs and bounds receipt prefetch. | [Optimism #24215](https://github.com/ethereum-optimism/optimism/pull/24215), [Optimism #24361](https://github.com/ethereum-optimism/optimism/pull/24361), [Optimism #24362](https://github.com/ethereum-optimism/optimism/pull/24362) |
| op-batcher | `v1.18.1-worldchain.5` | Checks L1 headers and bounds nonce retries. | [Optimism #24366](https://github.com/ethereum-optimism/optimism/pull/24366) |
| op-challenger | `v1.12.0-worldchain.5` | Rejects malformed L1 header inputs. | [Optimism #24366](https://github.com/ethereum-optimism/optimism/pull/24366) |
| op-conductor | `v0.9.6-worldchain.4` | Waits for the first health result and selects a transfer target before stopping the sequencer. | [Optimism #24552](https://github.com/ethereum-optimism/optimism/pull/24552), [Optimism #24599](https://github.com/ethereum-optimism/optimism/pull/24599) |
| op-dispute-mon | `v1.6.6-worldchain.4` | Rejects malformed replies. A forecast without safe-head history cannot establish safety. | [Optimism #24311](https://github.com/ethereum-optimism/optimism/pull/24311) |
| Kona Host | `v1.9.0-worldchain.1` | Bounds beacon response time and size. Keep credentials out of beacon URLs. | [Optimism #24253](https://github.com/ethereum-optimism/optimism/pull/24253), [Optimism #24360](https://github.com/ethereum-optimism/optimism/pull/24360), [Optimism #24584](https://github.com/ethereum-optimism/optimism/pull/24584) |

The bundled OP Go services use Go 1.26.12. The affected networking modules use x/net 0.64.0. [Go IDNA advisory](https://pkg.go.dev/vuln/GO-2026-7051) · [Go reverse proxy advisory](https://pkg.go.dev/vuln/GO-2026-7052)

### Upstream flag changes

| Flag | Operator action |
| --- | --- |
| `--ws.origins` | Check browser origins on shared and dedicated listeners. Disallowed or duplicate origins return HTTP 403. |
| `--gpo.ignoreprice` | The default is 2 wei. Set 0 to retain the previous sampling threshold. |
| `--txpool.minimum-priority-fee` | Check legacy and EIP-2930 admission against the configured floor. |
| `--txpool.enforce-tracked-nonce` | Leave disabled where a reorg can lower a sender nonce. |
| `--rollup.block-time` | Set the block interval in seconds on custom chains. Pending execution uses the chain hint or a two-second fallback. |
| `--proofs-history.prefetch-threads` | Optional cache warming. Defaults to 0 and accepts up to 64 threads. |
| `--check-recent-txs-depth` | For op-batcher, use 0 through 128. The default of 0 disables the startup lookup. |

## World Chain changes

| Area | Change |
| --- | --- |
| [Execution client](https://github.com/worldcoin/world-chain/pull/1289) | Integrates the new execution engine with World Chain fork rules, Flashblocks, PBH and evidence RPC. |
| [Publisher handover](https://github.com/worldcoin/world-chain/pull/1288) | Retains signing capacity during handover and rejects stale results. |
| [Remote signing](https://github.com/worldcoin/world-chain/pull/1286) | Targets kms-tee-signer v0.2.1. Mutual TLS 1.3 prefers X25519MLKEM768 and allows classical key exchange. JSON-RPC remains the default. Binary transport is opt-in. |
| [AMD64](https://github.com/worldcoin/world-chain/pull/1285) | Selects the serial Dalek backend on GNU Linux x86-64. |
| [Dispute games](https://github.com/worldcoin/world-chain/pull/1283) | Removes WIP-1006 from the distribution. The withdrawal helper uses OP permissioned games (type 1). Existing contracts and respected game types are unchanged. Keep historical workers until all existing games, withdrawals and bonds settle. |
| [Release verification](https://github.com/worldcoin/world-chain/pull/1278) | Adds an optional ML-DSA-65 signature over `release-checksums.sha512`, which binds `release-manifest.json` and `SHA256SUMS`. OpenPGP verification remains available. |

### [World Chain flag changes](https://github.com/worldcoin/world-chain/pull/1294)

| Flag | Operator action |
| --- | --- |
| `--chain` | Select `worldchain`, `worldchain-sepolia`, `dev` or custom genesis explicitly. Local `--dev` remains available. Other OP presets are unsupported. |
| `--snap.v2` | Remove the flag from node, stage and P2P commands. Flashblock access lists cannot supply the canonical block access lists required by snap/2. |

### RPC compatibility

| Interface | Requirement |
| --- | --- |
| `eth_getProof` | Verify proofs against the requested block hash across head changes. Check both RPC configuration and underlying retention. |
| Proof-history debug methods | Enable the `debug` namespace on the private transport used by witness and proof-monitoring clients. JWT-authenticated `eth_getProof` remains available on the Engine endpoint. |
| `eth_sendRawTransaction` | Confirm sequencer receipt separately. A local pool hash alone does not establish sequencer acceptance or inclusion. |
| [`worldchain_subscribe` with `preconfirmedLogs`](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/preconfirmed-logs.md) | Test WebSocket subscriptions before switching traffic. |
| [`worldchain_getFlashblockEvidence`](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/flashblock-evidence.md) | Optional. Enable Flashblocks and evidence collection on the serving replica. |
| [`optimism_unsafeBlockEvidenceCapabilities` and `optimism_getUnsafeBlockEvidence`](https://github.com/worldcoin/world-chain/blob/v2.12.0-rc.1/docs/unsafe-block-evidence.md) | Optional. Enable the paired op-node API and execution forwarding. Preserve exact hashes, error data and replica affinity. |

## Hardware recommendations

Use the [previous capacity figures](https://github.com/worldcoin/world-chain/releases/tag/v2.9.0-rc.1) as planning estimates. Measure current usage, growth and snapshot space before upgrading.

| Network | Mode | CPU cores | RAM | NVMe |
| --- | --- | ---: | ---: | ---: |
| Mainnet | Full | 8 | 64 GiB | 3 TiB |
| Mainnet | Archive | 16 | 128 GiB | 4 TiB |
| Sepolia | Archive | 8 | 64 GiB | 256 GiB |
