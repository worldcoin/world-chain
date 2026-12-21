#![cfg_attr(not(test), warn(unused_crate_dependencies))]

//! World Chain EVM configuration.

use std::sync::Arc;

use alloy_consensus::Header;
use alloy_eips::eip2718::Encodable2718;
use crossbeam_channel::Sender;
use evm2::evm::CacheDB;
use reth_evm::{
    BlockBuilder, BlockBuilderOutcome, BlockExecutionError, BundleState, ConfigureEngineEvm,
    ConfigureEvm, Database, EvmEnvFor, EvmFor, ExecutableTxIterator, ExecutionCtxFor, SpecFor,
    precompile_cache::PrecompileCacheMap,
};
use reth_node_api::{FullNodeTypes, NodeTypes};
use reth_node_builder::{BuilderContext, components::ExecutorBuilder};
use reth_optimism_evm::ConfigurePostExecEvm;
use reth_optimism_payload_builder::OpExecData;
use reth_optimism_primitives::{OpBlock, OpPrimitives};
use reth_primitives_traits::{Block, BlockBody, SealedBlock, SealedHeader};
use reth_provider::{BlockReader, HeaderProvider, StateProvider, StateProviderFactory};
use world_chain_chainspec::WorldChainSpec;

pub use op_evm2::{OpEvm, OpSpecId, OpTx};
pub use reth_optimism_evm::{
    L1BlockInfoError, OpBlockAssembler, OpBlockExecutionCtx, OpBlockExecutionError,
    OpBlockExecutor, OpEvmConfig, OpEvmEnv, OpNextBlockEnvAttributes, OpTxEnv, PostExecMode,
    spec_by_timestamp_after_bedrock,
};

mod cache;
mod collector;
pub mod execution;
pub mod factory;
pub mod metrics;
pub mod utils;

pub use cache::{DEFAULT_WITNESS_CAP, WitnessCache};
pub use collector::spawn_witness_collector;
pub use metrics::{FlashblockExecutionMetrics, PayloadBuildStage};

use crate::factory::WorldChainBlockExecutorFactory;

/// Thread-safe handle to the shared [`WitnessCache`].
pub type ExecutionWitnessHandle = Arc<WitnessCache>;

/// The provider capabilities required by this crate's internals (e.g. witness collection).
///
/// A single blanket-implemented alias trait so the verbose provider bound is written once and used
/// everywhere a provider is needed inside the EVM crate.
pub trait ProviderBounds:
    StateProviderFactory
    + HeaderProvider<Header = Header>
    + BlockReader<Block: Block<Body: BlockBody<Transaction: Encodable2718>>>
    + Clone
    + Send
    + Sync
    + 'static
{
}

impl<T> ProviderBounds for T where
    T: StateProviderFactory
        + HeaderProvider<Header = Header>
        + BlockReader<Block: Block<Body: BlockBody<Transaction: Encodable2718>>>
        + Clone
        + Send
        + Sync
        + 'static
{
}

/// A captured execution witness for a single block.
#[derive(Debug)]
pub struct BlockExecutionWitness {
    /// Number of the block this witness was captured for.
    pub block_number: u64,
    /// Reads and finalized execution state retained until the block becomes canonical.
    pub record: CacheDB,
}

/// World Chain EVM configuration.
#[derive(Clone, Debug)]
pub struct WorldChainEvmConfig {
    inner: OpEvmConfig,
    factory: WorldChainBlockExecutorFactory,
}

impl WorldChainEvmConfig {
    /// Creates a configuration with World Chain's fork schedule and the OP block executor.
    pub fn optimism(chain_spec: Arc<WorldChainSpec>) -> Self {
        let inner = OpEvmConfig::optimism(chain_spec);
        let factory = WorldChainBlockExecutorFactory {
            inner: inner.block_executor_factory().clone(),
            sender: None,
        };
        Self { inner, factory }
    }

    /// Returns the chain spec associated with this configuration.
    pub fn chain_spec(&self) -> &Arc<WorldChainSpec> {
        self.inner.chain_spec()
    }

    /// Sets the recipient of captured block execution witnesses.
    pub fn with_witness_sender(mut self, sender: Option<Sender<BlockExecutionWitness>>) -> Self {
        self.factory.sender = sender;
        self
    }

    /// Computes the next execution context with the supplied post-execution rules.
    pub fn context_for_next_block_with_post_exec_mode(
        &self,
        parent: &SealedHeader,
        attributes: OpNextBlockEnvAttributes,
        mode: PostExecMode,
    ) -> OpBlockExecutionCtx {
        self.inner
            .context_for_next_block_with_post_exec_mode(parent, attributes, mode)
    }
}

impl ConfigurePostExecEvm for WorldChainEvmConfig {
    fn op_chain_spec(&self) -> &Arc<WorldChainSpec> {
        self.chain_spec()
    }

    fn post_exec_executor_for_block<'a, DB: Database + 'a>(
        &'a self,
        db: DB,
        block: &'a SealedBlock<OpBlock>,
        mode: PostExecMode,
    ) -> Result<OpBlockExecutor<'a>, Self::Error> {
        self.inner.post_exec_executor_for_block(db, block, mode)
    }

    fn post_exec_builder_for_next_block<'a, DB: Database + 'a>(
        &'a self,
        db: DB,
        parent: &'a SealedHeader,
        attributes: OpNextBlockEnvAttributes,
        mode: PostExecMode,
    ) -> Result<
        impl BlockBuilder<Primitives = OpPrimitives, Executor = OpBlockExecutor<'a>, EvmEnv = OpEvmEnv>
        + 'a,
        Self::Error,
    > {
        self.inner
            .post_exec_builder_for_next_block(db, parent, attributes, mode)
    }
}

impl ConfigureEvm for WorldChainEvmConfig {
    type Primitives = OpPrimitives;
    type Error = <OpEvmConfig as ConfigureEvm>::Error;
    type NextBlockEnvCtx = OpNextBlockEnvAttributes;
    type BlockExecutorFactory = WorldChainBlockExecutorFactory;
    type BlockAssembler = OpBlockAssembler;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        &self.factory
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        self.inner.block_assembler()
    }

    fn evm_env(&self, header: &Header) -> Result<EvmEnvFor<Self>, Self::Error> {
        self.inner.evm_env(header)
    }

    fn next_evm_env(
        &self,
        parent: &Header,
        attributes: &Self::NextBlockEnvCtx,
    ) -> Result<EvmEnvFor<Self>, Self::Error> {
        self.inner.next_evm_env(parent, attributes)
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<OpBlock>,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error>
    where
        Self: 'a,
    {
        self.inner.context_for_block(block)
    }

    fn context_for_next_block(
        &self,
        parent: &SealedHeader,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<ExecutionCtxFor<'_, Self>, Self::Error> {
        self.inner.context_for_next_block(parent, attributes)
    }

    fn evm_with_precompile_cache<'a, DB: Database + 'a>(
        &self,
        db: DB,
        env: EvmEnvFor<Self>,
        cache: PrecompileCacheMap<SpecFor<Self>>,
        metrics_enabled: bool,
    ) -> EvmFor<'a, Self> {
        self.inner
            .evm_with_precompile_cache(db, env, cache, metrics_enabled)
    }
}

impl ConfigureEngineEvm<OpExecData> for WorldChainEvmConfig {
    fn evm_env_for_payload(&self, payload: &OpExecData) -> Result<EvmEnvFor<Self>, Self::Error> {
        self.inner.evm_env_for_payload(payload)
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a OpExecData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        self.inner.context_for_payload(payload)
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &OpExecData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        self.inner.tx_iterator_for_payload(payload)
    }
}

pub trait BlockBuilderExt: BlockBuilder {
    /// Completes block building and returns the assembled block and accumulated state.
    fn finish_with_bundle(
        self,
        state_provider: impl StateProvider,
        metrics: impl FlashblockExecutionMetrics,
    ) -> Result<(BlockBuilderOutcome<Self::Primitives>, BundleState), BlockExecutionError>;
}

/// Executor builder that constructs the [`WorldChainEvmConfig`].
///
/// When a witness sender is provided, the resulting EVM captures each block's execution witness
/// during import and forwards it over the channel. With no sender (the [`Default`]) the config is a
/// pure passthrough and the EVM behaves identically to the underlying OP EVM config.
#[derive(Debug, Clone, Default)]
pub struct WorldChainExecutorBuilder(Option<crossbeam_channel::Sender<BlockExecutionWitness>>);

impl WorldChainExecutorBuilder {
    /// Creates a builder that forwards captured block witnesses over `witness_sender`.
    pub const fn new(
        witness_sender: Option<crossbeam_channel::Sender<BlockExecutionWitness>>,
    ) -> Self {
        Self(witness_sender)
    }
}

impl<Node> ExecutorBuilder<Node> for WorldChainExecutorBuilder
where
    Node: FullNodeTypes<Types: NodeTypes<ChainSpec = WorldChainSpec, Primitives = OpPrimitives>>,
{
    type EVM = WorldChainEvmConfig;

    async fn build_evm(self, ctx: &BuilderContext<Node>) -> eyre::Result<Self::EVM> {
        Ok(WorldChainEvmConfig::optimism(ctx.chain_spec()).with_witness_sender(self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use world_chain_chainspec::WorldChainSpecExt;

    #[test]
    fn world_chain_config_passthrough_construction() {
        let chain_spec = WorldChainSpec::dev();
        let config = WorldChainEvmConfig::optimism(chain_spec.clone());

        assert!(Arc::ptr_eq(config.chain_spec(), &chain_spec));
        // The config exposes its own witness-capturing factory even when capture is disarmed.
        let _factory: &WorldChainBlockExecutorFactory = config.block_executor_factory();
    }

    #[test]
    fn world_chain_config_defaults_to_world_chain_spec() {
        let chain_spec = WorldChainSpec::dev();
        let evm_config = WorldChainEvmConfig::optimism(chain_spec.clone());

        assert!(std::sync::Arc::ptr_eq(evm_config.chain_spec(), &chain_spec));
    }
}
