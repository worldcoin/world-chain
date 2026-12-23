use std::marker::PhantomData;

use alloy_primitives::Address;
use reth_evm::ConfigureEvm;
use reth_node_api::{BlockTy, FullNodeTypes, NodeTypes, PrimitivesTy, TxTy};
use reth_node_builder::{
    BuilderContext,
    components::{
        PoolBuilder, PoolBuilderConfigOverrides, create_blob_store, spawn_maintenance_tasks,
    },
};
use reth_optimism_forks::OpHardforks;
use reth_optimism_node::txpool::OpTransactionValidator;
use reth_optimism_payload_builder::config::OpGasLimitConfig;
use reth_provider::BlockReaderIdExt;
use reth_transaction_pool::{
    TransactionValidationTaskExecutor, TransactionValidator, blobstore::DiskFileBlobStore,
};
use tracing::info;
use world_chain_pool::{
    WorldChainTransactionPool,
    ordering::WorldChainOrdering,
    root::WorldChainRootValidator,
    tx::{WorldChainPoolTransaction, WorldChainPooledTransaction},
    validator::WorldChainTransactionValidator,
};
/// A basic World Chain transaction pool.
///
/// This contains various settings that can be configured and take precedence over the node's
/// config.
#[derive(Debug, Clone)]
pub struct WorldChainPoolBuilder<T = WorldChainPooledTransaction> {
    pub pbh_entrypoint: Address,
    pub pbh_signature_aggregator: Address,
    pub world_id: Address,
    gas_limit_config: OpGasLimitConfig,
    pbh_admission_enabled: bool,
    /// Enforced overrides that are applied to the pool config.
    pub pool_config_overrides: PoolBuilderConfigOverrides,
    _pd: PhantomData<fn() -> T>,
}

impl<T> WorldChainPoolBuilder<T> {
    pub fn new(
        pbh_entrypoint: Address,
        pbh_signature_aggregator: Address,
        world_id: Address,
    ) -> Self {
        Self {
            pbh_entrypoint,
            pbh_signature_aggregator,
            world_id,
            gas_limit_config: OpGasLimitConfig::default(),
            pbh_admission_enabled: true,
            pool_config_overrides: Default::default(),
            _pd: PhantomData,
        }
    }
}

impl<T> WorldChainPoolBuilder<T> {
    /// Shares the local payload builder's operator gas budget with admission.
    pub fn with_gas_limit_config(mut self, gas_limit_config: OpGasLimitConfig) -> Self {
        self.gas_limit_config = gas_limit_config;
        self
    }

    pub fn with_pbh_admission(mut self, enabled: bool) -> Self {
        self.pbh_admission_enabled = enabled;
        self
    }

    /// Sets the [`PoolBuilderConfigOverrides`] on the pool builder.
    pub fn with_pool_config_overrides(
        mut self,
        pool_config_overrides: PoolBuilderConfigOverrides,
    ) -> Self {
        self.pool_config_overrides = pool_config_overrides;
        self
    }
}

impl<Node, T, Evm> PoolBuilder<Node, Evm> for WorldChainPoolBuilder<T>
where
    Node: FullNodeTypes<Types: NodeTypes<ChainSpec: OpHardforks>>,
    Node::Provider: BlockReaderIdExt<Block = BlockTy<Node::Types>>,
    T: WorldChainPoolTransaction<Consensus = TxTy<Node::Types>>,
    Evm: ConfigureEvm<Primitives = PrimitivesTy<Node::Types>> + Clone + 'static,
    WorldChainTransactionValidator<Node::Provider, T, Evm>:
        TransactionValidator<Transaction = T, Block = BlockTy<Node::Types>>,
{
    type Pool = WorldChainTransactionPool<Node::Provider, DiskFileBlobStore, T, Evm>;

    async fn build_pool(
        self,
        ctx: &BuilderContext<Node>,
        evm_config: Evm,
    ) -> eyre::Result<Self::Pool> {
        let Self {
            pbh_entrypoint,
            pbh_signature_aggregator,
            world_id,
            gas_limit_config,
            pool_config_overrides,
            pbh_admission_enabled,
            ..
        } = self;

        let blob_store = create_blob_store(ctx)?;

        let validator =
            TransactionValidationTaskExecutor::eth_builder(ctx.provider().clone(), evm_config)
                .no_eip4844()
                .with_max_tx_input_bytes(ctx.config().txpool.max_tx_input_bytes)
                .kzg_settings(ctx.kzg_settings()?)
                .set_tx_fee_cap(ctx.config().rpc.rpc_tx_fee_cap)
                .with_max_tx_gas_limit(ctx.config().txpool.max_tx_gas_limit)
                .with_minimum_priority_fee(ctx.config().txpool.minimum_priority_fee)
                .with_additional_tasks(
                    pool_config_overrides
                        .additional_validation_tasks
                        .unwrap_or_else(|| ctx.config().txpool.additional_validation_tasks),
                )
                .build_with_tasks(ctx.task_executor().clone(), blob_store.clone())
                .map(|validator| {
                    let client = validator.client().clone();
                    let op_tx_validator = OpTransactionValidator::new(validator)
                        // In --dev mode we can't require gas fees because we're unable to decode the L1
                        // block info
                        .require_l1_data_gas_fee(!ctx.config().dev.dev)
                        .with_gas_limit_config(gas_limit_config.clone());
                    let root_validator = WorldChainRootValidator::new(client, world_id);

                    WorldChainTransactionValidator::new(
                        op_tx_validator,
                        root_validator,
                        pbh_entrypoint,
                        pbh_signature_aggregator,
                    )
                    .expect("failed to create world chain validator")
                    .with_pbh_admission(pbh_admission_enabled)
                });

        let pool_config = pool_config_overrides.apply(ctx.pool_config());
        let transaction_pool = reth_transaction_pool::Pool::new(
            validator,
            WorldChainOrdering::default(),
            blob_store,
            pool_config.clone(),
        );

        info!(target: "reth::cli", "Transaction pool initialized");
        spawn_maintenance_tasks(ctx, transaction_pool.clone(), &pool_config)?;

        Ok(transaction_pool)
    }
}
