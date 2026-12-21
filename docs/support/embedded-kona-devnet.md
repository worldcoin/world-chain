# Embedded Kona sequencing on devnet

The experimental embedded mode can run one local sequencer using Kona for the rollup and the World Chain execution client for block construction. The authenticated Engine API is available only in process. Sequencer control RPC binds to loopback. Keep the listener for public Ethereum RPC and the P2P address on the intended devnet interfaces.

From the repository root, prepare the pinned public Optimism source and apply the checked-in Kona patch before building. The prepared source stays in `.embedded-kona/` and Cargo uses it for the checked-in lockfile. Rerunning the preparation command verifies an existing checkout.

```sh
./scripts/embedded-kona/prepare.sh
cargo build --locked --bin world-chain
```

Start with the embedded follower configuration for the same L1 and L2 genesis. Add the `sequencer` object below to select sequencing. Store the P2P identity key and the unsafe-block signing key in separate fixture-only files, each containing one hex-encoded secp256k1 private key. Keep the P2P identity file and the execution data directory when restarting. The unsafe-block key must match the signer configured in the devnet L1 SystemConfig.

```json
{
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
world-chain node --chain /fixtures/l2-genesis.json \
  --experimental-kona /fixtures/embedded-sequencer.json \
  --datadir /fixtures/sequencer-data --http --http.addr 127.0.0.1
```

The devnet can also use an OP-compatible fixture signer by setting `signer` to `{"type":"remote","endpoint":"http://127.0.0.1:8443"}`. The process checks signer health at startup. Signing is bounded by the configured rollup block interval and signatures are checked against the current L1 signer before entering the gossip queue.

For signed Flashblocks, configure an ordinary local builder key and authorizer key with `--flashblocks.enabled`, `--flashblocks.builder-sk`, and `--flashblocks.override-authorizer-sk`. Secret environment variables and a private fixture environment file are preferable to command-line key values. Add `--flashblocks.access-list` to enable BAL. The embedded sequencer grants the exact payload ID for transaction-pool builds through the existing Flashblock Engine method. Configure an independent receiver with the verifying key and opt in to `--rpc.preconfirmed-logs` and `--rpc.flashblock-evidence` on its intended listeners.

Run an L1 batcher independently for the devnet. It can reach the loopback sequencing RPC from the sequencer’s network namespace. Use a separate follower to verify unsafe gossip and L1 derivation. Use fresh data directories for parallel fixtures. When switching an existing directory back to standalone execution, stop the embedded process before starting the standalone pair so that only one process owns the database and forkchoice.
