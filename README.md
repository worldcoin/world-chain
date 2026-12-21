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
  <a href="#crates">Crates</a> •
  <a href="#versioning">Versioning</a> •
  <a href="#run-modes">Run modes</a> •
  <a href="#development">Development</a> •
  <a href="#specs">Specs</a> •
  <a href="#security">Security</a> •
  <a href="#license">License</a>
</p>

## Overview

World Chain is a blockchain designed for humans. It prioritizes scalability and accessibility for real users, providing the rails for a frictionless onchain UX. World Chain is built on the [OP Stack](https://stack.optimism.io/) and powered by [reth](https://github.com/paradigmxyz/reth).

## Crates

| Crate | Description |
|-------|-------------|
| [`world-chain-builder`](./crates/builder) | World Chain Payload Builder components |
| [`world-chain-chainspec`](./crates/chainspec) | World Chain specification and genesis configuration. |
| [`world-chain-cli`](./crates/cli) | World Chain CLI |
| [`world-chain-devnet`](./crates/devnet) | Local devnet setup and tooling. |
| [`world-chain-evm`](./crates/evm) | Custom EVM configuration and execution logic. |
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

The planned World Chain, OP-only and combined distributions for builders and RPC operators follow the [distribution input and asset contract](docs/distribution.md). OP components retain their own upstream-based versions.

See the [v2.12.0 upgrade notes](docs/upgrading-v2.12.0.md) for RPC compatibility, resource defaults and rollout checks.

## Run modes

| Mode | Configuration |
|---|---|
| Standalone execution | Run `world-chain node` with a separate OP rollup node. |
| Embedded follower | Pass `--experimental-kona <FILE>` to derive and execute in one process on a local devnet or World Chain Sepolia. |
| Embedded sequencer | Add a sequencer to the embedded configuration on a local devnet. The same process can submit L1 batches and participate in a Raft fleet that expands from one voter to three. |

See the [embedded node guide](docs/support/embedded-kona-devnet.md), [batcher guide](docs/support/embedded-kona-batcher.md), and [fleet runbook](docs/support/embedded-kona-ha.md).

## Development

Prepare the pinned Optimism source before running Cargo on a fresh checkout.

```sh
./scripts/embedded-kona/prepare.sh
cargo build --locked --bin world-chain
just test --profile ci --locked
```

See the [development guide](docs/development.md) for tooling, checks, and local devnets.

## Specs

Protocol specifications and design documents are available in the [Specs](specs/overview.md).

## Security

Security issues should be reported privately via [security@toolsforhumanity.com](mailto:security@toolsforhumanity.com). See [`SECURITY.md`](./SECURITY.md) for details.

## License

This project is licensed under the MIT License. See [`LICENSE`](./LICENSE) for details.
