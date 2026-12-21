use crate::config::{FlashblocksPayloadBuilderConfig, FlashblocksStoreConfig};
use ::eyre::eyre::{WrapErr, bail};
use alloy_chains::NamedChain;
use alloy_primitives::{Address, address};
use reth_chainspec::{EthChainSpec, EthereumHardfork, ForkCondition};
use reth_network_peers::{PeerId, TrustedPeer};
use reth_node_builder::NodeConfig;
use reth_optimism_node::args::RollupArgs;
use reth_optimism_payload_builder::config::{OpBuilderConfig, OpGasLimitConfig};
use reth_rpc_server_types::{
    DefaultRpcModuleValidator, RethRpcModule, RpcModuleSelection, RpcModuleValidator,
};
use std::{path::PathBuf, str::FromStr, sync::Arc};
use tracing::{debug, info, warn};
use world_chain_chainspec::{
    JOVIAN_UPGRADE_TIMESTAMP_MAINNET, JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA,
    KARST_UPGRADE_TIMESTAMP_MAINNET, KARST_UPGRADE_TIMESTAMP_SEPOLIA, WorldChainHardfork,
    WorldChainSpec, WorldChainSpecExt,
};

pub mod builder;
pub mod p2p;
pub mod pbh;

pub use builder::*;
pub use p2p::*;
pub use pbh::*;

/// Default flashblocks sentries for World Chain Mainnet.
pub const FLASHBLOCKS_MAINNET_SENTRIES: &str = "enode://78ca7daeb63956cbc3985853d5699a6404d976a2612575563f46876968fdca2383a195ee7db40de348757b2256195996933708f351169ca3f3fe93ab2a774608@16.62.98.53:30303,enode://c96dcadf4cdea4c39ec3fd775637d9e67d455b856b1514cfcf55b72f873a34b96d69e47ccea9fc797a446d4e6948aa80f6b9d479a1727ca166758a900b08f422@16.63.14.166:30303,enode://15688a7b281c32a4da633252dcc5019d60f037ee9eb46d05093dd3023bdd688b9b207d10a39e054a5ed87db666b2cb75696f6537de74d1e1f8dcabc53dc8d2ab@16.63.123.160:30303";

/// DiscV5 Bootnodes for World Chain Mainnet.
/// TODO: FIXME:
pub const MAINNET_BOOTNODES: &str = "";

/// DiscV5 Bootnodes for World Chain Sepolia.
pub const SEPOLIA_BOOTNODES: &str = "enode://d356f4ccdb491b4ef7d481d2015332fe8eb63084f38e1fa0c65ef2a400a35c5de1447cfbc502e9232fc30d419d43f270bdbdb854d5d4482ad470fc0dbae900d2@51.96.6.253:0?discport=30301,enode://bfbb7c57e012e42d5322f159a251df9c2c102a0d8cc1d77d1f0ab3b09639d90900717b8ff6a7b46ae26e3781b62a6d69abcdd681f6f8a7534a2bb327c1f56eed@51.34.138.169:0?discport=30301";

/// Default flashblocks sentries for World Chain Sepolia.
pub const FLASHBLOCKS_SEPOLIA_SENTRIES: &str = "enode://08f6bec85b85908cc0bf09fb26fba7e5c53c4e924aae795784aa002a18afd7d1e0be5f9bb8c71fbad9b86c00b27fd45b654e234ef4b7eff2432acd6cddc256d3@51.34.157.154:30303,enode://444a4af7a46f668f8f1abf3863caa72cbe773e6830083a493cc43e9996b4e3017013605bfddb779b2494a3f9cf75961b70ad35a347bc055969a3744e1738de6d@16.18.61.93:30303,enode://ae8e652ad611d0276427ecc751c5effacdb6a9dcf8080b9380f24db7a0770ff657ded924d45805fb3eef21159f7294316b0e6dc51101f92b86c955509a3e8cc0@51.96.83.177:30303";

use crate::config::WorldChainNodeConfig;

#[derive(Debug, clap::Args)]
pub struct WorldChainNodeArgs {
    #[command(flatten)]
    pub execution: WorldChainArgs,
    /// Path to the embedded rollup configuration.
    #[arg(
        long = "rollup.config",
        alias = "experimental-kona",
        default_value = "world-chain-rollup.json",
        value_name = "FILE",
        help_heading = "Rollup"
    )]
    pub rollup_config: PathBuf,
    /// Run only the execution client with an external rollup node.
    #[arg(long, conflicts_with = "rollup_config", help_heading = "Rollup")]
    pub execution_only: bool,
}

#[derive(Debug, Clone, clap::Args)]
pub struct WorldChainArgs {
    /// op rollup args
    #[command(flatten)]
    pub rollup: RollupArgs,

    /// Pbh args
    #[command(flatten)]
    pub pbh: PbhArgs,

    /// Builder args
    #[command(flatten)]
    pub builder: BuilderArgs,

    /// Flashblock args
    #[command(flatten)]
    pub flashblocks: Option<FlashblocksArgs>,

    /// Witness oracle args
    #[command(flatten)]
    pub witness: WitnessArgs,

    /// Comma-separated list of peer IDs to which transactions should be propagated
    #[arg(long = "tx-peers", value_delimiter = ',', value_name = "PEER_ID")]
    pub tx_peers: Option<Vec<PeerId>>,

    /// Disable the default World Chain flashblocks sentries.
    #[arg(
        long = "worldchain.disable-bootnodes",
        value_name = "WORLDCHAIN_DISABLE_BOOTNODES",
        default_value_t = false
    )]
    pub disable_bootnodes: bool,

    /// Enable the bounded, resumable preconfirmed log RPC feed on eth HTTP and WebSocket transports.
    #[arg(
        long = "rpc.preconfirmed-logs",
        env = "WORLD_CHAIN_PRECONFIRMED_LOGS",
        requires = "flashblocks.enabled",
        default_value_t = false
    )]
    pub preconfirmed_logs: bool,

    /// Retain bounded signed Flashblock evidence and expose its read-only RPC lookup.
    #[arg(
        long = "rpc.flashblock-evidence",
        env = "WORLD_CHAIN_FLASHBLOCK_EVIDENCE",
        requires = "flashblocks.enabled",
        default_value_t = false
    )]
    pub flashblock_evidence: bool,

    /// Expose bounded receipt and transaction proofs for signed, execution-validated Flashblocks.
    #[arg(
        long = "rpc.flashblock-receipt-proofs",
        env = "WORLD_CHAIN_FLASHBLOCK_RECEIPT_PROOFS",
        requires = "flashblock_evidence",
        default_value_t = false
    )]
    pub flashblock_receipt_proofs: bool,

    /// Forward only unsafe-block evidence RPCs to this replica's paired op-node.
    #[arg(
        long = "rpc.unsafe-block-evidence-url",
        env = "WORLD_CHAIN_UNSAFE_BLOCK_EVIDENCE_URL"
    )]
    pub unsafe_block_evidence_url: Option<String>,

    /// Whether the `simulate_unsignedUserOp` RPC endpoint should be served on
    /// HTTP. Derived from `--http.api`: enabled when the selection contains
    /// the `simulate` namespace.
    ///
    /// The endpoint performs no application-level authentication. Only include
    /// `simulate` in `--http.api` on nodes that sit behind infrastructure-
    /// level auth (e.g. an internal-only ingress) — never on a publicly
    /// reachable RPC.
    #[clap(skip)]
    pub simulate_enabled: bool,
}

impl WorldChainArgs {
    pub fn into_config(
        mut self,
        config: &mut NodeConfig<WorldChainSpec>,
    ) -> eyre::Result<WorldChainNodeConfig> {
        // Perform arg validation here for things clap can't do.
        let protected = self.builder.signer_config.is_some()
            || self.flashblocks.as_ref().is_some_and(|fb| {
                fb.signer_config.is_some() || fb.authorizer_signer_config.is_some()
            });
        if protected {
            eyre::eyre::ensure!(
                self.builder.private_key.is_none()
                    && (!self.builder.enabled || self.builder.signer_config.is_some()),
                "protected signing requires remote PBH signing when the builder is enabled and excludes local PBH keys"
            );
            eyre::eyre::ensure!(
                self.builder.enabled || self.pbh.verified_blockspace_capacity == 0,
                "protected publication without a PBH signer requires zero verified blockspace capacity"
            );
            if let Some(fb) = &self.flashblocks {
                eyre::eyre::ensure!(
                    fb.authorizer_signer_config.is_none()
                        || (fb.enabled && fb.signer_config.is_some() && fb.authorizer_vk.is_some()),
                    "remote grants require a remote publisher and an explicit authorizer verifying key"
                );
                eyre::eyre::ensure!(
                    fb.builder_sk.is_none()
                        && fb.override_authorizer_sk.is_none()
                        && !fb.force_publish,
                    "protected signing excludes local publisher/authorizer keys and force-publish"
                );
                eyre::eyre::ensure!(
                    fb.signer_config.is_none() || fb.enabled,
                    "remote publication signing requires Flashblocks"
                );
            }
        }
        let pbh_wallet = self.builder.wallet().wrap_err("PBH signer configuration")?;
        let publication_signer = self
            .flashblocks
            .as_ref()
            .and_then(|fb| fb.signer_config.as_ref())
            .map(|path| {
                world_chain_signer::PublicationSigner::new(
                    world_chain_signer::config::Ed25519Config::load(path)?,
                )
            })
            .transpose()
            .wrap_err("Flashblock publisher signer configuration")?;
        let grant_signer = self
            .flashblocks
            .as_ref()
            .and_then(|fb| fb.authorizer_signer_config.as_ref())
            .map(|path| {
                world_chain_signer::GrantSigner::new(
                    world_chain_signer::config::Ed25519Config::load(path)?,
                )
            })
            .transpose()
            .wrap_err("Flashblock grant signer configuration")?;
        if let Some(signer) = &grant_signer {
            eyre::eyre::ensure!(
                self.flashblocks
                    .as_ref()
                    .and_then(|fb| fb.authorizer_vk)
                    .as_ref()
                    == Some(&signer.public_key()),
                "remote grant signer does not match the pinned authorizer verifying key"
            );
        }
        if protected {
            info!(target:"world_chain::signer",pbh_address=?pbh_wallet.as_ref().map(|wallet| wallet.address()),flashblocks_publisher=publication_signer.is_some(),flashblocks_authorizer=grant_signer.is_some(),"protected remote signing configured");
        }
        if self.preconfirmed_logs && self.flashblocks.as_ref().is_none_or(|args| !args.enabled) {
            bail!("--rpc.preconfirmed-logs requires --flashblocks.enabled");
        }
        if self.flashblock_evidence && self.flashblocks.as_ref().is_none_or(|args| !args.enabled) {
            bail!("--rpc.flashblock-evidence requires --flashblocks.enabled");
        }
        if self.flashblock_receipt_proofs && !self.flashblock_evidence {
            bail!("--rpc.flashblock-receipt-proofs requires --rpc.flashblock-evidence");
        }
        if self.unsafe_block_evidence_url.is_some() {
            eyre::eyre::ensure!(
                config.rpc.rpc_max_response_size.get() >= 24,
                "unsafe-block evidence requires --rpc.max-response-size of at least 24 MiB"
            );
        }
        let spec = &config.chain;

        // Require an explicit `Selection` containing `simulate` — `RpcModuleSelection::All`
        // (i.e. `--http.api=all`) returns `true` from `contains` unconditionally, which
        // would silently enable the unauthenticated simulate endpoint for operators who
        // upgrade with that common configuration.
        self.simulate_enabled = matches!(
            config.rpc.http_api.as_ref(),
            Some(RpcModuleSelection::Selection(s))
                if s.contains(&RethRpcModule::Other("simulate".to_string()))
        );

        if let Some(peers) = &self.tx_peers {
            if self.rollup.disable_txpool_gossip {
                warn!(
                    target: "world_chain::network",
                    "--tx-peers is ignored when transaction pool gossip is disabled \
                     (--rollup.disable-tx-pool-gossip). The --tx-peers flag is shadowed and has no effect."
                );
                self.tx_peers = None;
            } else {
                tracing::info!(
                    target: "world_chain::network",
                    "Transaction propagation restricted to {} peer(s)",
                    peers.len()
                );
            }
        }

        match spec.chain().named() {
            Some(NamedChain::World) => {
                if let Some(flashblocks) = &mut self.flashblocks
                    && flashblocks.authorizer_vk.is_none()
                    && flashblocks.override_authorizer_sk.is_none()
                {
                    flashblocks.authorizer_vk = Some(parse_vk(
                        "1361edebf7fd03a72aa23748e17eb5f6901b544cf80d3f410afa5e6e261d7281",
                    )?);
                }

                if let Some(flashblocks) = &mut self.flashblocks
                    && flashblocks.sentry_peers.is_empty()
                    && !self.disable_bootnodes
                {
                    flashblocks.sentry_peers = parse_trusted_peer(FLASHBLOCKS_MAINNET_SENTRIES)?;
                    debug!(
                        target: "world_chain::network",
                        sentries = ?flashblocks.sentry_peers,
                        "Setting default flashblocks sentries"
                    );
                }

                if !self.disable_bootnodes {
                    set_default_bootnodes(config, MAINNET_BOOTNODES)?;
                }

                if self.pbh.entrypoint == Address::default() {
                    self.pbh.entrypoint = address!("0000000000A21818Ee9F93BB4f2AAad305b5397C");
                }
                if self.pbh.world_id == Address::default() {
                    self.pbh.world_id = address!("047eE5313F98E26Cc8177fA38877cB36292D2364");
                }
                if self.pbh.signature_aggregator == Address::default() {
                    self.pbh.signature_aggregator =
                        address!("d21306C75C956142c73c0C3BAb282Be68595081E");
                }

                let chain_spec = Arc::make_mut(&mut config.chain);
                chain_spec.set_fork(
                    WorldChainHardfork::Jovian,
                    ForkCondition::Timestamp(JOVIAN_UPGRADE_TIMESTAMP_MAINNET),
                );
                chain_spec.set_fork(
                    WorldChainHardfork::Karst,
                    ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_MAINNET),
                );
                chain_spec.set_fork(
                    EthereumHardfork::Osaka,
                    ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_MAINNET),
                );
                info!(
                    target: "reth::cli",
                    timestamp = JOVIAN_UPGRADE_TIMESTAMP_MAINNET,
                    "Overriding Jovian activation timestamp for World mainnet"
                );
                info!(
                    target: "reth::cli",
                    timestamp = KARST_UPGRADE_TIMESTAMP_MAINNET,
                    "Overriding Karst activation timestamp for World mainnet"
                );
            }
            Some(NamedChain::WorldSepolia) => {
                if let Some(flashblocks) = &mut self.flashblocks
                    && flashblocks.authorizer_vk.is_none()
                    && flashblocks.override_authorizer_sk.is_none()
                {
                    flashblocks.authorizer_vk = Some(parse_vk(
                        "3b24dba9803930d6b31c85d9809e03f565b05eba0dd59cfd248e4cc95ebd3492",
                    )?);
                }

                if let Some(flashblocks) = &mut self.flashblocks
                    && flashblocks.sentry_peers.is_empty()
                    && !self.disable_bootnodes
                {
                    flashblocks.sentry_peers = parse_trusted_peer(FLASHBLOCKS_SEPOLIA_SENTRIES)?;
                    debug!(
                        target: "world_chain::network",
                        sentries = ?flashblocks.sentry_peers,
                        "Setting default flashblocks sentry pool"
                    );
                }

                if !self.disable_bootnodes {
                    set_default_bootnodes(config, SEPOLIA_BOOTNODES)?;
                }

                if self.pbh.entrypoint == Address::default() {
                    self.pbh.entrypoint = address!("0x0000000000A21818Ee9F93BB4f2AAad305b5397C");
                }
                if self.pbh.world_id == Address::default() {
                    self.pbh.world_id = address!("0xE177F37AF0A862A02edFEa4F59C02668E9d0aAA4");
                }
                if self.pbh.signature_aggregator == Address::default() {
                    self.pbh.signature_aggregator =
                        address!("0x8af27Ee9AF538C48C7D2a2c8BD6a40eF830e2489");
                }

                let chain_spec = Arc::make_mut(&mut config.chain);
                chain_spec.set_fork(
                    WorldChainHardfork::Jovian,
                    ForkCondition::Timestamp(JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA),
                );
                chain_spec.set_fork(
                    WorldChainHardfork::Karst,
                    ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_SEPOLIA),
                );
                chain_spec.set_fork(
                    EthereumHardfork::Osaka,
                    ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_SEPOLIA),
                );
                info!(
                    target: "reth::cli",
                    timestamp = JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA,
                    "Overriding Jovian activation timestamp for World Sepolia"
                );
                info!(
                    target: "reth::cli",
                    timestamp = KARST_UPGRADE_TIMESTAMP_SEPOLIA,
                    "Overriding Karst activation timestamp for World Sepolia"
                );
            }
            _ => {
                if let Some(flashblocks) = &mut self.flashblocks
                    && flashblocks.authorizer_vk.is_none()
                    && flashblocks.override_authorizer_sk.is_none()
                {
                    bail!(
                        "--flashblocks.authorizer_vk or --flashblocks.override_authorizer_sk must be set for non world/sepolia chains"
                    );
                }
                if self.pbh.entrypoint == Address::default() {
                    warn!("missing `--builder.pbh_entrypoint`, using default")
                }
                if self.pbh.world_id == Address::default() {
                    warn!("missing `--builder.world_id`, using default")
                }
                if self.pbh.signature_aggregator == Address::default() {
                    warn!("missing `--builder.signature_aggregator`, using default")
                }
            }
        }

        let bal_enabled = self.flashblocks.as_ref().is_some_and(|fb| fb.access_list);

        info!(
            target: "reth::cli",
            "Flashblocks BAL validation is {}",
            if bal_enabled { "enabled" } else { "disabled" }
        );

        let mut inner_builder_config = OpBuilderConfig::default();
        if let Some(gas_limit) = config.builder.gas_limit {
            // Despite the type name, op-reth uses this as the payload builder's block gas limit
            // cap, not a per-transaction limit.
            inner_builder_config.gas_limit_config = OpGasLimitConfig::new(gas_limit);
        }

        let flashblocks_store = self
            .flashblocks
            .as_ref()
            .filter(|flashblocks| flashblocks.store)
            .map(|flashblocks| {
                let path = flashblocks.store_path.clone().unwrap_or_else(|| {
                    config
                        .datadir()
                        .data_dir()
                        .join("flashblocks")
                        .join("flashblocks.mdbx")
                });

                FlashblocksStoreConfig { path }
            });

        Ok(WorldChainNodeConfig {
            pbh_wallet,
            publication_signer,
            grant_signer,
            args: self,
            builder_config: FlashblocksPayloadBuilderConfig {
                inner: inner_builder_config,
                bal_enabled,
            },
            flashblocks_store,
        })
    }
}

/// Sets the corresponding chain's default DiscV5 bootnodes.
fn set_default_bootnodes(
    config: &mut NodeConfig<WorldChainSpec>,
    bootnodes: &str,
) -> eyre::Result<()> {
    if bootnodes.is_empty() {
        warn!(
            target: "world_chain::network",
            chain = %config.chain.chain(),
            "No default DiscV5 bootnodes for this chain, falling back to the chain spec bootnodes"
        );
        return Ok(());
    }

    let bootnodes = bootnodes
        .split(',')
        .map(|enode| {
            enode.parse::<TrustedPeer>().map_err(|err| {
                eyre::Report::msg(format!("invalid default bootnode '{enode}': {err}"))
            })
        })
        .collect::<eyre::Result<Vec<_>>>()?;

    debug!(
        target: "world_chain::network",
        bootnodes = ?bootnodes,
        "Setting default DiscV5 bootnodes"
    );

    if let Some(existing) = &mut config.network.bootnodes {
        existing.extend(bootnodes);
    } else {
        config.network.bootnodes = Some(bootnodes);
    }

    Ok(())
}

/// Custom RPC module validator for World Chain.
#[derive(Debug, Clone, Copy)]
pub struct WorldChainRpcModuleValidator;

/// World Chain custom RPC namespaces accepted by the validator. All entries
/// here are HTTP-only — they're rejected in `--ws.api`.
const WORLD_CHAIN_CUSTOM_MODULES: &[&str] = &["simulate"];

impl RpcModuleValidator for WorldChainRpcModuleValidator {
    fn parse_selection(s: &str) -> Result<RpcModuleSelection, String> {
        // Defer to reth's default validator first — it accepts every standard
        // module and rejects anything else. If it succeeds, no `Other` was
        // present and there is nothing for us to whitelist.
        if let Ok(selection) = DefaultRpcModuleValidator::parse_selection(s) {
            return Ok(selection);
        }
        // Default rejected: re-parse and let through only `Other` entries that
        // match a World Chain custom namespace. Anything else stays an error.
        let selection = RpcModuleSelection::from_str(s)
            .map_err(|e| format!("Failed to parse RPC modules: {e}"))?;
        if let RpcModuleSelection::Selection(modules) = &selection {
            for module in modules {
                if let RethRpcModule::Other(name) = module
                    && !WORLD_CHAIN_CUSTOM_MODULES.contains(&name.as_str())
                {
                    return Err(format!("Unknown RPC module: '{name}'"));
                }
            }
        }
        Ok(selection)
    }

    fn validate_selection(modules: &RpcModuleSelection, arg_name: &str) -> Result<(), String> {
        let RpcModuleSelection::Selection(set) = modules else {
            // `All` / `Standard` never include custom modules.
            return Ok(());
        };
        for module in set {
            let RethRpcModule::Other(name) = module else {
                continue;
            };
            if !WORLD_CHAIN_CUSTOM_MODULES.contains(&name.as_str()) {
                return Err(format!(
                    "Invalid RPC module '{name}' in {arg_name}: Unknown RPC module: '{name}'"
                ));
            }
            // All custom modules are HTTP-only.
            if arg_name != "http.api" {
                return Err(format!(
                    "RPC module '{name}' is only supported in --http.api, not --{arg_name}"
                ));
            }
        }
        Ok(())
    }
}

/// Arguments controlling the live pre-image witness oracle.
#[derive(Debug, Clone, clap::Args)]
pub struct WitnessArgs {
    /// Enable live pre-image witness collection for debug_collectRangeWitness.
    #[arg(long = "witness.collect", default_value_t = false)]
    pub collect: bool,
    /// Ring-buffer depth: the maximum number of recent block witnesses retained in the in-memory
    /// cache served over `debug_collectRangeWitness`.
    #[arg(long = "witness.depth", default_value_t = Self::DEFAULT_DEPTH)]
    pub depth: usize,
}

impl WitnessArgs {
    /// Default ring-buffer depth, matching the witness cache's
    /// compile-time default capacity.
    const DEFAULT_DEPTH: usize = 1024;
}

impl Default for WitnessArgs {
    fn default() -> Self {
        Self {
            collect: false,
            depth: Self::DEFAULT_DEPTH,
        }
    }
}

#[cfg(test)]
#[allow(
    dead_code,
    reason = "shared conformance harness includes other signer operations"
)]
#[path = "../../signer/tests/common/runtime.rs"]
mod signer_runtime;

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_genesis::Genesis;
    use clap::Parser;
    use reth_node_builder::NodeConfig;
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires the reviewed disposable mTLS signer harness"]
    async fn protected_startup_loads_both_role_configs_without_local_keys() {
        let harness = signer_runtime::Harness::start().await;
        let files = tempfile::tempdir().expect("signer configuration directory");
        let connection = |c: world_chain_signer::config::ConnectionConfig| {
            serde_json::json!({
                "endpoint": c.endpoint,
                "transport": c.transport,
                "tls": {
                    "ca": c.tls.ca,
                    "certificate": c.tls.certificate,
                    "privateKey": c.tls.private_key
                }
            })
        };
        let pbh = harness.pbh("pbh");
        let publisher = harness.ed25519(false, "publisher");
        let grant = harness.ed25519(true, "authorizer");
        let pbh_path = files.path().join("pbh.json");
        let publisher_path = files.path().join("publisher.json");
        let grant_path = files.path().join("grant.json");
        let pbh_json = serde_json::json!({
            "connection": connection(pbh.connection),
            "expectedAddress": pbh.expected_address
        });
        let publisher_json = serde_json::json!({
            "connection": connection(publisher.connection),
            "keyId": publisher.key_id,
            "expectedPublicKey": publisher.expected_public_key
        });
        std::fs::write(&pbh_path, serde_json::to_vec(&pbh_json).expect("PBH JSON"))
            .expect("write PBH configuration");
        std::fs::write(
            &publisher_path,
            serde_json::to_vec(&publisher_json).expect("publisher JSON"),
        )
        .expect("write publisher configuration");
        std::fs::write(
            &grant_path,
            serde_json::to_vec(&serde_json::json!({
                "connection": connection(grant.connection),
                "keyId": grant.key_id,
                "expectedPublicKey": grant.expected_public_key
            }))
            .expect("grant JSON"),
        )
        .expect("write grant configuration");
        let authorizer = hex::encode(
            ed25519_dalek::SigningKey::from_bytes(&[7; 32])
                .verifying_key()
                .to_bytes(),
        );
        let parsed = CommandParserWithRpc::try_parse_from([
            "bin",
            "--builder.enabled",
            "--builder.signer-config",
            pbh_path.to_str().expect("test path"),
            "--flashblocks.enabled",
            "--flashblocks.signer-config",
            publisher_path.to_str().expect("test path"),
            "--flashblocks.authorizer-vk",
            &authorizer,
        ])
        .expect("protected CLI");
        let config = into_world_config(parsed);
        assert!(config.pbh_wallet.as_ref().expect("PBH signer").is_remote());
        assert!(config.args.builder.private_key.is_none());
        let flashblocks = config.args.flashblocks.as_ref().expect("Flashblocks");
        assert!(
            flashblocks.builder_sk.is_none()
                && flashblocks.override_authorizer_sk.is_none()
                && !flashblocks.force_publish
        );
        config
            .publication_signer
            .as_ref()
            .expect("remote publisher")
            .health(signer_runtime::deadline())
            .await
            .expect("authenticated protocol endpoint");
        let publication_only = into_world_config(
            CommandParserWithRpc::try_parse_from([
                "bin",
                "--flashblocks.enabled",
                "--flashblocks.signer-config",
                publisher_path.to_str().expect("test path"),
                "--flashblocks.authorizer-signer-config",
                grant_path.to_str().expect("test path"),
                "--flashblocks.authorizer-vk",
                &authorizer,
                "--pbh.verified-blockspace-capacity",
                "0",
            ])
            .expect("publication-only CLI"),
        );
        assert!(!publication_only.args.builder.enabled);
        assert!(publication_only.pbh_wallet.is_none());
        assert!(publication_only.args.builder.private_key.is_none());
        assert_eq!(publication_only.args.pbh.verified_blockspace_capacity, 0);
        publication_only
            .publication_signer
            .as_ref()
            .expect("publication-only remote publisher")
            .health(signer_runtime::deadline())
            .await
            .expect("authenticated publication-only endpoint");
        publication_only
            .grant_signer
            .as_ref()
            .expect("remote grant signer")
            .health(signer_runtime::deadline())
            .await
            .expect("authenticated grant endpoint");
        let mut mismatched = publication_only.args.clone();
        mismatched
            .flashblocks
            .as_mut()
            .expect("Flashblocks")
            .authorizer_vk = Some(ed25519_dalek::SigningKey::from_bytes(&[8; 32]).verifying_key());
        let mut node = NodeConfig::new(Arc::new(WorldChainSpec::from_world_genesis(
            Genesis::default(),
        )));
        assert!(
            mismatched
                .into_config(&mut node)
                .expect_err("mismatched authorizer pin")
                .to_string()
                .contains("does not match the pinned authorizer")
        );
        std::fs::remove_file(pbh_path).expect("remove caller configuration");
        assert!(
            config.args.builder.wallet().is_err(),
            "missing remote configuration cannot select a local/default wallet"
        );
    }

    #[derive(Debug, Parser)]
    struct CommandParser {
        #[command(flatten)]
        world: WorldChainArgs,
    }

    #[derive(Debug, Parser)]
    struct CommandParserWithPayloadBuilder {
        #[command(flatten)]
        builder: reth_node_core::args::PayloadBuilderArgs,
        #[command(flatten)]
        world: WorldChainArgs,
    }

    #[derive(Debug, Parser)]
    struct CommandParserWithRpc {
        #[command(flatten)]
        rpc: reth_node_core::args::RpcServerArgs,
        #[command(flatten)]
        world: WorldChainArgs,
    }

    fn into_world_config(parsed: CommandParserWithRpc) -> WorldChainNodeConfig {
        let spec = WorldChainSpec::from_world_genesis(Genesis::default());
        let mut node_config = NodeConfig::new(Arc::new(spec));
        node_config.rpc = parsed.rpc;
        parsed.world.into_config(&mut node_config).unwrap()
    }

    #[test]
    fn protected_signing_excludes_local_sources_and_never_uses_the_legacy_default() {
        let test_private_key = "0000000000000000000000000000000000000000000000000000000000000001";
        assert!(
            CommandParser::try_parse_from([
                "bin",
                "--builder.enabled",
                "--builder.signer-config",
                "missing.json",
                "--builder.private-key",
                test_private_key
            ])
            .is_err()
        );
        for extras in [
            vec![
                "--flashblocks.enabled",
                "--flashblocks.builder-sk",
                test_private_key,
            ],
            vec![
                "--flashblocks.enabled",
                "--flashblocks.override-authorizer-sk",
                test_private_key,
                "--flashblocks.builder-sk",
                test_private_key,
                "--flashblocks.force-publish",
            ],
        ] {
            let mut argv = vec![
                "bin",
                "--builder.enabled",
                "--builder.signer-config",
                "missing.json",
            ];
            argv.extend(extras);
            let parsed =
                CommandParser::try_parse_from(argv).expect("structurally valid mixed flags");
            let mut node = NodeConfig::new(Arc::new(WorldChainSpec::from_world_genesis(
                Genesis::default(),
            )));
            let error = parsed
                .world
                .into_config(&mut node)
                .expect_err("protected startup rejects local flashblock keys");
            assert!(error.to_string().contains("protected signing excludes"));
        }
        let remote = CommandParser::parse_from([
            "bin",
            "--builder.enabled",
            "--builder.signer-config",
            "missing.json",
        ]);
        assert!(remote.world.builder.private_key.is_none());
        assert!(remote.world.builder.wallet().is_err());
    }

    #[test]
    fn remote_grants_require_a_remote_publisher_and_explicit_authorizer_pin() {
        let public_key = "0000000000000000000000000000000000000000000000000000000000000000";
        for extra in [
            vec![],
            vec!["--flashblocks.signer-config", "publisher.json"],
            vec!["--flashblocks.authorizer-vk", public_key],
        ] {
            let mut argv = vec![
                "bin",
                "--flashblocks.enabled",
                "--flashblocks.authorizer-signer-config",
                "grant.json",
            ];
            argv.extend(extra);
            assert!(CommandParser::try_parse_from(argv).is_err());
        }
    }

    #[test]
    fn protected_publication_requires_zero_pbh_capacity_or_a_remote_pbh_builder() {
        for capacity in [None, Some("1"), Some("70"), Some("100")] {
            let mut argv = vec![
                "bin",
                "--flashblocks.enabled",
                "--flashblocks.signer-config",
                "missing.json",
            ];
            if let Some(capacity) = capacity {
                argv.extend(["--pbh.verified-blockspace-capacity", capacity]);
            }
            let parsed = CommandParser::try_parse_from(argv).expect("publication CLI");
            let mut node = NodeConfig::new(Arc::new(WorldChainSpec::from_world_genesis(
                Genesis::default(),
            )));
            let error = parsed
                .world
                .into_config(&mut node)
                .expect_err("publication-only startup must explicitly disable PBH");
            assert!(
                error
                    .to_string()
                    .contains("zero verified blockspace capacity")
            );
        }
        let parsed = CommandParser::try_parse_from([
            "bin",
            "--flashblocks.enabled",
            "--flashblocks.signer-config",
            "missing.json",
            "--pbh.verified-blockspace-capacity",
            "0",
            "--builder.enabled",
            "--builder.private-key",
            "0000000000000000000000000000000000000000000000000000000000000001",
        ])
        .expect("mixed PBH/publication CLI");
        let mut node = NodeConfig::new(Arc::new(WorldChainSpec::from_world_genesis(
            Genesis::default(),
        )));
        let error = parsed
            .world
            .into_config(&mut node)
            .expect_err("zero capacity cannot authorize a local PBH key");
        assert!(error.to_string().contains("excludes local PBH keys"));
    }

    #[test]
    fn non_builder_startup_has_no_pbh_signer() {
        let authorizer = hex::encode(
            ed25519_dalek::SigningKey::from_bytes(&[7; 32])
                .verifying_key()
                .to_bytes(),
        );
        for argv in [
            vec!["bin"],
            vec![
                "bin",
                "--flashblocks.enabled",
                "--flashblocks.authorizer-vk",
                &authorizer,
            ],
        ] {
            let config = into_world_config(CommandParserWithRpc::parse_from(argv));
            assert!(!config.args.builder.enabled);
            assert!(config.args.builder.private_key.is_none());
            assert!(config.pbh_wallet.is_none());
            assert!(config.publication_signer.is_none());
        }
    }

    #[test]
    fn flashblocks_both() {
        CommandParser::try_parse_from([
            "bin",
            "--flashblocks.enabled",
            "--flashblocks.override_authorizer",
            "--flashblocks.authorizer_vk",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ])
        .unwrap_err();
    }

    #[test]
    fn builder() {
        let args = CommandParser::parse_from([
            "bin",
            "--builder.enabled",
            "--builder.private_key",
            "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        ])
        .world;

        assert!(args.flashblocks.is_none());
    }

    #[test]
    fn builder_missing_pk() {
        CommandParser::try_parse_from(["bin", "--builder.enabled"]).unwrap_err();
    }

    #[test]
    fn missing_builder_enabled() {
        CommandParser::try_parse_from([
            "bin",
            "--builder.private_key",
            "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        ])
        .unwrap_err();
    }

    #[test]
    fn into_config_preserves_builder_gaslimit_override() {
        let args = CommandParserWithPayloadBuilder::parse_from([
            "bin",
            "--builder.gaslimit",
            "25000000",
            "--builder.enabled",
            "--builder.private_key",
            "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        ]);

        assert_eq!(args.builder.gas_limit, Some(25_000_000));

        let spec = WorldChainSpec::from_world_genesis(Genesis::default());
        let mut node_config = NodeConfig::new(Arc::new(spec));

        node_config.builder = args.builder;

        let world_config = args.world.into_config(&mut node_config).unwrap();

        assert_eq!(
            world_config
                .builder_config
                .inner
                .gas_limit_config
                .gas_limit(),
            Some(25_000_000)
        );
    }

    #[test]
    fn none() {
        let args = CommandParser::parse_from(["bin"]).world;
        assert!(args.flashblocks.is_none());
    }

    #[test]
    fn witness_args_default_off() {
        let args = CommandParser::parse_from(["bin"]).world;
        assert!(!args.witness.collect);
        assert_eq!(args.witness.depth, 1024);
    }

    #[test]
    fn witness_args_parsed() {
        let args =
            CommandParser::parse_from(["bin", "--witness.collect", "--witness.depth", "32"]).world;
        assert!(args.witness.collect);
        assert_eq!(args.witness.depth, 32);
    }

    #[test]
    fn proofs_history_args_parsed() {
        let args = CommandParser::parse_from([
            "bin",
            "--proofs-history",
            "--proofs-history.storage-version",
            "v2",
            "--proofs-history.window",
            "302400",
            "--proofs-history.prefetch-threads",
            "4",
        ])
        .world;

        assert!(args.rollup.proofs_history);
        assert_eq!(
            args.rollup.history.storage_version,
            Some(reth_optimism_node::args::ProofsStorageVersion::V2)
        );
        assert_eq!(args.rollup.proofs_history_window.window, 302_400);
        assert_eq!(args.rollup.proofs_history_prefetch_threads, 4);
        assert!(
            CommandParser::try_parse_from(["bin", "--proofs-history.storage-version", "v1",])
                .is_err()
        );
    }

    #[test]
    fn flashblocks_enabled_should_materialize_flashblocks_args() {
        let args = CommandParser::parse_from(["bin", "--flashblocks.enabled"]).world;
        assert!(
            args.flashblocks.is_some(),
            "expected --flashblocks.enabled to populate WorldChainArgs.flashblocks"
        );
        assert!(
            args.flashblocks.expect("just asserted").enabled,
            "expected parsed flashblocks args to have enabled=true"
        );
    }

    #[test]
    fn flashblocks_uses_default_mainnet_sentry_limit() {
        let args = CommandParser::parse_from(["bin", "--flashblocks.enabled"]).world;
        let mut node_config = NodeConfig::new(WorldChainSpec::mainnet());

        let config = args.into_config(&mut node_config).unwrap();
        let flashblocks = config.args.flashblocks.expect("flashblocks enabled");

        assert_eq!(
            flashblocks.max_sentry_connections,
            DEFAULT_MAX_SENTRY_CONNECTIONS
        );
        assert_eq!(flashblocks.sentry_peers.len(), 3);
        assert!(
            node_config.network.bootnodes.is_none(),
            "preserve the chain-specific bootnode fallback until network configuration is resolved"
        );
        assert!(
            node_config.network.trusted_peers.is_empty(),
            "sentry selection must happen after the local PeerId is known"
        );
    }

    #[test]
    fn sepolia_seeds_default_discovery_bootnodes() {
        let args = CommandParser::parse_from(["bin"]).world;
        let mut node_config = NodeConfig::new(WorldChainSpec::sepolia());

        args.into_config(&mut node_config).unwrap();

        let bootnodes = node_config.network.bootnodes.expect("sepolia bootnodes");
        assert_eq!(
            bootnodes,
            parse_trusted_peer(SEPOLIA_BOOTNODES).unwrap(),
            "every default sepolia bootnode must reach the discovery bootstrap list"
        );
    }

    #[test]
    fn disable_bootnodes_skips_default_discovery_bootnodes() {
        let args = CommandParser::parse_from(["bin", "--worldchain.disable-bootnodes"]).world;
        let mut node_config = NodeConfig::new(WorldChainSpec::sepolia());

        args.into_config(&mut node_config).unwrap();

        assert!(node_config.network.bootnodes.is_none());
    }

    #[test]
    fn flashblocks_store_config_defaults_under_datadir() {
        let args = CommandParser::parse_from([
            "bin",
            "--flashblocks.enabled",
            "--flashblocks.store",
            "--flashblocks.authorizer-vk",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ])
        .world;

        let spec = WorldChainSpec::from_world_genesis(Genesis::default());
        let mut node_config = NodeConfig::new(Arc::new(spec));
        let expected_path = node_config
            .datadir()
            .data_dir()
            .join("flashblocks")
            .join("flashblocks.mdbx");

        let config = args.into_config(&mut node_config).unwrap();
        let store = config
            .flashblocks_store
            .expect("store config should be populated");

        assert_eq!(store.path, expected_path);
    }

    #[test]
    fn test_tx_peers_basic() {
        let peer1 = "6f8a80d14311c39f35f516fa664deaaaa13e85b2f7493f37f6144d86991ec012937307647bd3b9a82abe2974e1407241d54947bbb39763a4cac9f77166ad92a0";
        let peer2 = "d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6db18b2a4b46dcd226f73d917f6652a2b0a96b4f78a";

        let args =
            CommandParser::parse_from(["bin", "--tx-peers", &format!("{},{}", peer1, peer2)]).world;

        assert!(args.tx_peers.is_some());
        assert_eq!(args.tx_peers.as_ref().unwrap().len(), 2);

        let args = CommandParser::parse_from(["bin"]).world;
        assert!(args.tx_peers.is_none());
    }

    #[test]
    fn test_tx_peers_shadowing_by_disable_gossip() {
        let peer_id = "6f8a80d14311c39f35f516fa664deaaaa13e85b2f7493f37f6144d86991ec012937307647bd3b9a82abe2974e1407241d54947bbb39763a4cac9f77166ad92a0";

        let rollup_args = RollupArgs {
            disable_txpool_gossip: true,
            ..Default::default()
        };

        let args = WorldChainArgs {
            rollup: rollup_args,
            pbh: PbhArgs {
                verified_blockspace_capacity: 70,
                entrypoint: Default::default(),
                world_id: Default::default(),
                signature_aggregator: Default::default(),
            },
            builder: BuilderArgs {
                signer_config: None,
                enabled: false,
                private_key: Some(
                    "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
                        .parse()
                        .unwrap(),
                ),
                block_uncompressed_size_limit: None,
            },
            flashblocks: None,
            witness: WitnessArgs::default(),
            tx_peers: Some(vec![peer_id.parse().unwrap()]),
            disable_bootnodes: true,
            simulate_enabled: false,
            preconfirmed_logs: false,
            flashblock_evidence: false,
            flashblock_receipt_proofs: false,
            unsafe_block_evidence_url: None,
        };

        let spec = WorldChainSpec::from_world_genesis(Genesis::default());
        let mut node_config = NodeConfig::new(Arc::new(spec));
        let config = args.into_config(&mut node_config).unwrap();

        // tx_peers should be set to None due to shadowing
        assert!(config.args.tx_peers.is_none());
    }

    #[test]
    fn http_api_simulate_only_enables_simulate() {
        let parsed = CommandParserWithRpc::parse_from(["bin", "--http.api", "simulate"]);
        let cfg = into_world_config(parsed);
        assert!(cfg.args.simulate_enabled);
    }

    #[test]
    fn preconfirmed_logs_are_default_off_and_require_flashblocks() {
        assert!(!CommandParser::parse_from(["bin"]).world.preconfirmed_logs);
        assert!(CommandParser::try_parse_from(["bin", "--rpc.preconfirmed-logs"]).is_err());
        let parsed =
            CommandParser::parse_from(["bin", "--flashblocks.enabled", "--rpc.preconfirmed-logs"]);
        assert!(parsed.world.preconfirmed_logs);
        let mut args = parsed.world;
        args.flashblocks.as_mut().unwrap().enabled = false;
        let spec = WorldChainSpec::from_world_genesis(Genesis::default());
        let mut config = NodeConfig::new(Arc::new(spec));
        assert!(args.into_config(&mut config).is_err());
    }

    #[test]
    fn evidence_is_default_off_and_requires_flashblocks() {
        assert!(!CommandParser::parse_from(["bin"]).world.flashblock_evidence);
        assert!(CommandParser::try_parse_from(["bin", "--rpc.flashblock-evidence"]).is_err());
        assert!(
            CommandParser::parse_from([
                "bin",
                "--flashblocks.enabled",
                "--rpc.flashblock-evidence"
            ])
            .world
            .flashblock_evidence
        );
    }

    #[test]
    fn receipt_proofs_require_explicit_enablement_and_signed_evidence() {
        let args = ["bin", "--flashblocks.enabled", "--rpc.flashblock-evidence"];
        assert!(
            !CommandParser::parse_from(args)
                .world
                .flashblock_receipt_proofs
        );
        assert!(
            CommandParser::try_parse_from([
                "bin",
                "--flashblocks.enabled",
                "--rpc.flashblock-receipt-proofs",
            ])
            .is_err()
        );
        assert!(
            CommandParser::parse_from(args.into_iter().chain(["--rpc.flashblock-receipt-proofs"]),)
                .world
                .flashblock_receipt_proofs
        );
    }

    #[test]
    fn unsafe_evidence_is_opt_in_and_requires_a_complete_response_budget() {
        assert!(
            CommandParser::parse_from(["bin"])
                .world
                .unsafe_block_evidence_url
                .is_none()
        );
        let args = CommandParser::parse_from([
            "bin",
            "--rpc.unsafe-block-evidence-url",
            "http://127.0.0.1:9545",
        ])
        .world;
        let mut config = NodeConfig::new(Arc::new(WorldChainSpec::from_world_genesis(
            Genesis::default(),
        )));
        config.rpc.rpc_max_response_size = 23.into();
        assert!(args.clone().into_config(&mut config).is_err());
        config.rpc.rpc_max_response_size = 24.into();
        assert!(args.into_config(&mut config).is_ok());
    }

    #[test]
    fn http_api_with_simulate_among_others_enables_simulate() {
        let parsed = CommandParserWithRpc::parse_from(["bin", "--http.api", "eth,simulate,net"]);
        let cfg = into_world_config(parsed);
        assert!(cfg.args.simulate_enabled);
    }

    #[test]
    fn http_api_without_simulate_does_not_enable_simulate() {
        let parsed = CommandParserWithRpc::parse_from(["bin", "--http.api", "eth,net"]);
        let cfg = into_world_config(parsed);
        assert!(!cfg.args.simulate_enabled);
    }

    #[test]
    fn no_http_api_does_not_enable_simulate() {
        let parsed = CommandParserWithRpc::parse_from(["bin"]);
        let cfg = into_world_config(parsed);
        assert!(!cfg.args.simulate_enabled);
    }

    /// `--http.api=all` must NOT enable simulate. `RpcModuleSelection::All.contains(...)`
    /// returns `true` for every module (including `Other("simulate")`), so a naive
    /// `contains` check would silently turn on the unauthenticated endpoint for any
    /// operator using the common `all` selection.
    #[test]
    fn http_api_all_does_not_enable_simulate() {
        let parsed = CommandParserWithRpc::parse_from(["bin", "--http.api", "all"]);
        let cfg = into_world_config(parsed);
        assert!(!cfg.args.simulate_enabled);
    }

    #[test]
    fn http_api_standard_does_not_enable_simulate() {
        let parsed = CommandParserWithRpc::parse_from(["bin", "--http.api", "standard"]);
        let cfg = into_world_config(parsed);
        assert!(!cfg.args.simulate_enabled);
    }

    #[test]
    fn test_clap_empty_string_behavior() {
        // Clap with value_delimiter and a type that requires parsing (like PeerId)
        // will ERROR on empty string because it can't parse "" as PeerId
        let result = CommandParser::try_parse_from(["bin", "--tx-peers="]);
        assert!(
            result.is_err(),
            "Clap should error on empty string for PeerId"
        );
    }

    #[test]
    fn accepts_simulate_alongside_standard() {
        assert!(WorldChainRpcModuleValidator::parse_selection("eth,simulate").is_ok());
    }

    #[test]
    fn rejects_typos() {
        let err = WorldChainRpcModuleValidator::parse_selection("eth,simualte").unwrap_err();
        assert!(err.contains("Unknown RPC module: 'simualte'"), "got: {err}");
    }

    #[test]
    fn simulate_allowed_on_http_api() {
        let selection = WorldChainRpcModuleValidator::parse_selection("eth,simulate").unwrap();
        WorldChainRpcModuleValidator::validate_selection(&selection, "http.api").unwrap();
    }

    #[test]
    fn simulate_rejected_on_ws_api() {
        let selection = WorldChainRpcModuleValidator::parse_selection("eth,simulate").unwrap();
        let err =
            WorldChainRpcModuleValidator::validate_selection(&selection, "ws.api").unwrap_err();
        assert!(err.contains("simulate"), "got: {err}");
        assert!(err.contains("http.api"), "got: {err}");
    }

    #[test]
    fn all_selection_passes_validation() {
        let selection = WorldChainRpcModuleValidator::parse_selection("all").unwrap();
        WorldChainRpcModuleValidator::validate_selection(&selection, "ws.api").unwrap();
    }
}
