<p align="center">
  <img src="assets/world-chain.png" alt="World Chain">
</p>

<h4 align="center">
    A blockchain designed for humans, built on the <a href="https://stack.optimism.io/">OP Stack</a> and powered by <a href="https://github.com/paradigmxyz/reth"><code>reth</code></a>.
</h4>

<p align="center">
  <a href="https://github.com/worldcoin/world-chain/actions/workflows/rust-ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/worldcoin/world-chain/rust-ci.yml?style=flat&labelColor=1C2C2E&label=ci&color=BEC5C9&logo=GitHub%20Actions&logoColor=BEC5C9" alt="CI"></a>
  <img src="https://img.shields.io/badge/License-MIT-d1d1f6.svg?style=flat&labelColor=1C2C2E&color=BEC5C9&label=license&logoColor=BEC5C9" alt="License">
  <a href="https://world.org"><img src="https://img.shields.io/badge/World-854a15?style=flat&labelColor=1C2C2E&color=BEC5C9&logoColor=BEC5C9" alt="World"></a>
  <a href="https://worldscan.org"><img src="https://img.shields.io/badge/Explorer-854a15?style=flat&labelColor=1C2C2E&color=BEC5C9&logo=ethereum&logoColor=BEC5C9" alt="Explorer"></a>
  <a href="https://deepwiki.com/worldcoin/world-chain"><img src="https://deepwiki.com/badge.svg" alt="Ask DeepWiki"></a>
</p>

<p align="center">
  <a href="#getting-started">Getting started</a> •
  <a href="#run-modes">Run modes</a> •
  <a href="#crates">Crates</a> •
  <a href="#versioning">Versioning</a> •
  <a href="#development">Development</a> •
  <a href="#specs">Specs</a> •
  <a href="#security">Security</a> •
  <a href="#license">License</a>
</p>

## Overview

The `integration` branch runs Kona rollup derivation and Reth execution with `evm2` inside one `world-chain` binary. On a local devnet, the same process can sequence blocks, build signed Flashblocks with block access lists (BAL), and submit batches to L1. In a high-availability fleet, Raft elects one member to do that work and the other members follow the chain. Proposing and challenging remain separate services.

## Getting started

Build from the repository root. The recipe prepares and verifies the pinned Optimism source.

```sh
just build-world-chain-bin
```

Create a matching L2 genesis and `world-chain-rollup.json` in your node's working directory using the [node guide](docs/support/embedded-kona-devnet.md). The `node` command starts a follower by default.

```sh
world_chain_bin="$PWD/target/debug/world-chain"
cd /fixtures
"$world_chain_bin" node --chain l2-genesis.json \
  --datadir follower-data --http --http.addr 127.0.0.1 --http.port 18545
```

## Run modes

| Mode | Where to run it | Configuration |
|---|---|---|
| Embedded follower | Local devnet or World Chain Sepolia | Use `world-chain-rollup.json` in the working directory. Pass `--rollup.config <FILE>` to use a different file. |
| Embedded sequencer | Local devnet | Add `sequencer` to the embedded configuration. Add `batcher` to submit L1 batches from the same process. |
| Embedded HA fleet | Local devnet | Add `ha` to each member's sequencer and batcher configuration. Bootstrap with three voters or add two learners to a running one-voter fleet. |
| Standalone execution | World Chain or a compatible custom chain | Use `--execution-only` for a separate rollup node. |

Embedded mode is experimental. The `evm2` integration has passed a single-node devnet run with signed Flashblocks, calldata batching, restart, and matching finalized output on an independent OP follower. Live fleet expansion with `evm2` and Lagoon activation are still pending qualification. Keep any Lagoon activation timestamp unset in embedded configurations.

See the [embedded node guide](docs/support/embedded-kona-devnet.md), [batcher guide](docs/support/embedded-kona-batcher.md), and [fleet runbook](docs/support/embedded-kona-ha.md).

## Crates

| Crate | Description |
|-------|-------------|
| [`world-chain-builder`](./crates/builder) | World Chain Payload Builder components |
| [`world-chain-chainspec`](./crates/chainspec) | World Chain specification and genesis configuration. |
| [`world-chain-cli`](./crates/cli) | World Chain CLI |
| [`world-chain-devnet`](./crates/devnet) | Local devnet setup and tooling. |
| [`world-chain-evm`](./crates/evm) | World Chain execution adapters for `evm2`, including Flashblock building and BAL capture. |
| [`world-chain-node`](./crates/node) | World Chain node components builder |
| [`world-chain-p2p`](./crates/p2p) | RLPX Satellite Protocol Components |
| [`world-chain-payload`](./crates/payload) | Payload job lifecycle management, and continuous block building |
| [`world-chain-pbh`](./crates/pbh) | Priority Blockspace for Humans — verified human transaction prioritization. |
| [`world-chain-pool`](./crates/pool) | Transaction pool with custom ordering. |
| [`world-chain-primitives`](./crates/primitives) | Project wide primitives |
| [`world-chain-rpc`](./crates/rpc) | World Chain RPC API Extensions |
| [`world-chain-validator`](./crates/validator) | World Chain Flashblocks Execution Engine |

## Versioning

World Chain's major and minor version numbers are aligned with the upstream op-reth release line. For a World Chain `X.Y.Z` release, `X.Y` must match op-reth's `X.Y`. World Chain patch versions are released independently and do not need to match the op-reth patch version.

The [distribution input and asset contract](docs/distribution.md) covers the World Chain, OP-only, and combined release distributions. OP components retain their own upstream-based versions. This integration branch uses the exact source revisions in `Cargo.lock` and [the Optimism preparation script](scripts/embedded-kona/prepare.sh).

See the [v2.12.0 upgrade notes](docs/upgrading-v2.12.0.md) for RPC compatibility, resource defaults and rollout checks.

## Development

After preparing the pinned Optimism source, run the workspace tests.

```sh
just test --profile ci --locked
```

See the [development guide](docs/development.md) for tooling, checks, and local devnets.

## Specs

Protocol specifications and design documents are available in the [Specs](specs/overview.md).

## Security

Security issues should be reported privately via [security@toolsforhumanity.com](mailto:security@toolsforhumanity.com). See [`SECURITY.md`](./SECURITY.md) for details.

## License

This project is licensed under the MIT License. See [`LICENSE`](./LICENSE) for details.
