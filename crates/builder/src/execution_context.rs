use crate::{
    payload_builder_metrics::{PayloadBuildRejectionReason, PayloadBuildTaskOutcome},
    traits::{
        context::PayloadBuilderCtx, context_builder::PayloadBuilderCtxBuilder,
        payload_builder::RevertedPbhTransactions,
    },
};
use alloy_consensus::{Block, SignableTransaction, Transaction, transaction::SignerRecoverable};
use alloy_eips::{Encodable2718, Typed2718};
use alloy_network::TransactionBuilder;
use alloy_primitives::{Address, B256, U256};
use eyre::eyre::eyre;
use op_alloy_consensus::EIP1559ParamError;
use op_alloy_rpc_types::OpTransactionRequest;

use crate::signing_deadline::SigningDeadlines;
use alloy_rpc_types_engine::PayloadId;
use op_evm2::{L1BlockInfo, constants::L1_BLOCK_CONTRACT};
use reth_basic_payload_builder::PayloadConfig;
use reth_evm::{
    BlockBuilder, BlockExecutionError, BlockExecutor, BlockValidationError, CommitChanges,
    ConfigureEvm, Database, Evm, EvmEnv,
};
use reth_node_api::PayloadBuilderError;
use reth_optimism_evm::{OpEvmEnv, OpRethEvmTypes};
use reth_optimism_forks::OpHardforks;
use reth_optimism_node::{
    OpBuiltPayload, OpNextBlockEnvAttributes, OpPayloadBuilderAttributes,
    txpool::estimated_da_size::DataAvailabilitySized,
};
use reth_optimism_payload_builder::{
    builder::{ExecutionInfo, OpPayloadBuilderCtx},
    config::OpBuilderConfig,
};
use reth_optimism_primitives::OpTransactionSigned;
use reth_payload_primitives::BuildNextEnv;
use reth_payload_util::PayloadTransactions;
use reth_primitives_traits::{HeaderTy, Recovered, SealedHeader};
use reth_provider::{BlockReaderIdExt, ChainSpecProvider, StateProviderFactory};
use reth_tasks::CancelOnDrop;
use reth_transaction_pool::{BestTransactionsAttributes, PoolTransaction, TransactionPool};
use semaphore_rs::Field;
use std::{collections::HashSet, fmt::Debug, sync::Arc, time::Instant};
use tracing::{error, trace};
use world_chain_chainspec::WorldChainSpec;
use world_chain_evm::{WorldChainEvmConfig, utils::estimated_da_size_bytes};
use world_chain_pool::{
    bindings::IPBHEntryPoint::spendNullifierHashesCall,
    tx::{WorldChainPoolTransaction, WorldChainPooledTransaction},
};
use world_chain_signer::PbhWallet;

#[cfg(test)]
mod tests;

/// Container type that holds all necessities to build a new payload.
#[derive(Debug, Clone)]
pub struct WorldChainPayloadBuilderCtx<Client: ChainSpecProvider> {
    pub inner: Arc<OpPayloadBuilderCtx<WorldChainEvmConfig>>,
    pub verified_blockspace_capacity: u8,
    pub pbh_entry_point: Address,
    pub pbh_signature_aggregator: Address,
    pub client: Client,
    pub builder_wallet: Option<PbhWallet>,
    pub signing_deadline: Option<Instant>,
    pub block_uncompressed_size_limit: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct WorldChainPayloadBuilderCtxBuilder {
    pub verified_blockspace_capacity: u8,
    pub pbh_entry_point: Address,
    pub pbh_signature_aggregator: Address,
    pub builder_wallet: Option<PbhWallet>,
    pub signing_deadlines: Option<SigningDeadlines>,
    pub block_uncompressed_size_limit: Option<u64>,
}

impl<Client> WorldChainPayloadBuilderCtx<Client>
where
    Client: StateProviderFactory
        + BlockReaderIdExt<Block = Block<OpTransactionSigned>>
        + ChainSpecProvider<ChainSpec = WorldChainSpec>
        + Clone,
{
    /// After computing the execution result and state we can commit changes to the database
    fn commit_changes(
        &self,
        info: &mut ExecutionInfo,
        base_fee: u64,
        gas_used: u64,
        evm_gas_used: u64,
        tx_da_size: u64,
        tx: Recovered<OpTransactionSigned>,
    ) {
        // add gas used by the transaction to cumulative gas used, before creating the
        // receipt
        info.cumulative_gas_used += gas_used;

        info.cumulative_evm_gas_used += evm_gas_used;
        info.cumulative_da_bytes_used += tx_da_size;

        // update add to total fees
        let miner_fee = tx
            .effective_tip_per_gas(base_fee)
            .expect("fee is always valid; execution succeeded");
        info.total_fees += U256::from(miner_fee) * U256::from(gas_used);
    }
}

impl<Client> PayloadBuilderCtx for WorldChainPayloadBuilderCtx<Client>
where
    Client: StateProviderFactory
        + BlockReaderIdExt<Block = Block<OpTransactionSigned>>
        + ChainSpecProvider<ChainSpec = WorldChainSpec>
        + Clone,
{
    type Evm = WorldChainEvmConfig;
    type ChainSpec = <Client as ChainSpecProvider>::ChainSpec;
    type Transaction = WorldChainPooledTransaction;

    fn evm_config(&self) -> &Self::Evm {
        &self.inner.evm_config
    }

    fn spec(&self) -> &Self::ChainSpec {
        // TODO: Replace this is `self.inner.spec()` once PayloadBuilderCtx is implemented for
        // inner
        self.inner.chain_spec.as_ref()
    }

    fn builder_config(&self) -> &OpBuilderConfig {
        &self.inner.builder_config
    }

    fn evm_env(&self) -> Result<OpEvmEnv, EIP1559ParamError> {
        self.inner.evm_config.evm_env(self.parent())
    }

    fn parent(&self) -> &SealedHeader {
        self.inner.parent()
    }

    fn attributes(&self) -> &OpPayloadBuilderAttributes {
        self.inner.attributes()
    }

    fn best_transaction_attributes(&self, block_env: &OpEvmEnv) -> BestTransactionsAttributes {
        self.inner.best_transaction_attributes(block_env)
    }

    fn payload_id(&self) -> PayloadId {
        self.inner.payload_id()
    }

    fn is_better_payload(&self, total_fees: U256) -> bool {
        self.inner.is_better_payload(total_fees)
    }

    fn block_builder<'a, DB: Database + 'a>(
        &'a self,
        db: DB,
    ) -> Result<
        impl BlockBuilder<Primitives = <Self::Evm as ConfigureEvm>::Primitives> + 'a,
        PayloadBuilderError,
    > {
        let attributes = OpNextBlockEnvAttributes::build_next_env(
            self.inner.attributes(),
            self.inner.parent(),
            self.spec(),
        )?;
        self.inner
            .evm_config
            .builder_for_next_block(db, self.inner.parent(), attributes)
            .map_err(PayloadBuilderError::other)
    }

    fn execute_sequencer_transactions(
        &self,
        builder: &mut impl BlockBuilder<Primitives = <Self::Evm as ConfigureEvm>::Primitives>,
    ) -> Result<ExecutionInfo, PayloadBuilderError> {
        self.inner.execute_sequencer_transactions(builder, None)
    }

    /// Executes the given best transactions and updates the execution info.
    ///
    /// Returns `Ok(Some(())` if the job was cancelled.
    fn execute_best_transactions<Pool, Txs, Builder>(
        &self,
        pool: Pool,
        info: &mut ExecutionInfo,
        builder: &mut Builder,
        mut best_txs: Txs,
        attempt_metrics: &mut crate::payload_builder_metrics::PayloadBuildAttemptMetrics,
        mut effective_gas_limit: u64,
        mut cumulative_uncompressed_bytes: u64,
        reverted_pbh: &RevertedPbhTransactions,
        committed_prefix: Option<B256>,
    ) -> Result<Option<()>, PayloadBuilderError>
    where
        Pool: TransactionPool,
        Builder: BlockBuilder<
                Primitives = <Self::Evm as ConfigureEvm>::Primitives,
                EvmEnv = OpEvmEnv,
                Executor: BlockExecutor<Evm: Evm<EvmTypes = OpRethEvmTypes>>,
            >,
        Txs: PayloadTransactions<
            Transaction: WorldChainPoolTransaction<Consensus = OpTransactionSigned>,
        >,
    {
        let block_da_limit = self.inner.builder_config.da_config.max_da_block_size();
        let tx_da_limit = self.inner.builder_config.da_config.max_da_tx_size();
        let base_fee = builder.evm_env().block_base_fee();
        let da_footprint_gas_scalar = if self
            .spec()
            .is_jovian_active_at_timestamp(self.attributes().timestamp)
        {
            let db = builder.evm_mut().state_db_mut();
            Some(
                L1BlockInfo::fetch_da_footprint_gas_scalar(|slot| {
                    db.get_storage(&L1_BLOCK_CONTRACT, &slot)
                })
                .map_err(PayloadBuilderError::other)?,
            )
        } else {
            None
        };
        let mut transactions_considered = 0;
        let mut transactions_executed = 0;
        let mut invalid_txs = vec![];
        let verified_capacity = u64::from(self.verified_blockspace_capacity);
        let verified_gas_limit = (verified_capacity * effective_gas_limit) / 100;
        // Discarded work belongs to the entire job, before subtracting committed gas.
        let discarded_work_limit = (verified_capacity * self.effective_gas_limit()) / 100;

        let mut spent_nullifier_hashes = HashSet::new();
        while let Some(pooled_tx) = best_txs.next(()) {
            transactions_considered += 1;
            let tx_da_size = pooled_tx.estimated_da_size();
            let tx = pooled_tx.clone().into_consensus();
            let tx_uncompressed_size = tx.encode_2718_len() as u64;
            attempt_metrics.record_transaction_size_bytes(tx_uncompressed_size);
            attempt_metrics.record_transaction_da_size_bytes(tx_da_size);
            // Note: `cumulative_uncompressed_bytes` is only advanced once a transaction is actually
            // committed to the block (see after `commit_changes` below). It must not be mutated for
            // transactions that are merely considered, otherwise rejected / skipped transactions
            // (e.g. a just-mined tx that the pool has not yet dropped and that fails with
            // nonce-too-low) would permanently inflate the running total and cause otherwise-fitting
            // transactions to be spuriously rejected against the limit.
            let is_uncompressed_block_full =
                if let Some(block_uncompressed_size_limit) = self.block_uncompressed_size_limit {
                    let result = cumulative_uncompressed_bytes + tx_uncompressed_size
                        > block_uncompressed_size_limit;
                    if result {
                        tracing::warn!(
                            "we've reached block uncompressed size limit - rejecting tx: {:?}",
                            tx
                        );
                    }
                    result
                } else {
                    false
                };

            if is_uncompressed_block_full {
                attempt_metrics.increment_rejection(PayloadBuildRejectionReason::UncompressedSize);
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            if info.is_tx_over_limits(
                tx_da_size,
                effective_gas_limit,
                tx_da_limit,
                block_da_limit,
                tx.gas_limit(),
                da_footprint_gas_scalar,
                tx_uncompressed_size,
                self.block_uncompressed_size_limit,
            ) {
                attempt_metrics.increment_rejection(PayloadBuildRejectionReason::OverLimits);
                // we can't fit this transaction into the block, so we need to mark it as
                // invalid which also removes all dependent transaction from
                // the iterator before we can continue
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            // A sequencer's block should never contain blob or deposit transactions from the pool.
            if tx.is_eip4844() || tx.is_deposit() {
                attempt_metrics.increment_rejection(PayloadBuildRejectionReason::BlobOrDeposit);
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            // check if the job was cancelled, if so we can exit early
            if self.inner.cancel.is_cancelled() {
                return Ok(Some(()));
            }

            let pbh = if let Some(payloads) = pooled_tx.pbh_payload().filter(|p| !p.is_empty()) {
                if reverted_pbh.excludes(pooled_tx.hash(), committed_prefix, discarded_work_limit) {
                    best_txs.mark_invalid(tx.signer(), tx.nonce());
                    continue;
                }
                let mut spend_gas = COLD_SSTORE_GAS * payloads.len() as u64;
                if spent_nullifier_hashes.is_empty() {
                    spend_gas += FIXED_GAS;
                }
                let tx_gas = info.cumulative_gas_used.saturating_add(tx.gas_limit());
                let Some(limit_after_spend) = effective_gas_limit
                    .checked_sub(spend_gas)
                    .filter(|limit| tx_gas <= verified_gas_limit.min(*limit))
                else {
                    attempt_metrics
                        .increment_rejection(PayloadBuildRejectionReason::VerifiedGasLimit);
                    best_txs.mark_invalid(tx.signer(), tx.nonce());
                    continue;
                };

                if payloads
                    .iter()
                    .any(|payload| spent_nullifier_hashes.contains(&payload.nullifier_hash))
                {
                    attempt_metrics
                        .increment_rejection(PayloadBuildRejectionReason::DuplicateNullifier);
                    best_txs.mark_invalid(tx.signer(), tx.nonce());
                    invalid_txs.push(*pooled_tx.hash());
                    continue;
                }
                Some((payloads, limit_after_spend))
            } else {
                None
            };

            let tx_execution_started = Instant::now();
            let mut discarded_gas = 0;

            let execution_result =
                builder.execute_transaction_with_commit_condition(tx.clone(), |result, _| {
                    if pbh.is_none() || result.is_success() {
                        CommitChanges::Yes
                    } else {
                        discarded_gas = result
                            .total_gas_spent
                            .max(result.floor_gas)
                            .saturating_add(result.ext.post_exec_refund);
                        CommitChanges::No
                    }
                });
            attempt_metrics.record_transaction_execution_duration(tx_execution_started.elapsed());
            let gas_used = match execution_result {
                Ok(Some(res)) => {
                    if let Some((payloads, limit_after_spend)) = pbh {
                        spent_nullifier_hashes
                            .extend(payloads.iter().map(|payload| payload.nullifier_hash));
                        effective_gas_limit = limit_after_spend;
                    }
                    res
                }
                Ok(None) => {
                    reverted_pbh.record(*pooled_tx.hash(), committed_prefix, discarded_gas);
                    attempt_metrics.increment_rejection(PayloadBuildRejectionReason::RevertedPbh);
                    best_txs.mark_invalid(tx.signer(), tx.nonce());
                    continue;
                }
                Err(err) => {
                    match err {
                        BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                            error,
                            ..
                        }) => {
                            if error.is_nonce_too_low() {
                                attempt_metrics
                                    .increment_rejection(PayloadBuildRejectionReason::NonceTooLow);
                                // if the nonce is too low, we can skip this transaction
                                trace!(target: "payload_builder", %error, ?tx, "skipping nonce too low transaction");
                            } else {
                                attempt_metrics.increment_rejection(
                                    PayloadBuildRejectionReason::InvalidDescendant,
                                );
                                // if the transaction is invalid, we can skip it and all of its
                                // descendants
                                trace!(target: "payload_builder", %error, ?tx, "skipping invalid transaction and its descendants");
                                best_txs.mark_invalid(tx.signer(), tx.nonce());
                            }

                            continue;
                        }

                        err => {
                            // this is an error that we should treat as fatal for this attempt
                            return Err(PayloadBuilderError::EvmExecutionError(Box::new(err)));
                        }
                    }
                }
            };

            let evm_gas_used = gas_used.regular_gas_used();
            let gas_used = gas_used.tx_gas_used();
            attempt_metrics.record_transaction_gas_used(gas_used);
            transactions_executed += 1;
            self.commit_changes(info, base_fee, gas_used, evm_gas_used, tx_da_size, tx);
            // Only count bytes for transactions that made it into the block, mirroring how gas and
            // DA usage are accumulated in `commit_changes`.
            cumulative_uncompressed_bytes += tx_uncompressed_size;
        }

        if !spent_nullifier_hashes.is_empty() {
            let spend_nullifiers_started = Instant::now();
            attempt_metrics.increment_spend_nullifiers_attempts();
            attempt_metrics.record_spend_nullifiers_count(spent_nullifier_hashes.len() as u64);
            let evm_env = *builder.evm_env();
            let tx = spend_nullifiers_tx(self, builder.evm_mut(), &evm_env, spent_nullifier_hashes).map_err(
                |e| {
                    attempt_metrics
                        .record_spend_nullifiers_duration(spend_nullifiers_started.elapsed());
                    attempt_metrics
                        .record_spend_nullifiers_outcome(PayloadBuildTaskOutcome::Failure);
                    error!(target: "payload_builder", %e, "failed to build spend nullifiers transaction");
                    PayloadBuilderError::Other(e.into())
                },
            )?;

            // Try to execute the builder tx. In the event that execution fails due to
            // insufficient funds, continue with the built payload. This ensures that
            // PBH transactions still receive priority inclusion, even if the PBH nullifier
            // is not spent rather than sitting in the default execution client's mempool.
            match builder.execute_transaction(tx.clone()) {
                Ok(gas_used) => {
                    let evm_gas_used = gas_used.regular_gas_used();
                    let gas_used = gas_used.tx_gas_used();
                    let tx_da_size = estimated_da_size_bytes(&tx);
                    self.commit_changes(info, base_fee, gas_used, evm_gas_used, tx_da_size, tx);
                    attempt_metrics
                        .record_spend_nullifiers_outcome(PayloadBuildTaskOutcome::Success);
                }
                Err(e) => {
                    attempt_metrics
                        .record_spend_nullifiers_outcome(PayloadBuildTaskOutcome::Failure);
                    error!(target: "payload_builder", %e, "spend nullifiers transaction failed")
                }
            }
            attempt_metrics.record_spend_nullifiers_duration(spend_nullifiers_started.elapsed());
        }

        let invalid_transactions_removed = invalid_txs.len() as u64;
        if !invalid_txs.is_empty() {
            pool.remove_transactions(invalid_txs);
        }

        attempt_metrics.record_transactions_considered_per_build(transactions_considered);
        attempt_metrics.record_transactions_executed_per_build(transactions_executed);
        attempt_metrics.record_invalid_transactions_removed_per_build(invalid_transactions_removed);

        Ok(None)
    }
}

impl<Provider> PayloadBuilderCtxBuilder<Provider, WorldChainEvmConfig, WorldChainSpec>
    for WorldChainPayloadBuilderCtxBuilder
where
    Provider: StateProviderFactory
        + ChainSpecProvider<ChainSpec = WorldChainSpec>
        + Send
        + Sync
        + BlockReaderIdExt<Block = Block<OpTransactionSigned>>
        + Clone,
{
    type PayloadBuilderCtx = WorldChainPayloadBuilderCtx<Provider>;

    fn build(
        &self,
        provider: Provider,
        evm_config: WorldChainEvmConfig,
        builder_config: OpBuilderConfig,
        config: PayloadConfig<
            OpPayloadBuilderAttributes,
            HeaderTy<<WorldChainEvmConfig as ConfigureEvm>::Primitives>,
        >,
        cancel: &CancelOnDrop,
        best_payload: Option<OpBuiltPayload>,
    ) -> Self::PayloadBuilderCtx
    where
        Self: Sized,
    {
        let signing_deadline = self
            .signing_deadlines
            .as_ref()
            .and_then(|budgets| budgets.get(config.payload_id));
        let inner = OpPayloadBuilderCtx {
            evm_config,
            builder_config,
            chain_spec: provider.chain_spec(),
            config,
            cancel: cancel.clone(),
            best_payload,
        };

        WorldChainPayloadBuilderCtx {
            inner: Arc::new(inner),
            client: provider.clone(),
            verified_blockspace_capacity: self.verified_blockspace_capacity,
            pbh_entry_point: self.pbh_entry_point,
            pbh_signature_aggregator: self.pbh_signature_aggregator,
            builder_wallet: self.builder_wallet.clone(),
            signing_deadline,
            block_uncompressed_size_limit: self.block_uncompressed_size_limit,
        }
    }
}

pub const COLD_SSTORE_GAS: u64 = 20000;
pub const FIXED_GAS: u64 = 100_000;

pub const fn dyn_gas_limit(len: u64) -> u64 {
    FIXED_GAS + len * COLD_SSTORE_GAS
}

pub fn spend_nullifiers_tx<EVM, Client>(
    ctx: &WorldChainPayloadBuilderCtx<Client>,
    evm: &mut EVM,
    evm_env: &OpEvmEnv,
    nullifier_hashes: HashSet<Field>,
) -> eyre::Result<Recovered<OpTransactionSigned>>
where
    Client: StateProviderFactory
        + ChainSpecProvider<ChainSpec = WorldChainSpec>
        + Send
        + Sync
        + BlockReaderIdExt<Block = Block<OpTransactionSigned>>
        + Clone,
    EVM: Evm,
{
    let wallet = ctx
        .builder_wallet
        .as_ref()
        .ok_or_else(|| eyre!("PBH transaction signing requires a configured signer"))?;
    let nonce = evm
        .account_info(&wallet.address())?
        .unwrap_or_default()
        .nonce;

    let base_fee = evm_env.block_base_fee();
    let mut tx = OpTransactionRequest::default()
        .nonce(nonce)
        .gas_limit(dyn_gas_limit(nullifier_hashes.len() as u64))
        .max_priority_fee_per_gas(base_fee.into())
        .max_fee_per_gas(base_fee.into())
        .with_chain_id(evm_env.chain_id())
        .with_call(&spendNullifierHashesCall {
            _nullifierHashes: nullifier_hashes.into_iter().collect(),
        })
        .to(ctx.pbh_entry_point)
        .build_typed_tx()
        .map_err(|e| eyre!("{:?}", e))?;

    let op_alloy_consensus::OpTypedTransaction::Eip1559(ref mut transaction) = tx else {
        return Err(eyre!("PBH nullifier spending requires type 2"));
    };
    let signature = wallet.sign(transaction, ctx.signing_deadline, || {
        ctx.inner.cancel.is_cancelled()
    })?;
    let signed: OpTransactionSigned = tx.into_signed(signature).into();
    Ok(signed.try_into_recovered_unchecked()?)
}
