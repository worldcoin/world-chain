# Embedded World Chain batcher on devnet

The experimental Kona sequencer can submit its own L2 batches to L1. Add a `batcher` object to the same rollup configuration used for [embedded sequencing](embedded-kona-devnet.md).

```json
{
  "batcher": {
    "signer_config": "batcher-signer.json",
    "state_directory": "batcher-state",
    "da": "calldata",
    "max_backlog_blocks": 64,
    "max_fee_gwei": 200
  }
}
```

Use `da: "blob"` for type-3 batch submissions on an L1 that accepts EIP-4844 blobs. The reference follower needs a beacon endpoint that serves the matching blob hashes. Keep each devnet sender and journal separate. The node checks that the signer address agrees with the configured L1 SystemConfig.

Resolve `signer_config` and `state_directory` relative to the embedded configuration file. Use the batcher client identity in the transaction signer configuration and keep TLS keys outside the source tree. Substitute the fixture batch sender for `expectedAddress`. The batcher checks the returned transaction fields and sender before attaching its blob sidecar.

```json
{
  "connection": {
    "endpoint": "https://batcher-signer.example:7444/",
    "transport": "json-rpc",
    "tls": {
      "ca": "/fixtures/tls/ca.pem",
      "certificate": "/fixtures/tls/batcher.pem",
      "privateKey": "/fixtures/tls/batcher.key"
    }
  },
  "expectedAddress": "0x0000000000000000000000000000000000000001"
}
```

```sh
world-chain node --chain /fixtures/l2-genesis.json \
  --rollup.config /fixtures/embedded-sequencer.json \
  --datadir /fixtures/sequencer-data --http --http.addr 127.0.0.1
```

The batcher reads canonical L2 blocks through the in-process Engine transport. It creates zlib channels of consecutive singular batches and sends one versioned frame per L1 transaction. A journal lock gives one process ownership of the configured state directory. Each signed attempt is persisted before broadcast. The batcher bounds receipt acceptance by the L1 head sampled for reconciliation and rechecks the channel's L2 branch before each send or resend. Fee replacements keep the same nonce and frame. If an already signed frame becomes obsolete, the batcher uses a neutral replacement of the same transaction type to resolve the nonce. The journal keeps enough transaction identities to reconcile previously included frames after an L1 reorg and retires channels when their inclusion is finalized and L2 has derived them.

The batcher caps a channel at 32 L2 blocks, 10,000,000 uncompressed bytes, and 96 frames. It retains at most 128 frames across its active and unfinalized channels and allows six signed attempts per nonce. The batcher requests a sequencing pause when an iteration sees the configured unpublished-block threshold. In-flight RPC calls and the current build can take the observed backlog above that threshold. Sequencing resumes below half the threshold. The `worldchain.batcher.unpublished_blocks` gauge and `worldchain.batcher.step_failures` counter accompany logs for backpressure, successful submission, and reorg recovery. If unpublished work has exceeded the sequencing window, reconcile the L2 chain before attempting to submit it again.

### Hand the L1 sender to the standalone Go batcher

1. Stop sequencing on the embedded rollup's loopback admin RPC with `admin_stopSequencer`. Leave the process running to drain the existing backlog. Record the last sealed L2 block and wait for the independent follower to derive it as safe.
2. Stop the World Chain process and keep the batcher journal. Check that the sender's L1 latest and pending nonces agree. Reconcile any pending journal attempts against canonical receipts before starting another sender.
3. Restart World Chain with the same rollup configuration and execution data directory, with the `batcher` object removed. Start the standalone Go batcher with the same sender and verify that the independent follower derives its batches.

To switch back, pause sequencing, drain and stop the Go batcher, and repeat the safe-head and nonce checks. After the Go batcher has published data, use a fresh embedded state directory so the batcher initializes from the current safe head. Keep the previous journal for recovery and evidence. If either sender has a disputed inclusion or an unresolved nonce, resolve it before handing over the sender.
