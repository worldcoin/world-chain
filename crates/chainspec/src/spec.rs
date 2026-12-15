use std::{boxed::Box, sync::Arc, vec, vec::Vec};

use alloy_chains::NamedChain;
use alloy_genesis::Genesis;
use alloy_hardforks::Hardfork;
use alloy_primitives::U256;
use reth_chainspec::{
    BaseFeeParams, BaseFeeParamsKind, ChainHardforks, ChainSpec, EthChainSpec, EthereumHardfork,
    ForkCondition, Hardforks,
};
use reth_optimism_chainspec::{generated_chain_value_parser, make_op_genesis_header};
use reth_primitives_traits::SealedHeader;

use crate::{WorldChainHardfork, WorldChainHardforks};

/// World Chain Jovian activation timestamp on Sepolia.
pub const JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA: u64 = 1_777_161_600;

/// World Chain Jovian activation timestamp on mainnet.
pub const JOVIAN_UPGRADE_TIMESTAMP_MAINNET: u64 = 1_777_593_600;

/// World Chain Karst activation timestamp on Sepolia.
pub const KARST_UPGRADE_TIMESTAMP_SEPOLIA: u64 = 1_788_868_800;

/// World Chain Karst activation timestamp on mainnet.
pub const KARST_UPGRADE_TIMESTAMP_MAINNET: u64 = 1_789_992_000;

/// The OP execution types require a concrete spec. Construct it with World Chain's fork schedule.
pub use reth_optimism_chainspec::OpChainSpec as WorldChainSpec;

/// Builds World Chain schedules without importing OP-only activations.
pub trait WorldChainSpecExt: Sized {
    /// Converts genesis, including World Chain-specific timestamps.
    fn from_world_genesis(genesis: Genesis) -> Self;
    /// Normalizes built-in fork names and applies network defaults.
    fn from_world_spec(inner: ChainSpec) -> Self;
    /// Parses a built-in chain.
    fn parse_chain(s: &str) -> Option<Arc<Self>>;
    /// World Chain mainnet.
    fn mainnet() -> Arc<Self>;
    /// World Chain Sepolia.
    fn sepolia() -> Arc<Self>;
    /// Local development chain.
    fn dev() -> Arc<Self>;
    /// Adds or replaces a fork and recomputes the genesis header.
    fn set_fork<H: Hardfork>(&mut self, fork: H, condition: ForkCondition);
}

impl WorldChainSpecExt for WorldChainSpec {
    /// Only normalize presets that use World Chain's fork policy.
    fn parse_chain(s: &str) -> Option<Arc<Self>> {
        if !crate::SUPPORTED_CHAINS.contains(&s) {
            return None;
        }
        generated_chain_value_parser(s)
            .map(|spec| Arc::new(Self::from_world_spec(spec.inner.clone())))
    }

    /// Returns the built-in World Chain mainnet spec.
    fn mainnet() -> Arc<Self> {
        Self::parse_chain("worldchain").expect("worldchain is a supported OP stack chain")
    }

    /// Returns the built-in World Chain Sepolia spec.
    fn sepolia() -> Arc<Self> {
        Self::parse_chain("worldchain-sepolia")
            .expect("worldchain-sepolia is a supported OP stack chain")
    }

    /// Returns the built-in OP dev spec wrapped as a World Chain spec.
    fn dev() -> Arc<Self> {
        Self::parse_chain("dev").expect("dev is a supported OP stack chain")
    }

    /// Adds or replaces a hardfork activation and recomputes the genesis header.
    fn set_fork<H: Hardfork>(&mut self, fork: H, condition: ForkCondition) {
        let Some(fork) = convert_op_hardfork(&fork) else {
            return;
        };
        self.inner.hardforks.insert(fork, condition);
        // `ChainHardforks::insert` appends new forks at the end; restore activation order so the
        // ForkId matches a spec that had the fork in genesis from the start.
        self.inner.hardforks = order_world_hardforks(
            self.inner
                .hardforks
                .forks_iter()
                .filter_map(|(fork, condition)| {
                    convert_op_hardfork(fork).map(|fork| (fork, condition))
                })
                .collect(),
        );
        self.inner.genesis_header = SealedHeader::seal_slow(make_op_genesis_header(
            &self.inner.genesis,
            &self.inner.hardforks,
        ));
    }

    fn from_world_spec(mut inner: ChainSpec) -> Self {
        inner.hardforks = convert_op_hardforks(&inner.hardforks);
        inner.genesis_header =
            SealedHeader::seal_slow(make_op_genesis_header(&inner.genesis, &inner.hardforks));

        let mut spec = Self { inner };
        apply_world_chain_defaults(&mut spec);
        spec
    }

    fn from_world_genesis(genesis: Genesis) -> Self {
        let genesis_info = WorldGenesisInfo::extract_from(&genesis);
        let op_genesis_info = genesis_info
            .optimism_chain_info
            .genesis_info
            .unwrap_or_default();

        let hardfork_opts = [
            (EthereumHardfork::Frontier.boxed(), Some(0)),
            (
                EthereumHardfork::Homestead.boxed(),
                genesis.config.homestead_block,
            ),
            (
                EthereumHardfork::Tangerine.boxed(),
                genesis.config.eip150_block,
            ),
            (
                EthereumHardfork::SpuriousDragon.boxed(),
                genesis.config.eip155_block,
            ),
            (
                EthereumHardfork::Byzantium.boxed(),
                genesis.config.byzantium_block,
            ),
            (
                EthereumHardfork::Constantinople.boxed(),
                genesis.config.constantinople_block,
            ),
            (
                EthereumHardfork::Petersburg.boxed(),
                genesis.config.petersburg_block,
            ),
            (
                EthereumHardfork::Istanbul.boxed(),
                genesis.config.istanbul_block,
            ),
            (
                EthereumHardfork::MuirGlacier.boxed(),
                genesis.config.muir_glacier_block,
            ),
            (
                EthereumHardfork::Berlin.boxed(),
                genesis.config.berlin_block,
            ),
            (
                EthereumHardfork::London.boxed(),
                genesis.config.london_block,
            ),
            (
                EthereumHardfork::ArrowGlacier.boxed(),
                genesis.config.arrow_glacier_block,
            ),
            (
                EthereumHardfork::GrayGlacier.boxed(),
                genesis.config.gray_glacier_block,
            ),
            (
                WorldChainHardfork::Bedrock.boxed(),
                op_genesis_info.bedrock_block,
            ),
        ];

        let mut configured_hardforks = hardfork_opts
            .into_iter()
            .filter_map(|(hardfork, opt)| opt.map(|block| (hardfork, ForkCondition::Block(block))))
            .collect::<Vec<_>>();

        configured_hardforks.push((
            EthereumHardfork::Paris.boxed(),
            ForkCondition::TTD {
                activation_block_number: 0,
                total_difficulty: U256::ZERO,
                fork_block: genesis.config.merge_netsplit_block,
            },
        ));

        let time_hardfork_opts = [
            (
                EthereumHardfork::Shanghai.boxed(),
                op_genesis_info.canyon_time,
            ),
            (
                EthereumHardfork::Cancun.boxed(),
                op_genesis_info.ecotone_time,
            ),
            (
                EthereumHardfork::Prague.boxed(),
                op_genesis_info.isthmus_time,
            ),
            (EthereumHardfork::Osaka.boxed(), op_genesis_info.karst_time),
            (
                WorldChainHardfork::Regolith.boxed(),
                op_genesis_info.regolith_time,
            ),
            (
                WorldChainHardfork::Canyon.boxed(),
                op_genesis_info.canyon_time,
            ),
            (
                WorldChainHardfork::Ecotone.boxed(),
                op_genesis_info.ecotone_time,
            ),
            (
                WorldChainHardfork::Fjord.boxed(),
                op_genesis_info.fjord_time,
            ),
            (
                WorldChainHardfork::Granite.boxed(),
                op_genesis_info.granite_time,
            ),
            (
                WorldChainHardfork::Holocene.boxed(),
                op_genesis_info.holocene_time,
            ),
            (
                WorldChainHardfork::Isthmus.boxed(),
                op_genesis_info.isthmus_time,
            ),
            (
                WorldChainHardfork::Jovian.boxed(),
                op_genesis_info.jovian_time,
            ),
            (
                WorldChainHardfork::Karst.boxed(),
                op_genesis_info.karst_time,
            ),
            (WorldChainHardfork::Tropo.boxed(), genesis_info.tropo_time),
            (WorldChainHardfork::Strato.boxed(), genesis_info.strato_time),
        ];

        configured_hardforks.extend(time_hardfork_opts.into_iter().filter_map(
            |(hardfork, opt)| opt.map(|time| (hardfork, ForkCondition::Timestamp(time))),
        ));

        let hardforks = order_world_hardforks(configured_hardforks);
        let genesis_header = SealedHeader::seal_slow(make_op_genesis_header(&genesis, &hardforks));

        let mut spec = Self {
            inner: ChainSpec {
                chain: genesis.config.chain_id.into(),
                genesis_header,
                genesis,
                hardforks,
                paris_block_and_final_difficulty: Some((0, U256::ZERO)),
                base_fee_params: genesis_info.base_fee_params,
                ..Default::default()
            },
        };
        apply_world_chain_defaults(&mut spec);
        spec
    }
}

impl WorldChainHardforks for WorldChainSpec {
    fn world_chain_fork_activation(&self, fork: WorldChainHardfork) -> ForkCondition {
        self.fork(fork)
    }
}

/// Keep timestamps supplied in genesis, filling only missing World Chain activations.
fn apply_world_chain_defaults(spec: &mut WorldChainSpec) {
    let (jovian, karst) = match spec.chain().named() {
        Some(NamedChain::World) => (
            JOVIAN_UPGRADE_TIMESTAMP_MAINNET,
            KARST_UPGRADE_TIMESTAMP_MAINNET,
        ),
        Some(NamedChain::WorldSepolia) => (
            JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA,
            KARST_UPGRADE_TIMESTAMP_SEPOLIA,
        ),
        _ => return,
    };
    for (fork, timestamp) in [
        (WorldChainHardfork::Jovian, jovian),
        (WorldChainHardfork::Karst, karst),
    ] {
        if spec.fork(fork) == ForkCondition::Never {
            spec.set_fork(fork, ForkCondition::Timestamp(timestamp));
        }
    }
    if spec.fork(EthereumHardfork::Osaka) == ForkCondition::Never
        && let Some(timestamp) = spec.fork(WorldChainHardfork::Karst).as_timestamp()
    {
        spec.set_fork(EthereumHardfork::Osaka, ForkCondition::Timestamp(timestamp));
    }
}

#[derive(Default, Debug)]
struct WorldGenesisInfo {
    optimism_chain_info: op_alloy_rpc_types::OpChainInfo,
    base_fee_params: BaseFeeParamsKind,
    tropo_time: Option<u64>,
    strato_time: Option<u64>,
}

impl WorldGenesisInfo {
    fn extract_from(genesis: &Genesis) -> Self {
        let mut info = Self {
            optimism_chain_info: op_alloy_rpc_types::OpChainInfo::extract_from(
                &genesis.config.extra_fields,
            )
            .unwrap_or_default(),
            tropo_time: extra_timestamp(genesis, "tropoTime"),
            strato_time: extra_timestamp(genesis, "stratoTime"),
            ..Default::default()
        };

        if let Some(optimism_base_fee_info) = &info.optimism_chain_info.base_fee_info
            && let (Some(elasticity), Some(denominator)) = (
                optimism_base_fee_info.eip1559_elasticity,
                optimism_base_fee_info.eip1559_denominator,
            )
        {
            let base_fee_params = optimism_base_fee_info
                .eip1559_denominator_canyon
                .map_or_else(
                    || BaseFeeParams::new(denominator as u128, elasticity as u128).into(),
                    |canyon_denominator| {
                        BaseFeeParamsKind::Variable(
                            vec![
                                (
                                    EthereumHardfork::London.boxed(),
                                    BaseFeeParams::new(denominator as u128, elasticity as u128),
                                ),
                                (
                                    WorldChainHardfork::Canyon.boxed(),
                                    BaseFeeParams::new(
                                        canyon_denominator as u128,
                                        elasticity as u128,
                                    ),
                                ),
                            ]
                            .into(),
                        )
                    },
                );

            info.base_fee_params = base_fee_params;
        }

        info
    }
}

fn extra_timestamp(genesis: &Genesis, key: &str) -> Option<u64> {
    match genesis.config.extra_fields.get_deserialized::<u64>(key) {
        Some(Ok(ts)) => Some(ts),
        Some(Err(err)) => {
            tracing::warn!(
                target: "world_chain::chainspec",
                %err,
                key,
                "ignoring genesis extra field: failed to deserialize as u64 timestamp"
            );
            None
        }
        None => None,
    }
}

pub(crate) fn convert_op_hardforks(hardforks: &ChainHardforks) -> ChainHardforks {
    let mut converted = ChainHardforks::default();
    for (fork, condition) in hardforks.forks_iter() {
        let Some(fork) = convert_op_hardfork(fork) else {
            continue;
        };
        converted.insert(fork, condition);
    }
    converted
}

pub(crate) fn convert_op_hardfork(fork: &dyn Hardfork) -> Option<Box<dyn Hardfork>> {
    match fork.name() {
        "Bedrock" => Some(WorldChainHardfork::Bedrock.boxed()),
        "Regolith" => Some(WorldChainHardfork::Regolith.boxed()),
        "Canyon" => Some(WorldChainHardfork::Canyon.boxed()),
        "Ecotone" => Some(WorldChainHardfork::Ecotone.boxed()),
        "Fjord" => Some(WorldChainHardfork::Fjord.boxed()),
        "Granite" => Some(WorldChainHardfork::Granite.boxed()),
        "Holocene" => Some(WorldChainHardfork::Holocene.boxed()),
        "Isthmus" => Some(WorldChainHardfork::Isthmus.boxed()),
        "Jovian" => Some(WorldChainHardfork::Jovian.boxed()),
        "Karst" => Some(WorldChainHardfork::Karst.boxed()),
        "Interop" | "Lagoon" => None,
        other if other.eq_ignore_ascii_case("tropo") => Some(WorldChainHardfork::Tropo.boxed()),
        other if other.eq_ignore_ascii_case("strato") => Some(WorldChainHardfork::Strato.boxed()),
        _ => EthereumHardfork::VARIANTS
            .iter()
            .find(|hardfork| hardfork.name() == fork.name())
            .map_or_else(
                || Some(Box::new(UnknownHardfork(fork.name())) as Box<dyn Hardfork>),
                |hardfork| Some(hardfork.boxed()),
            ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UnknownHardfork(&'static str);

impl Hardfork for UnknownHardfork {
    fn name(&self) -> &'static str {
        self.0
    }
}

fn order_world_hardforks(
    mut configured: Vec<(Box<dyn Hardfork>, ForkCondition)>,
) -> ChainHardforks {
    let order = [
        WorldChainHardfork::Bedrock.boxed(),
        WorldChainHardfork::Regolith.boxed(),
        WorldChainHardfork::Canyon.boxed(),
        WorldChainHardfork::Ecotone.boxed(),
        WorldChainHardfork::Fjord.boxed(),
        WorldChainHardfork::Granite.boxed(),
        WorldChainHardfork::Holocene.boxed(),
        WorldChainHardfork::Isthmus.boxed(),
        WorldChainHardfork::Jovian.boxed(),
        WorldChainHardfork::Karst.boxed(),
        WorldChainHardfork::Tropo.boxed(),
        WorldChainHardfork::Strato.boxed(),
    ];

    let mut ordered_hardforks = Vec::with_capacity(configured.len());
    for hardfork in order.into_iter() {
        if let Some(pos) = configured
            .iter()
            .position(|(candidate, _)| **candidate == *hardfork)
        {
            ordered_hardforks.push(configured.remove(pos));
        }
    }

    ordered_hardforks.append(&mut configured);

    // Do _not_ remove this.
    ordered_hardforks.sort_by_key(|(_, condition)| fork_activation_order(condition));
    ChainHardforks::new(ordered_hardforks)
}

/// Sort key ordering hardforks by activation: block-based forks first, then the merge, then
/// timestamp-based forks.
fn fork_activation_order(condition: &ForkCondition) -> (u8, u64) {
    match condition {
        ForkCondition::Block(block)
        | ForkCondition::TTD {
            fork_block: Some(block),
            ..
        } => (0, *block),
        ForkCondition::TTD {
            fork_block: None, ..
        } => (1, 0),
        ForkCondition::Timestamp(timestamp) => (2, *timestamp),
        ForkCondition::Never => (3, u64::MAX),
    }
}

#[cfg(test)]
mod tests {
    use alloy_genesis::Genesis;
    use alloy_primitives::b256;
    use reth_chainspec::{ForkHash, ForkId, Hardforks, Head};
    use reth_optimism_forks::{OpHardfork, OpHardforks};

    use crate::WorldChainSpecBuilder;

    use super::*;

    #[test]
    fn world_chain_genesis_and_fork_ids() {
        // EIP-2124 CRC32 over registry genesis and distinct activation times, independent of normalization.
        for (spec, genesis, jovian, karst, [isthmus_hash, jovian_hash, karst_hash]) in [
            (
                WorldChainSpec::mainnet(),
                b256!("70d316d2e0973b62332ba2e9768dd7854298d7ffe77f0409ffdb8d859f2d3fa3"),
                1_777_593_600,
                1_789_992_000,
                [0xfce41200_u32, 0x8f0e4ee7, 0xf113248b],
            ),
            (
                WorldChainSpec::sepolia(),
                b256!("f1deb67ee953f94d8545d2647918687fa8ba1f30fa6103771f11b7c483984070"),
                1_777_161_600,
                1_788_868_800,
                [0x1053a4a6, 0x9d7efa8f, 0xd25ce337],
            ),
        ] {
            assert_eq!(spec.genesis_hash(), genesis);
            for (timestamp, hash, next) in [
                (jovian - 1, isthmus_hash, jovian),
                (jovian, jovian_hash, karst),
                (karst - 1, jovian_hash, karst),
                (karst, karst_hash, 0),
            ] {
                let head = Head {
                    number: (timestamp - spec.genesis_header().timestamp) / 2,
                    timestamp,
                    ..Default::default()
                };
                assert_eq!(
                    spec.fork_id(&head),
                    ForkId {
                        hash: ForkHash(hash.to_be_bytes()),
                        next
                    },
                    "{} at {timestamp}",
                    spec.chain()
                );
            }
        }
    }

    #[test]
    fn world_networks_do_not_inherit_upstream_lagoon_activation() {
        for spec in [WorldChainSpec::mainnet(), WorldChainSpec::sepolia()] {
            assert_eq!(
                spec.op_fork_activation(OpHardfork::Lagoon),
                ForkCondition::Never
            );
        }
    }

    #[test]
    fn world_mainnet_defaults_to_jovian_and_karst() {
        let spec = WorldChainSpec::mainnet();
        assert_eq!(
            spec.fork(WorldChainHardfork::Jovian),
            ForkCondition::Timestamp(JOVIAN_UPGRADE_TIMESTAMP_MAINNET)
        );
        assert_eq!(
            spec.fork(WorldChainHardfork::Karst),
            ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_MAINNET)
        );
        assert_eq!(
            spec.fork(EthereumHardfork::Osaka),
            ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_MAINNET)
        );
    }

    #[test]
    fn world_sepolia_defaults_to_jovian_and_karst() {
        let spec = WorldChainSpec::sepolia();
        assert_eq!(
            spec.fork(WorldChainHardfork::Jovian),
            ForkCondition::Timestamp(JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA)
        );
        assert_eq!(
            spec.fork(WorldChainHardfork::Karst),
            ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_SEPOLIA)
        );
        assert_eq!(
            spec.fork(EthereumHardfork::Osaka),
            ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_SEPOLIA)
        );
    }

    #[test]
    fn post_jovian_hardforks_default_inactive_for_custom_genesis() {
        let spec = WorldChainSpec::from_world_genesis(Genesis::default());
        assert_eq!(spec.fork(WorldChainHardfork::Karst), ForkCondition::Never);
        assert_eq!(spec.fork(WorldChainHardfork::Tropo), ForkCondition::Never);
        assert_eq!(spec.fork(WorldChainHardfork::Strato), ForkCondition::Never);
    }

    #[test]
    fn world_specific_hardforks_keep_karst_activation() {
        let spec = WorldChainSpecBuilder::mainnet()
            .jovian_activated()
            .karst_activated()
            .tropo_activated()
            .strato_activated()
            .build();

        assert_eq!(
            spec.op_fork_activation(OpHardfork::Karst),
            ForkCondition::Timestamp(0)
        );
        assert_eq!(
            spec.fork(EthereumHardfork::Osaka),
            ForkCondition::Timestamp(0)
        );
    }

    #[test]
    fn converting_op_specs_preserves_karst_without_activating_lagoon() {
        let mut spec = WorldChainSpec::from_world_genesis(Genesis::default());
        spec.set_fork(OpHardfork::Karst, ForkCondition::Timestamp(10));

        spec.inner
            .hardforks
            .insert(OpHardfork::Lagoon.boxed(), ForkCondition::Timestamp(11));
        let converted = WorldChainSpec::from_world_spec(spec.inner);
        assert_eq!(
            converted.op_fork_activation(OpHardfork::Lagoon),
            ForkCondition::Never
        );

        assert_eq!(
            converted.fork(WorldChainHardfork::Karst),
            ForkCondition::Timestamp(10)
        );
        assert_eq!(
            converted.op_fork_activation(OpHardfork::Karst),
            ForkCondition::Timestamp(10)
        );
    }

    #[test]
    fn world_hardfork_order_places_karst_before_world_specific_forks() {
        let hardforks = order_world_hardforks(vec![
            (
                WorldChainHardfork::Strato.boxed(),
                ForkCondition::Timestamp(30),
            ),
            (
                WorldChainHardfork::Tropo.boxed(),
                ForkCondition::Timestamp(20),
            ),
            (
                WorldChainHardfork::Jovian.boxed(),
                ForkCondition::Timestamp(10),
            ),
            (
                WorldChainHardfork::Karst.boxed(),
                ForkCondition::Timestamp(15),
            ),
        ]);
        let names = hardforks
            .forks_iter()
            .map(|(fork, _)| fork.name())
            .collect::<Vec<_>>();

        assert_eq!(names, vec!["Jovian", "Karst", "Tropo", "Strato"]);
    }

    /// World Sepolia-shaped genesis; `karst_in_genesis` toggles the `karstTime` extra field.
    fn sepolia_like_genesis(karst_in_genesis: bool) -> Genesis {
        let mut genesis = Genesis::default();
        genesis.config.chain_id = 4801;
        let mut times = vec![
            ("bedrockBlock", 0u64),
            ("regolithTime", 0),
            ("canyonTime", 0),
            ("ecotoneTime", 0),
            ("fjordTime", 1_721_739_600),
            ("graniteTime", 1_726_570_800),
            ("holoceneTime", 1_737_633_600),
            ("isthmusTime", 1_761_825_600),
            ("jovianTime", JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA),
        ];
        if karst_in_genesis {
            times.push(("karstTime", KARST_UPGRADE_TIMESTAMP_SEPOLIA));
        }
        for (key, value) in times {
            genesis
                .config
                .extra_fields
                .insert_value(key.to_string(), value)
                .unwrap();
        }
        genesis
    }

    /// Regression test for the 2026-08-28 stage peering outage: a node whose genesis carried
    /// `karstTime` advertised a different ForkId than nodes that got Karst via the CLI override,
    /// so eth/69 handshakes failed both ways and the node had zero peers.
    #[test]
    fn fork_id_identical_for_genesis_karst_and_cli_override() {
        let mut with_karst = WorldChainSpec::from_world_genesis(sepolia_like_genesis(true));
        let mut without_karst = WorldChainSpec::from_world_genesis(sepolia_like_genesis(false));

        // Mirror the unconditional CLI overrides applied on boot.
        for spec in [&mut with_karst, &mut without_karst] {
            spec.set_fork(
                WorldChainHardfork::Jovian,
                ForkCondition::Timestamp(JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA),
            );
            spec.set_fork(
                WorldChainHardfork::Karst,
                ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_SEPOLIA),
            );
            spec.set_fork(
                EthereumHardfork::Osaka,
                ForkCondition::Timestamp(KARST_UPGRADE_TIMESTAMP_SEPOLIA),
            );
        }

        let pre_karst = Head {
            number: 33_700_000,
            timestamp: KARST_UPGRADE_TIMESTAMP_SEPOLIA - 1,
            ..Default::default()
        };
        let post_karst = Head {
            number: 40_000_000,
            timestamp: KARST_UPGRADE_TIMESTAMP_SEPOLIA,
            ..Default::default()
        };

        for head in [&pre_karst, &post_karst] {
            assert_eq!(with_karst.fork_id(head), without_karst.fork_id(head));
        }
        assert_eq!(with_karst.latest_fork_id(), without_karst.latest_fork_id());
        assert_eq!(
            with_karst.fork_id(&pre_karst).next,
            KARST_UPGRADE_TIMESTAMP_SEPOLIA
        );
    }

    /// reth's EIP-2124 fold only dedups adjacent equal activations, so the hardfork list must
    /// stay ordered by activation no matter how the spec was constructed.
    #[test]
    fn hardforks_ordered_by_activation() {
        let specs = vec![
            (*WorldChainSpec::mainnet()).clone(),
            (*WorldChainSpec::sepolia()).clone(),
            WorldChainSpec::from_world_genesis(sepolia_like_genesis(true)),
            WorldChainSpec::from_world_genesis(sepolia_like_genesis(false)),
        ];
        for spec in specs {
            let keys = spec
                .inner
                .hardforks
                .forks_iter()
                .map(|(_, condition)| fork_activation_order(&condition))
                .collect::<Vec<_>>();
            assert!(
                keys.windows(2).all(|pair| pair[0] <= pair[1]),
                "hardforks out of activation order for chain {}: {keys:?}",
                spec.chain()
            );
        }
    }

    #[test]
    fn builder_preserves_karst_from_generic_inputs() {
        let spec = WorldChainSpecBuilder::mainnet()
            .with_fork(OpHardfork::Karst, ForkCondition::Timestamp(10))
            .with_fork(OpHardfork::Jovian, ForkCondition::Timestamp(5))
            .build();

        assert_eq!(
            spec.fork(WorldChainHardfork::Karst),
            ForkCondition::Timestamp(10)
        );
        assert_eq!(
            spec.fork(WorldChainHardfork::Jovian),
            ForkCondition::Timestamp(5)
        );
    }
}
