# Development Guide

## Build and test

Install Git with submodule support, Rust through rustup, and a C/C++ toolchain with Clang and libclang. Workspace tests also use `just`, Cargo Nextest, Protobuf, and Docker for container-backed fixtures.

```sh
just build-world-chain-bin
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
just test --profile ci --locked
```

The build recipe fetches the pinned public Optimism revision, initializes its pinned registry submodule, and applies the checked-in patch on a fresh checkout. The checkout lives under `.embedded-kona/`. Subsequent builds verify the source and patch. The Docker build prepares the same source inside the build context. Before running Cargo directly on a fresh checkout, use `./scripts/embedded-kona/prepare.sh`.

Run `cargo nextest run --locked -p world-chain -E 'test(embedded_)'` for the embedded fleet and batcher checks. The workspace suite includes in-process Engine API coverage and container-backed devnet tests. Fork-backed RPC tests use their built-in skip unless `WORLDCHAIN_PROVIDER` points to a read-only World Chain archive RPC.

See [run modes and configuration](support/embedded-kona-devnet.md) for follower and sequencer setup, and [the fleet runbook](support/embedded-kona-ha.md) for live admission and recovery.

### Protocol and execution tests

| Check | Local command |
| --- | --- |
| Flashblock publication, derived payload retry, and fleet admission models | `just test-quint-models` |
| Serial execution versus parallel BAL validation with fixed and generated Flashblock partitions | `cargo nextest run --locked -p world-chain-tests -E 'test(fuzz::bal)'` |
| Synthetic Flashblock ingress corpus and truncation replay | `cargo nextest run --locked -p world-chain-fuzz` |
| Coverage-guided Flashblock ingress with AddressSanitizer | `just fuzz-flashblock-ingress /tmp/world-chain-fuzz-new 60` |

Use the [pinned Quint toolchain](../specs/models/README.md) for model runs. The BAL property uses 32 generated cases and a fixed seed by default. Set `PROPTEST_CASES` and `PROPTEST_RNG_SEED` to explore more cases or replay a failure.

The ingress runner requires `cargo-fuzz` 0.13.2 on the pinned Rust nightly and a new output directory. It uses synthetic signed frames to exercise lazy parsing and decoding after authentication. The input cap is 64 KiB for this target. The workspace P2P suite separately exercises its network frame bounds. To replay a saved crashing input, pass the file in place of the corpus directory to `cargo fuzz run --features libfuzzer flashblock_ingress`.

After an intentional wire-format change, regenerate the synthetic seed files with `cargo run --locked -p world-chain-fuzz --bin write_flashblock_corpus -- fuzz/seeds/flashblock_ingress`. The workspace tests compare those files with the fixture generator.

The Rust CI workflow checks the fixed models and workspace regressions on PRs. Its scheduled jobs run longer model simulations with a run-specific seed and fuzz ingress for five minutes on the default branch. The fuzz job retains its log and failing input when available. Convert a confirmed finding into a regression at the affected implementation boundary, with a working control for recovery or normal progress.

## Project Structure

```
world-chain/
├── bin/world-chain/                     # Node binary
├── crates/
│   ├── primitives/                   # Core types (flashblock payloads, BAL, P2P auth)
│   ├── cli/                          # CLI args & node configuration
│   ├── pbh/                          # Priority Bundle Handler (nullifiers, proofs)
│   ├── p2p/                          # Flashblocks P2P sub-protocol
│   ├── pool/                         # Transaction pool with PBH ordering
│   ├── rpc/                          # JSON-RPC APIs (ETH, OP, Engine, Sequencer)
│   ├── builder/                      # Block builder, BAL, parallel validation
│   ├── payload/                      # Payload generation & job management
│   ├── node/                         # Node builder components.
│   └── test-utils/                   # Shared test utilities & e2e harness
├── e2e-tests/                       # Integration & property-based tests
├── xtask/                           # Development tooling
├── pkg/contracts/                   # Solidity smart contracts
├── specs/                           # Protocol Specifications
└── scripts/                         # Extra scripts
```

## Execution backend upgrades

The integration branch uses `evm2` for block execution, Flashblock building, and BAL validation. The custom user-operation simulator still uses its RevM inspector. Use the previous execution build as the reference for differential replay. Compare state and receipt roots, deposits, fork transitions, PBH, Flashblock access lists, and execution RPC results before running throughput benchmarks.

The transaction pool accepts up to 32 operations per PBH bundle across all aggregator groups. Submit larger batches as separate bundles. A local builder with zero configured verified blockspace rejects PBH bundles at pool admission.

### Local Builder Playground

Spawn an in-process node swarm — no Docker:

```bash
cargo xtask launch-node --nodes 2 --spam --flashblocks
```

Starts N nodes via P2P, drives block production with `EngineDriver`, optionally runs `TxSpammer`. Prints RPC URLs for `cast` interaction.

See [Preconfirmed log API](preconfirmed-logs.md) for the optional resumable HTTP
and WebSocket log feed, its operating limits, and client recovery requirements.

See [Flashblock signing evidence](flashblock-evidence.md) for optional signed
envelope lookups and independent origin verification.

### Pending state RPCs

With Flashblocks enabled, standard `pending` state reads use the latest executed
Flashblock over its parent state. Calls, gas estimates, access lists, and
`eth_simulateV1` retain one snapshot per request across asynchronous work.
Internal lookups carry the selected block hash; unavailable views fail instead
of switching to newer state. Separate requests can observe different snapshots.
Current Flashblock hashes select the same executed state for calls, estimates,
access lists, simulation and `eth_callMany`. Canonical tags and
`requireCanonical: true` use canonical state, including after internal hash
rewrites. Canonicalization does not turn an in-flight
pending request into a canonical-hash request. Preconfirmation does not establish
finality.

When no Flashblock is available, state and execution RPCs use the existing
OP-Reth fallback. Errors loading a selected Flashblock propagate; a view that no
longer extends the local canonical tip returns a pending-block-not-found error
and can be retried. Pending block, transaction-by-block, and block-receipt reads
apply the same freshness check before using the selected Flashblock. Pending
transaction counts retain Reth's consecutive transaction-pool nonce adjustment
and can exceed the executed Flashblock nonce.

Receipt misses by transaction hash return `null` even while the cached Flashblock
is stale; provider errors still propagate.
Block and block-receipt reads by hash use a Flashblock only while it extends the
canonical tip. Stale views fall back to stored blocks or receipts and return
`null` on a miss.

## Metrics

Custom metrics are exposed via the standard reth metrics endpoint (`/metrics`). Key namespaces:

### Builder (`world-chain-builder`)
- `flashblocks_per_epoch` — Histogram of flashblocks produced per epoch
- `coordinator.*` — Execution coordinator timing and throughput

### Payload (`world-chain-payload`)
- `payload_build_time` — Time to build a payload
- `payload_job.*` — Job lifecycle metrics

### P2P (`world-chain-p2p`)
- `flashblocks_received` — Counter of flashblocks received from peers
- `flashblocks_sent` — Counter of flashblocks propagated
- `peer_latency` — Per-peer latency scoring for receive-peer rotation

### Engine (`world-chain-engine`)
- `validation_time` — Time to validate a flashblock
- `state_root_compute_time` — Parallel state root computation time

## World Chain Snapshots

`reth` snapshots are regularly updated:

```bash
BUCKET="world-chain-snapshots" # use world-chain-testnet-snapshots for sepolia
FILE_NAME="reth_archive.tar.lz4" # reth_full.tar.lz4 is available on mainnet only
OUT_DIR="./"
VID="$(aws s3api head-object --bucket "$BUCKET" --key "$FILE_NAME" --region eu-central-2 --query 'VersionId' --output text)"
aws s3api get-object --bucket "$BUCKET" --key "$FILE_NAME" --version-id "$VID" --region eu-central-2 --no-cli-pager /dev/stdout | lz4 -d | tar -C "$OUT_DIR" -x
```
