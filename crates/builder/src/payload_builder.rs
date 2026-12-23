use crate::{
    payload_builder_metrics::{
        PayloadBuildAttemptMetrics, PayloadBuildMetrics, PayloadBuildOutcome,
    },
    payload_txns::BestPayloadTxns,
    traits::{
        context::PayloadBuilderCtx,
        context_builder::PayloadBuilderCtxBuilder,
        payload_builder::{FlashblockPayloadBuilder, RevertedPbhJobs, RevertedPbhTransactions},
    },
};
use alloy_eips::Encodable2718;
use evm2::evm::Db;
use op_alloy_consensus::OpTxEnvelope;
use reth_evm::{
    BlockBuilder, BlockExecutorFactory, ConfigureEvm, Database, RecoveredTx,
    database::StateProviderDatabase, execute::BlockBuilderOutcome,
};
use reth_optimism_evm::OpBlockExecutorFactory;
use world_chain_evm::{
    BlockBuilderExt, PayloadBuildStage, WorldChainEvmConfig,
    execution::{bal::CommittedState, basic::FlashblocksBlockBuilder},
    utils::{cache_prestate_from_bundle, estimated_da_size_bytes},
};

use alloy_consensus::{BlockHeader, Header};

use reth_basic_payload_builder::{
    BuildArguments, BuildOutcome, BuildOutcomeKind, MissingPayloadBehaviour, PayloadBuilder,
    PayloadConfig,
};
use reth_node_api::{BuiltPayloadExecutedBlock, PayloadBuilderError};
use reth_payload_primitives::BuildNextEnv;
use tracing::trace;
use world_chain_primitives::access_list::FlashblockAccessList;

use reth_optimism_node::{OpNextBlockEnvAttributes, txpool::OpPooledTx};
use reth_optimism_payload_builder::{
    builder::ExecutionInfo,
    config::OpBuilderConfig,
    payload::{OpBuiltPayload, OpPayloadAttrs, OpPayloadBuilderAttributes},
};
use reth_optimism_primitives::OpPrimitives;
use reth_payload_util::{BestPayloadTransactions, NoopPayloadTransactions, PayloadTransactions};
use reth_provider::{
    BlockExecutionOutput, ChainSpecProvider, ProviderError, StateProvider, StateProviderFactory,
};

use reth_transaction_pool::{BestTransactionsAttributes, TransactionPool};
use std::{fmt::Debug, sync::Arc, time::Instant};
use tracing::span;
use world_chain_chainspec::WorldChainSpec;

/// Flashblocks Payload builder
///
/// A payload builder
#[derive(Debug, Clone)]
pub struct FlashblocksPayloadBuilder<Pool, Client, CtxBuilder> {
    /// The type responsible for creating the evm.
    pub evm_config: WorldChainEvmConfig,
    /// Transaction pool.
    pub pool: Pool,
    /// Node client.
    pub client: Client,
    /// Inner Optimism builder configuration (DA settings, etc.).
    pub builder_config: OpBuilderConfig,
    /// Whether to enable Block Access List (BAL) generation.
    pub bal_enabled: bool,
    /// Context builder for the payload.
    pub ctx_builder: CtxBuilder,
    /// Metrics recorder for the payload build pipeline.
    pub metrics: Arc<PayloadBuildMetrics>,
    /// Rejection state registered by the basic payload generator.
    pub basic_pbh_jobs: RevertedPbhJobs,
}

impl<Pool, Client, CtxBuilder> FlashblocksPayloadBuilder<Pool, Client, CtxBuilder>
where
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec = WorldChainSpec> + Clone,
    Pool: TransactionPool<Transaction: OpPooledTx<Consensus = OpTxEnvelope>>,
    CtxBuilder: PayloadBuilderCtxBuilder<
            Client,
            WorldChainEvmConfig,
            WorldChainSpec,
            PayloadBuilderCtx: PayloadBuilderCtx<Transaction = Pool::Transaction>,
        >,
{
    /// Constructs an Optimism payload from the transactions sent via the
    /// Payload attributes by the sequencer. If the `no_tx_pool` argument is passed in
    /// the payload attributes, the transaction pool will be ignored and the only transactions
    /// included in the payload will be those sent through the attributes.
    ///
    /// Given build arguments including an Optimism client, transaction pool,
    /// and configuration, this function creates a transaction payload. Returns
    /// a result indicating success with the payload or an error in case of failure.    
    fn build_payload<'a, T>(
        &self,
        args: BuildArguments<OpPayloadBuilderAttributes, OpBuiltPayload>,
        best: impl Fn(BestTransactionsAttributes) -> T + Send + Sync + 'a,
        committed_payload: Option<&OpBuiltPayload>,
        reverted_pbh: &RevertedPbhTransactions,
        allow_optional_finalization: bool,
    ) -> Result<(BuildOutcome<OpBuiltPayload>, Option<FlashblockAccessList>), PayloadBuilderError>
    where
        T: PayloadTransactions<Transaction = <Pool as TransactionPool>::Transaction>,
    {
        let BuildArguments {
            config,
            mut cached_reads,
            cancel,
            best_payload,
            execution_cache: _,
            state_root_handle: _,
        } = args;
        self.metrics.increment_attempts();
        let build_started = Instant::now();
        let mut attempt_metrics = PayloadBuildAttemptMetrics::default();

        let ctx = self.ctx_builder.build(
            self.client.clone(),
            self.evm_config.clone(),
            self.builder_config.clone(),
            config,
            &cancel,
            best_payload.clone(),
        );

        let state_provider = self.client.state_by_block_hash(ctx.parent().hash())?;
        let db = StateProviderDatabase::new(state_provider.into_evm_state_provider());
        let db = cached_reads.as_db_mut(db);

        let result = build(
            self.client.clone(),
            best,
            Some(self.pool.clone()),
            db,
            &ctx,
            committed_payload,
            &mut attempt_metrics,
            self.bal_enabled,
            reverted_pbh,
            allow_optional_finalization,
        );

        attempt_metrics.record_stage_duration(PayloadBuildStage::Total, build_started.elapsed());
        match &result {
            Ok((outcome, _)) => {
                self.metrics.record_outcome(payload_build_outcome(outcome));
                if matches!(
                    outcome,
                    BuildOutcomeKind::Better { .. } | BuildOutcomeKind::Freeze(_)
                ) {
                    attempt_metrics.publish(self.metrics.as_ref());
                }
            }
            Err(_) => self.metrics.record_outcome(PayloadBuildOutcome::Error),
        }

        result.map(|(out, access_list)| (out.with_cached_reads(cached_reads), access_list))
    }
}

impl<Pool, Client, CtxBuilder> PayloadBuilder
    for FlashblocksPayloadBuilder<Pool, Client, CtxBuilder>
where
    Client: Clone + StateProviderFactory + ChainSpecProvider<ChainSpec = WorldChainSpec>,
    Pool: TransactionPool<Transaction: OpPooledTx<Consensus = OpTxEnvelope>>,
    CtxBuilder: PayloadBuilderCtxBuilder<
            Client,
            WorldChainEvmConfig,
            WorldChainSpec,
            PayloadBuilderCtx: PayloadBuilderCtx<Transaction = Pool::Transaction>,
        >,
{
    type Attributes = OpPayloadAttrs;
    type BuiltPayload = OpBuiltPayload;

    fn try_build(
        &self,
        args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> Result<BuildOutcome<Self::BuiltPayload>, PayloadBuilderError> {
        let reverted_pbh = self
            .basic_pbh_jobs
            .get(args.config.payload_id())
            .unwrap_or_default();
        let converted_args = convert_build_args(args)?;
        self.build_payload(
            converted_args,
            |attrs| {
                BestPayloadTransactions::new(self.pool.best_transactions_with_attributes(attrs))
            },
            None,
            &reverted_pbh,
            false,
        )
        .map(|(outcome, _access_list)| outcome)
    }

    fn on_missing_payload(
        &self,
        _args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> MissingPayloadBehaviour<Self::BuiltPayload> {
        MissingPayloadBehaviour::AwaitInProgress
    }

    fn build_empty_payload(
        &self,
        config: PayloadConfig<Self::Attributes, Header>,
    ) -> Result<Self::BuiltPayload, PayloadBuilderError> {
        let args = BuildArguments {
            config,
            cached_reads: Default::default(),
            cancel: Default::default(),
            best_payload: None,
            execution_cache: None,
            state_root_handle: None,
        };
        let converted_args = convert_build_args(args)?;
        self.build_payload(
            converted_args,
            |_| NoopPayloadTransactions::<Pool::Transaction>::default(),
            None,
            &RevertedPbhTransactions::default(),
            false,
        )?
        .0
        .into_payload()
        .ok_or_else(|| PayloadBuilderError::MissingPayload)
    }
}

impl<Pool, Client, CtxBuilder> FlashblockPayloadBuilder
    for FlashblocksPayloadBuilder<Pool, Client, CtxBuilder>
where
    Client: Clone + StateProviderFactory + ChainSpecProvider<ChainSpec = WorldChainSpec>,
    Pool: TransactionPool<Transaction: OpPooledTx<Consensus = OpTxEnvelope>>,
    CtxBuilder: PayloadBuilderCtxBuilder<
            Client,
            WorldChainEvmConfig,
            WorldChainSpec,
            PayloadBuilderCtx: PayloadBuilderCtx<Transaction = Pool::Transaction>,
        >,
{
    fn payload_build_metrics(&self) -> Arc<PayloadBuildMetrics> {
        self.metrics.clone()
    }

    fn basic_pbh_jobs(&self) -> RevertedPbhJobs {
        self.basic_pbh_jobs.clone()
    }

    fn try_build_with_precommit(
        &self,
        args: BuildArguments<
            <Self as PayloadBuilder>::Attributes,
            <Self as PayloadBuilder>::BuiltPayload,
        >,
        committed_payload: Option<&<Self as PayloadBuilder>::BuiltPayload>,
        reverted_pbh: &RevertedPbhTransactions,
    ) -> Result<
        (
            BuildOutcome<<Self as PayloadBuilder>::BuiltPayload>,
            Option<FlashblockAccessList>,
        ),
        PayloadBuilderError,
    > {
        let converted_args = convert_build_args(args)?;
        self.build_payload(
            converted_args,
            |attrs| {
                BestPayloadTransactions::new(self.pool.best_transactions_with_attributes(attrs))
            },
            committed_payload,
            reverted_pbh,
            true,
        )
    }
}

/// Converts `BuildArguments` from [`OpPayloadAttrs`] to [`OpPayloadBuilderAttributes`], decoding
/// the RPC transaction bytes into typed transactions.
fn convert_build_args(
    args: BuildArguments<OpPayloadAttrs, OpBuiltPayload>,
) -> Result<BuildArguments<OpPayloadBuilderAttributes, OpBuiltPayload>, PayloadBuilderError> {
    let BuildArguments {
        config,
        cached_reads,
        execution_cache,
        state_root_handle,
        cancel,
        best_payload,
    } = args;
    let parent_hash = config.parent_header.hash();
    let payload_id = config.payload_id;
    let builder_attrs =
        OpPayloadBuilderAttributes::from_rpc_attrs(parent_hash, payload_id, config.attributes.0)
            .map_err(PayloadBuilderError::other)?;
    Ok(BuildArguments {
        config: PayloadConfig {
            parent_header: config.parent_header,
            attributes: builder_attrs,
            payload_id,
            parent_block_info: config.parent_block_info,
        },
        cached_reads,
        execution_cache,
        state_root_handle,
        cancel,
        best_payload,
    })
}

/// Builds the payload on top of the state.
pub fn build<'a, Txs, Ctx, Pool>(
    client: impl StateProviderFactory + Clone,
    best: impl Fn(BestTransactionsAttributes) -> Txs + Send + Sync + 'a,
    pool: Option<Pool>,
    db: impl Database<Error = ProviderError>,
    ctx: &Ctx,
    committed_payload: Option<&OpBuiltPayload>,
    attempt_metrics: &mut PayloadBuildAttemptMetrics,
    bal_enabled: bool,
    reverted_pbh: &RevertedPbhTransactions,
    allow_optional_finalization: bool,
) -> Result<
    (
        BuildOutcomeKind<OpBuiltPayload>,
        Option<FlashblockAccessList>,
    ),
    PayloadBuilderError,
>
where
    Pool: TransactionPool,
    Txs: PayloadTransactions,
    Txs::Transaction: OpPooledTx,
    Ctx: PayloadBuilderCtx<
            Evm = WorldChainEvmConfig,
            Transaction = Txs::Transaction,
            ChainSpec = WorldChainSpec,
        >,
{
    let span = span!(
        tracing::Level::INFO,
        "flashblock_builder",
        id = %ctx.payload_id(),
    );

    let _enter = span.enter();

    let attributes =
        OpNextBlockEnvAttributes::build_next_env(ctx.attributes(), ctx.parent(), ctx.spec())?;

    // Prepare EVM environment.
    let evm_env = ctx
        .evm_config()
        .next_evm_env(ctx.parent(), &attributes)
        .map_err(PayloadBuilderError::other)?;

    let execution_conext = ctx
        .evm_config()
        .context_for_next_block(ctx.parent(), attributes.clone())
        .map_err(PayloadBuilderError::other)?;

    let committed_state =
        CommittedState::try_from(committed_payload).map_err(PayloadBuilderError::other)?;

    let effective_gas_limit = ctx
        .effective_gas_limit()
        .saturating_sub(committed_state.evm_gas_used);

    trace!(
        target: "flashblocks::payload_builder",
        gas_limit = attributes.gas_limit,
        effective_gas_limit,
        committed_gas_used = committed_state.gas_used,
        committed_evm_gas_used = committed_state.evm_gas_used,
        timestamp = ctx.attributes().timestamp(),
        "building new payload"
    );

    let cumulative_uncompressed_bytes: u64 = committed_state
        .transactions
        .iter()
        .map(|(_, tx)| tx.encode_2718_len() as u64)
        .sum();

    let db = cache_prestate_from_bundle(Db::new(db), &committed_state.bundle);
    let factory = OpBlockExecutorFactory::new(Arc::new(ctx.spec().clone()));
    let evm = factory.evm_with_env(db, evm_env);
    let executor = factory.create_executor(evm, execution_conext.clone());
    let (access_list_tx, access_list_rx) = if bal_enabled {
        let (tx, rx) = crossbeam_channel::bounded(1);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let builder = FlashblocksBlockBuilder::new(
        evm_env,
        execution_conext,
        ctx.parent(),
        executor,
        Arc::new(ctx.spec().clone()),
        committed_state.clone(),
        access_list_tx,
    )?;
    build_inner(
        client,
        committed_payload,
        effective_gas_limit,
        best,
        pool,
        ctx,
        builder,
        attempt_metrics,
        &committed_state,
        access_list_rx,
        cumulative_uncompressed_bytes,
        reverted_pbh,
        allow_optional_finalization,
    )
}

fn payload_build_outcome<P>(outcome: &BuildOutcomeKind<P>) -> PayloadBuildOutcome {
    match outcome {
        BuildOutcomeKind::Better { .. } => PayloadBuildOutcome::Better,
        BuildOutcomeKind::Freeze(_) => PayloadBuildOutcome::Freeze,
        BuildOutcomeKind::Aborted { .. } => PayloadBuildOutcome::Aborted,
        BuildOutcomeKind::Cancelled => PayloadBuildOutcome::Cancelled,
    }
}

fn build_inner<'a, Txs, Ctx, Pool>(
    client: impl StateProviderFactory + Clone,
    committed_payload: Option<&OpBuiltPayload>,
    effective_gas_limit: u64,
    best: impl Fn(BestTransactionsAttributes) -> Txs + Send + Sync + 'a,
    pool: Option<Pool>,
    ctx: &Ctx,
    mut builder: FlashblocksBlockBuilder<'_>,
    mut attempt_metrics: &mut PayloadBuildAttemptMetrics,
    committed_state: &CommittedState,
    access_list_rx: Option<crossbeam_channel::Receiver<FlashblockAccessList>>,
    mut cumulative_uncompressed_bytes: u64,
    reverted_pbh: &RevertedPbhTransactions,
    allow_optional_finalization: bool,
) -> Result<
    (
        BuildOutcomeKind<OpBuiltPayload>,
        Option<FlashblockAccessList>,
    ),
    PayloadBuilderError,
>
where
    Pool: TransactionPool,
    Txs: PayloadTransactions,
    Txs::Transaction: OpPooledTx,
    Ctx: PayloadBuilderCtx<
            Evm = WorldChainEvmConfig,
            Transaction = Txs::Transaction,
            ChainSpec = WorldChainSpec,
        >,
{
    // Only execute the sequencer transactions on the first payload. The sequencer transactions
    // will already be in the [`BundleState`] at this point if the `best_payload` is set.
    let mut info = if committed_payload.is_none() {
        let pre_execution_changes_started = Instant::now();
        let pre_execution_changes_result = builder.apply_pre_execution_changes();
        attempt_metrics.record_stage_duration(
            PayloadBuildStage::PreExecutionChanges,
            pre_execution_changes_started.elapsed(),
        );
        pre_execution_changes_result?;

        // 4. Execute the sequencer transactions after the block-level pre-execution changes.
        let sequencer_tx_execution_started = Instant::now();
        let sequencer_transactions_uncompressed_size: u64 = ctx
            .attributes()
            .transactions
            .iter()
            .map(|tx| tx.1.encode_2718_len() as u64)
            .sum();
        cumulative_uncompressed_bytes = sequencer_transactions_uncompressed_size;
        let sequencer_tx_execution_result = ctx
            .execute_sequencer_transactions(&mut builder)
            .map_err(PayloadBuilderError::other);
        attempt_metrics.record_stage_duration(
            PayloadBuildStage::SequencerTxExecution,
            sequencer_tx_execution_started.elapsed(),
        );
        sequencer_tx_execution_result?
    } else {
        committed_payload.map_or(ExecutionInfo::default(), |p| ExecutionInfo {
            total_fees: p.fees(),
            cumulative_gas_used: p.block().gas_used(),
            // `effective_gas_limit` already excludes committed pre-refund gas, so this tracks only
            // new transactions executed in the continuation build.
            cumulative_evm_gas_used: 0,
            cumulative_da_bytes_used: committed_state
                .transactions_iter()
                .filter(|tx| !tx.tx().is_deposit())
                .map(estimated_da_size_bytes)
                .sum(),
            cumulative_uncompressed_bytes: committed_state
                .transactions_iter()
                .map(|tx| tx.tx().encode_2718_len() as u64)
                .sum(),
        })
    };

    // 5. Execute transactions from the tx-pool, draining any transactions seen in previous
    // flashblocks
    if let Some(pool) = pool
        && !ctx.attributes().no_tx_pool
    {
        let txpool_fetch_started = Instant::now();
        let best_txs = best(ctx.best_transaction_attributes(builder.evm_env()));
        let mut best_txns = BestPayloadTxns::new(best_txs).with_committed(committed_state);
        attempt_metrics.record_stage_duration(
            PayloadBuildStage::TxPoolFetch,
            txpool_fetch_started.elapsed(),
        );

        let tx_execution_started = Instant::now();
        let tx_execution_result = ctx.execute_best_transactions(
            pool,
            &mut info,
            &mut builder,
            best_txns.guard(),
            attempt_metrics,
            effective_gas_limit,
            cumulative_uncompressed_bytes,
            reverted_pbh,
            committed_payload.map(|payload| payload.block().hash()),
            allow_optional_finalization,
        );
        attempt_metrics.record_stage_duration(
            PayloadBuildStage::BestTxExecution,
            tx_execution_started.elapsed(),
        );

        if tx_execution_result?.is_some() {
            trace!(target: "flashblocks::payload_builder", "payload build cancelled");
            if let Some(best_payload) = committed_payload {
                // we can return the previous best payload since we didn't include any new txs
                return Ok((BuildOutcomeKind::Freeze(best_payload.clone()), None));
            } else {
                return Err(PayloadBuilderError::MissingPayload);
            }
        }

        // check if the new payload is even more valuable
        if !(allow_optional_finalization && ctx.is_finalization_requested())
            && !ctx.is_better_payload(info.total_fees)
        {
            // can skip building the block
            return Ok((
                BuildOutcomeKind::Aborted {
                    fees: info.total_fees,
                },
                None,
            ));
        }
    }

    // 6. Build the block
    let state_provider = client.state_by_block_hash(ctx.parent().hash())?;
    let finalize_started = Instant::now();
    let finalize_result = builder.finish_with_bundle(state_provider.as_ref(), &mut attempt_metrics);
    attempt_metrics.record_stage_duration(PayloadBuildStage::Finalize, finalize_started.elapsed());
    let (build_outcome, bundle) = finalize_result?;

    // 7. Seal the block
    let BlockBuilderOutcome {
        execution_result,
        block,
        hashed_state,
        trie_updates,
        ..
    } = build_outcome;

    let sealed_block = Arc::new(block.sealed_block().clone());

    let execution_outcome = BlockExecutionOutput {
        state: bundle,
        result: execution_result,
    };

    // create the executed block data
    let executed_block: BuiltPayloadExecutedBlock<OpPrimitives> = BuiltPayloadExecutedBlock {
        recovered_block: Arc::new(block),
        execution_output: Arc::new(execution_outcome.clone()),
        hashed_state: Arc::new(hashed_state),
        trie_updates: Arc::new(trie_updates),
    };

    let payload = OpBuiltPayload::new(
        ctx.payload_id(),
        sealed_block,
        info.total_fees,
        Some(executed_block),
    );

    let access_list = if let Some(access_list_rx) = access_list_rx {
        Some(access_list_rx.recv().map_err(PayloadBuilderError::other)?)
    } else {
        None
    };

    if ctx.attributes().no_tx_pool {
        // if `no_tx_pool` is set only transactions from the payload attributes will be included
        // in the payload. In other words, the payload is deterministic and we can
        // freeze it once we've successfully built it.
        Ok((BuildOutcomeKind::Freeze(payload), access_list))
    } else {
        // always better since we are re-using built payloads
        Ok((BuildOutcomeKind::Better { payload }, access_list))
    }
}
