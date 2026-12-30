# CLI Reference

> **Auto-generated** — run `cargo xtask docs` to regenerate.

## `world-chain`

The World Chain node binary. All flags below are passed to `world-chain`.

```text
World Chain Node

Usage: world-chain [OPTIONS]

Options:
  -h, --help
          Print help (see a summary with '-h')

Rollup:
      --rollup.sequencer <SEQUENCER>
          Endpoint for the sequencer mempool (can be both HTTP and WS)
          
          [aliases: --rollup.sequencer-http, --rollup.sequencer-ws]

      --rollup.disable-tx-pool-gossip
          Disable transaction pool gossip

      --rollup.compute-pending-block
          By default the pending block equals the latest block to save resources and not leak txs from the tx-pool, this flag enables computing of the pending block from the tx-pool instead.
          
          If `compute_pending_block` is not enabled, the payload builder will use the payload attributes from the latest block. Note that this flag is not yet functional.

      --rollup.block-time <SECONDS>
          Seconds between two L2 blocks, which dates the RPC's pending block
          
          The op-reth binary defaults it to the superchain registry's block time for a registry chain. Without either, the RPC uses the chain's alloy-chains hint, else 2 s.

      --rollup.discovery.v4
          enables discovery v4 if provided

      --rollup.enable-tx-conditional
          Enable transaction conditional support on sequencer

      --rollup.retain-forwarded-txs
          Retain RPC-submitted transactions in the local pool after forwarding them to the sequencer.
          
          This flag only has an effect when `rollup.sequencer` is present.

      --rollup.operator-sdm-opt-in <OPERATOR_SDM_OPT_IN>
          Local operator opt-in for SDM `PostExec` production at process boot. The admin RPC (`admin_setOperatorSdmOptIn`) can still toggle it at runtime. Defaults to disabled
          
          [env: OP_RETH_OPERATOR_SDM_OPT_IN=]
          [default: false]
          [possible values: true, false]

      --rollup.interop-http <INTEROP_HTTP_URL>
          HTTP endpoint(s) for the interop filter, used to validate the interop messages referenced by incoming transactions. Repeat the flag to configure multiple endpoints; each check is fanned out to all of them and combined by quorum agreement (see `--rollup.interop-min-responses`). When none are set and the chain schedules interop, the txpool rejects interop transactions, as a filter that rejects all of them would, so the node neither includes them in blocks nor relays them to peers. Forwarding to `--rollup.sequencer` is unaffected. Set this on block builders and on every node on the ingress path to one

      --rollup.interop-min-responses <INTEROP_MIN_RESPONSES>
          Minimum number of definitive verdicts required to decide an interop check across the configured `--rollup.interop-http` endpoints. A transaction is accepted only when this many endpoints return a definitive verdict and all of them agree it is valid; if they disagree the transaction is rejected.
          
          Defaults to the number of endpoints (unanimity, fail-closed). Note this means any single unreachable or out-of-sync endpoint blocks ALL interop admission until it recovers, so adding endpoints under the default REDUCES availability. Set a majority quorum (e.g. N/2+1) to tolerate a degraded endpoint while still only accepting on unanimous agreement among responders.
          
          Disagreement detection is best-effort: once the quorum is reached the remaining endpoints are not awaited, so a slow dissenter beyond the quorum may go unseen.

      --rollup.interop-safety-level <INTEROP_SAFETY_LEVEL>
          Safety level for interop filter validation
          
          [default: CrossUnsafe]

      --rollup.sequencer-headers <SEQUENCER_HEADERS>
          Optional headers to use when connecting to the sequencer

      --rollup.historicalrpc <HISTORICAL_HTTP_URL>
          RPC endpoint for historical data

      --min-suggested-priority-fee <MIN_SUGGESTED_PRIORITY_FEE>
          Minimum suggested priority fee (tip) in wei, default `1_000_000`
          
          [default: 1000000]

      --rollup.max-uncompressed-block-size <MAX_UNCOMPRESSED_BLOCK_SIZE>
          Maximum cumulative uncompressed (EIP-2718 encoded) block size in bytes.
          
          When set, the payload builder stops including mempool transactions once the block's total uncompressed transaction size would exceed this value. This bounds the size of the `engine_getPayload` response so it stays within the limits assumed by consensus-layer clients (e.g. the common 10 MiB JSON payload cap). Unset means no limit.

      --flashblocks-url <FLASHBLOCKS_URL>
          A URL pointing to a secure websocket subscription that streams out flashblocks.
          
          If given, the flashblocks are received to build pending block. All request with "pending" block tag will use the pending state based on flashblocks.

      --flashblock-consensus
          Enable flashblock consensus client to drive the chain forward
          
          When enabled, the flashblock consensus client will process flashblock sequences and submit them to the engine API to advance the chain. Requires `flashblocks_url` to be set.

      --proofs-history
          If true, initialize external-proofs exex to save and serve trie nodes to provide proofs faster

      --proofs-history.storage-path <PROOFS_HISTORY_STORAGE_PATH>
          Path to the proofs-history storage DB. Defaults to `<reth-data-dir>/historical-proofs` (chain-namespaced via reth's `--datadir`)

      --proofs-history.storage-version <PROOFS_HISTORY_STORAGE_VERSION>
          Deprecated: v2 is the only storage format, so `v2` is a no-op and any other value is rejected.
          
          Kept so that deployments which still pass `--proofs-history.storage-version=v2` keep working.

      --proofs-history.window <PROOFS_HISTORY_WINDOW>
          The window to span blocks for proofs history. Value is the number of blocks. Default is 1 month of blocks based on 2 seconds block time (`30 * 24 * 60 * 60 / 2 = 1_296_000`)
          
          [default: 1296000]

      --proofs-history.verification-interval <PROOFS_HISTORY_VERIFICATION_INTERVAL>
          Verification interval: perform full block execution every N blocks for data integrity. - 0: Disabled (Default) (always use fast path with pre-computed data from notifications) - 1: Always verify (always execute blocks, slowest) - N: Verify every Nth block (e.g., 100 = every 100 blocks)
          
          Periodic verification helps catch data corruption or consensus bugs while maintaining good performance.
          
          CLI: `--proofs-history.verification-interval 100`
          
          [default: 0]

      --proofs-history.prefetch-threads <THREADS>
          Parallel readers that warm the proofs storage's page cache ahead of persistence (0 to 64). `0` (default) disables warming. Warming reads the pages each buffered block and the next prunes will touch, so the single-threaded persistence transaction waits on fewer disk reads
          
          [default: 0]

      --rollup.config <FILE>
          Path to the embedded rollup configuration
          
          [default: world-chain-rollup.json]

      --execution-only
          Run only the execution client with an external rollup node

Priority Blockspace for Humans:
      --pbh.verified-blockspace-capacity <VERIFIED_BLOCKSPACE_CAPACITY>
          Sets the max blockspace reserved for verified transactions. If there are not enough verified transactions to fill the capacity, the remaining blockspace will be filled with unverified transactions. This arg is a percentage of the total blockspace with the default set to 70 (ie 70%)
          
          [default: 70]

      --pbh.entrypoint <ENTRYPOINT>
          Sets the ERC-4337 EntryPoint Proxy contract address This contract is used to validate 4337 PBH bundles
          
          [default: 0x0000000000000000000000000000000000000000]

      --pbh.world-id <WORLD_ID>
          Sets the WorldID contract address. This contract is used to provide the latest merkle root on chain
          
          [default: 0x0000000000000000000000000000000000000000]

      --pbh.signature-aggregator <SIGNATURE_AGGREGATOR>
          Sets the ERC0-7766 Signature Aggregator contract address This contract signifies that a given bundle should receive priority inclusion if it passes validation
          
          [default: 0x0000000000000000000000000000000000000000]

Block Builder:
      --builder.enabled
          

      --builder.private-key <PRIVATE_KEY>
          Private key for the builder used to update PBH nullifiers
          
          [env: BUILDER_PRIVATE_KEY]

      --builder.signer-config <builder.signer-config>
          PBH remote signer JSON configuration, including mTLS and expected address
          
          [env: BUILDER_SIGNER_CONFIG=]

      --builder.block-uncompressed-size-limit <BLOCK_UNCOMPRESSED_SIZE_LIMIT>
          Maximum cumulative uncompressed transaction bytes used for block building. Defaults to 2 MiB if neither size flag is supplied. When both this and `--rollup.max-uncompressed-block-size` are set, the lower limit is used
          
          [env: BUILDER_BLOCK_UNCOMPRESSED_SIZE_LIMIT=]

Flashblocks:
      --flashblocks.enabled
          

      --flashblocks.authorizer-vk <AUTHORIZER_VK>
          Authorizer verifying key used to verify flashblock authenticity
          
          [env: FLASHBLOCKS_AUTHORIZER_VK=]

      --flashblocks.builder-sk <BUILDER_SK>
          Flashblocks signing key used to sign authorized flashblocks payloads
          
          [env: FLASHBLOCKS_BUILDER_SK=]

      --flashblocks.signer-config <flashblocks.signer-config>
          Remote publisher JSON configuration, including mTLS and expected key
          
          [env: FLASHBLOCKS_SIGNER_CONFIG=]

      --flashblocks.authorizer-signer-config <flashblocks.authorizer-signer-config>
          Remote in-process grant signer JSON, with an independently pinned authorizer key
          
          [env: FLASHBLOCKS_AUTHORIZER_SIGNER_CONFIG=]

      --flashblocks.override-authorizer-sk <OVERRIDE_AUTHORIZER_SK>
          Override incoming authorizations from rollup boost
          
          [env: FLASHBLOCKS_OVERRIDE_AUTHORIZER_SK=]

      --flashblocks.force-publish
          Publish flashblocks payloads even when an authorization has not been received from rollup boost.
          
          This should only be used for testing and development purposes.
          
          [env: FLASHBLOCKS_FORCE_PUBLISH=]

      --flashblocks.interval <FLASHBLOCKS_INTERVAL>
          The interval to publish pre-confirmations when building a payload in milliseconds
          
          [env: FLASHBLOCKS_INTERVAL=]
          [default: 200]

      --flashblocks.recommit-interval <RECOMMIT_INTERVAL>
          Interval at which the block builder should re-commit to the transaction pool when building a payload.
          
          In milliseconds.
          
          [env: FLASHBLOCKS_RECOMMIT_INTERVAL=]
          [default: 200]

      --flashblocks.access-list
          Enables flashblocks access list support.
          
          Will create access lists when building flashblocks payloads. and will use access lists for parallel transaction execution when verifying flashblocks payloads.
          
          [env: FLASHBLOCKS_ACCESS_LIST=]

      --flashblocks.store
          Store accepted flashblocks to a separate libmdbx database
          
          [env: FLASHBLOCKS_STORE=]

      --flashblocks.store-path <STORE_PATH>
          Path to the libmdbx database directory used by --flashblocks.store.
          
          Defaults to <datadir>/flashblocks/flashblocks.mdbx.
          
          [env: FLASHBLOCKS_STORE_PATH=]

      --flashblocks.sentry-peers <ENODE>
          Candidate flashblocks sentries and discovery bootnodes.
          
          By default, clients deterministically select `--flashblocks.max-sentry-connections` peers from this pool. The selection is stable for a persisted P2P identity and evenly distributes clients across the pool. Every candidate is retained as a UDP discovery bootnode, including sentries that are not selected for RLPx.
          
          [env: FLASHBLOCKS_SENTRY_PEERS=]

      --flashblocks.max-sentry-connections <MAX_SENTRY_CONNECTIONS>
          Maximum number of candidate flashblocks sentries maintained as trusted RLPx peers.
          
          Set this to at least the sentry pool size for builders that must connect to every sentry.
          
          [env: FLASHBLOCKS_MAX_SENTRY_CONNECTIONS=]
          [default: 1]

      --flashblocks.max-send-peers <MAX_SEND_PEERS>
          Override the flashblocks send-set size
          
          [env: FLASHBLOCKS_MAX_SEND_PEERS=]
          [default: 10]

      --flashblocks.max-receive-peers <MAX_RECEIVE_PEERS>
          Override the number of receive peers maintained for flashblocks fanout
          
          [env: FLASHBLOCKS_MAX_RECEIVE_PEERS=]
          [default: 3]

      --flashblocks.rotation-interval <ROTATION_INTERVAL>
          Override the flashblocks rotation interval in seconds
          
          [env: FLASHBLOCKS_ROTATION_INTERVAL=]
          [default: 30]

      --flashblocks.score-samples <SCORE_SAMPLES>
          Override the number of latency samples retained for receive-peer scoring
          
          [env: FLASHBLOCKS_SCORE_SAMPLES=]
          [default: 1000]

      --flashblocks.force-receive-peers <PEER_ID>
          Peers to always receive flashblocks from regardless of their score.
          
          These peers will be requested as soon as they connect and will never be evicted by rotation. They count toward `max_receive_peers`.
          
          [env: FLASHBLOCKS_FORCE_RECEIVE_PEERS=]

      --witness.collect
          Enable live pre-image witness collection for debug_collectRangeWitness

      --witness.depth <DEPTH>
          Ring-buffer depth: the maximum number of recent block witnesses retained in the in-memory cache served over `debug_collectRangeWitness`
          
          [default: 1024]

      --tx-peers <PEER_ID>
          Comma-separated list of peer IDs to which transactions should be propagated

      --worldchain.disable-bootnodes
          Disable the default World Chain flashblocks sentries

      --rpc.preconfirmed-logs
          Enable the bounded, resumable preconfirmed log RPC feed on eth HTTP and WebSocket transports
          
          [env: WORLD_CHAIN_PRECONFIRMED_LOGS=]

      --rpc.flashblock-evidence
          Retain bounded signed Flashblock evidence and expose its read-only RPC lookup
          
          [env: WORLD_CHAIN_FLASHBLOCK_EVIDENCE=]

      --rpc.flashblock-receipt-proofs
          Expose bounded receipt and transaction proofs for signed, execution-validated Flashblocks
          
          [env: WORLD_CHAIN_FLASHBLOCK_RECEIPT_PROOFS=]

      --rpc.unsafe-block-evidence-url <UNSAFE_BLOCK_EVIDENCE_URL>
          Forward only unsafe-block evidence RPCs to this replica's paired op-node
          
          [env: WORLD_CHAIN_UNSAFE_BLOCK_EVIDENCE_URL=]

```
