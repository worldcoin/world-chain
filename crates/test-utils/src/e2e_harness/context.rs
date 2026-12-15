//! World Chain test node using the upstream OP payload service.
use reth_node_api::FullNodeTypes;
use reth_node_builder::{
    NodeAdapter, NodeComponentsBuilder,
    components::{BasicPayloadServiceBuilder, ComponentsBuilder, PayloadServiceBuilder},
    rpc::{BasicEngineValidatorBuilder, RpcAddOns},
};
use reth_optimism_node::{
    OpConsensusBuilder, OpEngineValidatorBuilder, node::OpPayloadBuilder, rpc::OpEthApiBuilder,
    txpool::OpPooledTransaction,
};
use world_chain_chainspec::WorldChainSpec;
use world_chain_cli::{WorldChainArgs, WorldChainNodeConfig};
use world_chain_evm::OpEvmConfig;
use world_chain_node::{
    add_ons::WorldChainAddOns,
    context::{FlashblocksComponentsContext, WorldChainNetworkBuilder},
    engine::FlashblocksEngineApiBuilder,
    node::{WorldChainNode, WorldChainNodeContext, WorldChainNodePrimitiveTypes},
    pool::WorldChainPoolBuilder,
};
use world_chain_pool::BasicWorldChainPool;

pub use op_alloy_network::Optimism as WorldRpcTypes;
pub use reth_optimism_node::{
    OpEngineTypes as WorldEngineTypes, OpExecutorBuilder as WorldExecutorBuilder,
};
pub use reth_optimism_primitives::OpPrimitives as WorldPrimitives;
pub use world_chain_evm::OpRethReceiptBuilder as WorldReceiptBuilder;

/// World Chain e2e context that launches a world chain node.
#[derive(Clone, Debug)]
pub struct WorldNodeContext {
    config: WorldChainNodeConfig,
    components_context: Option<FlashblocksComponentsContext>,
}

impl WorldNodeContext {
    /// Returns the node configuration captured when the context was created.
    pub fn config(&self) -> &WorldChainNodeConfig {
        &self.config
    }
}

impl From<WorldChainNodeConfig> for WorldNodeContext {
    fn from(config: WorldChainNodeConfig) -> Self {
        let components_context = config
            .args
            .flashblocks
            .as_ref()
            .map(|_| config.clone().into());

        Self {
            config,
            components_context,
        }
    }
}

impl WorldChainNodePrimitiveTypes for WorldNodeContext {
    type Primitives = WorldPrimitives;
    type Payload = WorldEngineTypes;
    type ChainSpec = WorldChainSpec;
}

impl<N> WorldChainNodeContext<N> for WorldNodeContext
where
    N: FullNodeTypes<Types = WorldChainNode<Self>>,
    BasicPayloadServiceBuilder<OpPayloadBuilder>: PayloadServiceBuilder<
            N,
            BasicWorldChainPool<N, OpPooledTransaction, OpEvmConfig>,
            OpEvmConfig,
        >,
{
    type Evm = OpEvmConfig;
    type Pool = BasicWorldChainPool<N, OpPooledTransaction, Self::Evm>;
    type Net = WorldChainNetworkBuilder;
    type PayloadServiceBuilder = BasicPayloadServiceBuilder<OpPayloadBuilder>;
    type ComponentsBuilder = ComponentsBuilder<
        N,
        WorldChainPoolBuilder<OpPooledTransaction>,
        Self::PayloadServiceBuilder,
        Self::Net,
        WorldExecutorBuilder,
        OpConsensusBuilder,
    >;
    type AddOns = WorldChainAddOns<
        NodeAdapter<N, <Self::ComponentsBuilder as NodeComponentsBuilder<N>>::Components>,
        OpEthApiBuilder,
        OpEngineValidatorBuilder,
        FlashblocksEngineApiBuilder<OpEngineValidatorBuilder>,
        BasicEngineValidatorBuilder<OpEngineValidatorBuilder>,
    >;
    type ExtContext = Option<FlashblocksComponentsContext>;

    fn components(&self) -> Self::ComponentsBuilder {
        let Self {
            config:
                WorldChainNodeConfig {
                    args:
                        WorldChainArgs {
                            rollup,
                            pbh,
                            tx_peers,
                            ..
                        },
                    ..
                },
            components_context,
        } = self.clone();

        let reth_optimism_node::args::RollupArgs {
            disable_txpool_gossip,
            compute_pending_block,
            discovery_v4,
            ..
        } = rollup;

        let wc_network_builder = WorldChainNetworkBuilder::new(
            disable_txpool_gossip,
            !discovery_v4,
            tx_peers,
            components_context
                .as_ref()
                .map(|flashblocks_components_ctx| {
                    flashblocks_components_ctx.flashblocks_handle.clone()
                }),
        );

        ComponentsBuilder::default()
            .node_types::<N>()
            .pool(WorldChainPoolBuilder::new(
                pbh.entrypoint,
                pbh.signature_aggregator,
                pbh.world_id,
            ))
            .executor(WorldExecutorBuilder::default())
            .payload(BasicPayloadServiceBuilder::new(OpPayloadBuilder::new(
                compute_pending_block,
            )))
            .network(wc_network_builder)
            .consensus(OpConsensusBuilder::default())
    }

    fn add_ons(&self) -> Self::AddOns {
        let engine_api_builder = FlashblocksEngineApiBuilder {
            engine_validator_builder: Default::default(),
            flashblocks_handle: self.components_context.as_ref().map(
                |flashblocks_components_ctx| flashblocks_components_ctx.flashblocks_handle.clone(),
            ),
            to_jobs_generator: self
                .components_context
                .as_ref()
                .map(|flashblocks_components_ctx| {
                    flashblocks_components_ctx.to_jobs_generator.clone()
                }),
            authorizer_vk: self
                .components_context
                .as_ref()
                .map(|flashblocks_components_ctx| flashblocks_components_ctx.authorizer_vk),
            flashblocks_state: self
                .components_context
                .as_ref()
                .map(|flashblocks_components_ctx| {
                    flashblocks_components_ctx.flashblocks_state.clone()
                }),
        };
        let op_eth_api_builder = OpEthApiBuilder::default()
            .with_block_time(self.config.args.rollup.block_time)
            .with_sequencer(self.config.args.rollup.sequencer.clone());

        let engine_validator_builder =
            BasicEngineValidatorBuilder::<OpEngineValidatorBuilder>::default();

        let rpc_add_ons = RpcAddOns::new(
            op_eth_api_builder,
            Default::default(),
            engine_api_builder,
            engine_validator_builder,
            Default::default(),
            Default::default(),
        );

        WorldChainAddOns::new(
            rpc_add_ons,
            self.config.builder_config.inner.da_config.clone(),
            self.config.builder_config.inner.gas_limit_config.clone(),
            self.config.args.rollup.sequencer.clone(),
            vec![],    // sequencer_headers
            None,      // historical_rpc
            false,     // enable_tx_conditional
            1_000_000, // min_suggested_priority_fee
            false,     // simulate_enabled
            false,     // preconfirmed_logs
            None,      // unsafe_block_evidence_url
            false,     // flashblock_receipt_proofs
            None,      // flashblock_evidence
            None,      // flashblocks_coordinator
            None,      // witness
        )
    }

    fn ext_context(&self) -> Self::ExtContext {
        self.components_context.clone()
    }
}
