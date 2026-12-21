# Embedded Kona node

The experimental embedded mode runs Kona and World Chain execution in one process. It supports a follower on local devnets and World Chain Sepolia. The local devnet sequencer builds blocks in process without Rollup Boost and can submit its own L1 batches. The authenticated Engine API stays in process, and the rollup RPC binds to loopback.

From the repository root, prepare the pinned public Optimism source and apply the checked-in Kona patch before building. The prepared source stays in `.embedded-kona/` and Cargo uses it for the checked-in lockfile. Rerunning the preparation command verifies an existing checkout.

```sh
./scripts/embedded-kona/prepare.sh
cargo build --locked --bin world-chain
```

## Run a follower

Use the rollup configuration and L2 genesis from the same chain. Supply the L1 chain configuration object from the matching L1 genesis. Point the L1 execution and beacon URLs at the same L1 network. The follower verifies L1 RPC data by default. Keep `trust_l1_rpc: true` scoped to disposable fixtures with a trusted L1.

```sh
jq -n --slurpfile rollup /fixtures/l2-rollup.json --slurpfile l1 /fixtures/l1-genesis.json \
  '{rollup: $rollup[0], l1: $l1[0].config, l1_rpc: "http://127.0.0.1:8545",
    l1_beacon: "http://127.0.0.1:5052", rpc_port: 9545, static_peers: []}' \
  > /fixtures/embedded-follower.json

target/debug/world-chain node --chain /fixtures/l2-genesis.json \
  --experimental-kona /fixtures/embedded-follower.json \
  --datadir /fixtures/follower-data --http --http.addr 127.0.0.1 --http.port 18545
```

Set `static_peers` to OP rollup peer multiaddresses to receive unsafe gossip. An empty list supports derivation from L1. Query `optimism_syncStatus` on port 9545 and compare common unsafe, safe and finalized hashes and `optimism_outputAtBlock` against an independent OP follower. The Ethereum RPC runs on a separate listener.

Embedded mode requires transaction forwarding, external unsafe-block evidence forwarding, remote Flashblock signing, PBH, state masking, force publication, interop, and Alt-DA to be disabled. Configure historical proof retention through the execution client when the follower serves historical proofs.

## Run a local sequencer

Add the `sequencer` object below to the embedded follower configuration for the same local devnet. Store the P2P identity key and the unsafe-block signing key in separate fixture-only files, each containing one hex-encoded secp256k1 private key. Keep the P2P identity file and the execution data directory when restarting. The unsafe-block key must match the signer configured in the devnet L1 SystemConfig.

```json
{
  "rpc_port": 9546,
  "sequencer": {
    "p2p_listen": "127.0.0.1:9222",
    "p2p_key_file": "/fixtures/sequencer-peer.key",
    "signer": {
      "type": "local",
      "key_file": "/fixtures/unsafe-block.key"
    }
  }
}
```

```sh
target/debug/world-chain node --chain /fixtures/l2-genesis.json \
  --experimental-kona /fixtures/embedded-sequencer.json \
  --datadir /fixtures/sequencer-data --port 30304 --http --http.addr 127.0.0.1 --http.port 28545
```

The devnet can also use an OP-compatible fixture signer by setting `signer` to `{"type":"remote","endpoint":"http://127.0.0.1:8443"}`. The process checks signer health at startup. Signing is bounded by the configured rollup block interval and signatures are checked against the current L1 signer before entering the gossip queue.

For signed Flashblocks, set the fixture secrets `FLASHBLOCKS_BUILDER_SK` and `FLASHBLOCKS_OVERRIDE_AUTHORIZER_SK` privately and pass `--flashblocks.enabled`. Add `--flashblocks.access-list` to enable BAL. Configure an independent receiver with the authorizer's verifying key and opt in to `--rpc.preconfirmed-logs` and `--rpc.flashblock-evidence` on its intended listeners.

Choose either [the embedded L1 batcher](embedded-kona-batcher.md) or an independent batcher for the devnet. Use a separate follower to verify unsafe gossip and L1 derivation. When switching an existing directory back to standalone execution, stop the embedded process before starting the standalone pair so that one process owns the database and forkchoice. For membership changes and failover, follow the [fleet runbook](embedded-kona-ha.md).
