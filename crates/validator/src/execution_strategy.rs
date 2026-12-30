use std::{io::Error, sync::Arc, time::Instant};

use alloy_consensus::{Header, Transaction};
use alloy_eip7928::BlockAccessIndex;
use alloy_primitives::{Address, B256, U256};
use alloy_rpc_types_engine::PayloadId;
use evm2::{
    block::BundleState,
    bytecode::Bytecode,
    evm::{AccountInfo, Bal, Cache, CacheDB, Db, DbResult, DynDatabase, EmptyDB},
};
use op_evm2::OpBlockExecutionError;
use rayon::prelude::*;
use reth_evm::{
    BlockAssemblerInput, BlockBuilder, BlockExecutionError, BlockExecutor, BlockExecutorFactory,
    ConfigureEvm, EvmEnv, EvmEnvFor, database::StateProviderDatabase,
};
use reth_node_api::BuiltPayloadExecutedBlock;
use reth_optimism_evm::{
    OpBlockAssembler, OpBlockExecutionCtx, OpBlockExecutorFactory, OpTransactionResultWithState,
    OpTxEnv,
};
use reth_optimism_node::OpBuiltPayload;
use reth_optimism_primitives::{OpPrimitives, OpTransactionSigned};
use reth_primitives_traits::{Recovered, RecoveredBlock, SealedHeader};
use reth_provider::{BlockExecutionOutput, StateProvider, StateProviderFactory};
use reth_trie_common::{HashedPostState, KeccakKeyHasher, updates::TrieUpdates};
use tracing::error;
use world_chain_primitives::{
    access_list::{FlashblockAccessList, FlashblockAccessListData, access_list_hash},
    primitives::ExecutionPayloadFlashblockDeltaV1,
};

use crate::{
    flashblock_validation_metrics::FlashblockValidationAttemptMetrics,
    state_root_strategy::{StateRootHandle, StateRootStrategy},
    validator::decode_transactions_with_indices,
};
use reth_optimism_forks::OpHardforks;
use world_chain_chainspec::WorldChainSpec;
use world_chain_evm::{
    PayloadBuildStage, WorldChainEvmConfig,
    execution::{
        bal::{BalExecutorError, BalValidationError, CommittedState, record_op_l1_block_bal_reads},
        basic::FlashblocksBlockBuilder,
    },
    utils::{cache_prestate_from_bundle, extend_flashblock_bundle},
};

struct BalWorkerOutput {
    index: u64,
    transaction: Recovered<OpTransactionSigned>,
    result: OpTransactionResultWithState<OpTxEnv>,
}

/// Reads the committed Flashblock prefix without copying it into each worker's cache.
struct BalPrefix<'a, DB> {
    cache: &'a Cache,
    parent: DB,
}

impl<DB: DynDatabase> DynDatabase for BalPrefix<'_, DB> {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        match self.cache.accounts.get(address) {
            Some(account) => Ok(account.clone()),
            None => self.parent.get_account(address),
        }
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
        match self.cache.contracts.get(code_hash) {
            Some(code) => Ok(code.clone()),
            None => self.parent.get_code_by_hash(code_hash),
        }
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
        if let Some(storage) = self.cache.storage.get(address) {
            if let Some(value) = storage.slots.get(key) {
                return Ok(*value);
            }
            if storage.wiped {
                return Ok(U256::ZERO);
            }
        }
        if self
            .cache
            .accounts
            .get(address)
            .is_some_and(Option::is_none)
        {
            return Ok(U256::ZERO);
        }
        self.parent.get_storage(address, key)
    }

    fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
        self.parent.get_block_hash(number)
    }
}

/// Result of computing the state root from a bundle state.
pub struct StateRootResult {
    pub state_root: B256,
    pub trie_updates: TrieUpdates,
    pub hashed_state: HashedPostState,
}

/// Context passed to an [`ExecutionStrategy`] for each flashblock.
pub struct ValidationCtx<'a, Evm: ConfigureEvm, S: StateRootStrategy> {
    pub parent: &'a SealedHeader<Header>,
    pub attempt_metrics: &'a mut FlashblockValidationAttemptMetrics,
    pub chain_spec: Arc<WorldChainSpec>,
    pub evm_env: EvmEnvFor<Evm>,
    pub execution_context: OpBlockExecutionCtx,
    /// State root strategy for this flashblock execution.
    pub state_root_strategy: S,
}

/// Strategy for executing flashblock diff transactions.
///
/// The `S` parameter is the [`StateRootStrategy`] paired with this execution
/// strategy via [`FlashblockTypes`].
pub trait ExecutionStrategy<Evm: ConfigureEvm, S: StateRootStrategy>: Send + Sync {
    fn execute(
        &self,
        ctx: ValidationCtx<'_, Evm, S>,
        client: impl StateProviderFactory + Clone + Sync + 'static,
        diff: ExecutionPayloadFlashblockDeltaV1,
        committed_state: CommittedState,
        payload_id: PayloadId,
    ) -> Result<OpBuiltPayload, BalExecutorError>;
}

/// BAL execution strategy: parallel transaction execution with an external state root handle.
pub struct FlashblocksBalExecutionStrategy;

impl<S: StateRootStrategy> ExecutionStrategy<WorldChainEvmConfig, S>
    for FlashblocksBalExecutionStrategy
{
    fn execute(
        &self,
        ctx: ValidationCtx<'_, WorldChainEvmConfig, S>,
        client: impl StateProviderFactory + Clone + Sync + 'static,
        diff: ExecutionPayloadFlashblockDeltaV1,
        committed_state: CommittedState,
        payload_id: PayloadId,
    ) -> Result<OpBuiltPayload, BalExecutorError> {
        BalBlockValidator::new(ctx).execute_block(client, diff, committed_state, payload_id)
    }
}

/// Validator for BAL-backed flashblock execution.
struct BalBlockValidator<'a, S: StateRootStrategy> {
    ctx: ValidationCtx<'a, WorldChainEvmConfig, S>,
}

impl<'a, S: StateRootStrategy> BalBlockValidator<'a, S> {
    fn new(ctx: ValidationCtx<'a, WorldChainEvmConfig, S>) -> Self {
        Self { ctx }
    }

    fn executor_factory(&self) -> OpBlockExecutorFactory {
        OpBlockExecutorFactory::new(self.ctx.chain_spec.clone())
    }

    fn validate_min_tx_index(
        &self,
        min_tx_index: u64,
        transactions_offset: u64,
        committed_state: &CommittedState,
    ) -> Result<(), BalExecutorError> {
        let expected_min_tx_index = if committed_state.is_first {
            0
        } else {
            transactions_offset
        };

        if min_tx_index != expected_min_tx_index {
            return Err(BalValidationError::BalIndexMismatch {
                index: "min",
                expected: expected_min_tx_index,
                got: min_tx_index,
            }
            .boxed()
            .into());
        }

        Ok(())
    }

    fn validate_max_tx_index(
        &self,
        max_tx_index: u64,
        transactions_offset: u64,
        transactions: &[(u64, Recovered<OpTransactionSigned>)],
    ) -> Result<(), BalExecutorError> {
        let expected_max_tx_index = transactions
            .last()
            .map(|(index, _)| index + 1)
            .unwrap_or(transactions_offset);

        if max_tx_index != expected_max_tx_index {
            return Err(BalValidationError::BalIndexMismatch {
                index: "max",
                expected: expected_max_tx_index,
                got: max_tx_index,
            }
            .boxed()
            .into());
        }

        Ok(())
    }

    fn execute_workers<C>(
        &mut self,
        client: &C,
        parent_hash: B256,
        transactions: &[(u64, Recovered<OpTransactionSigned>)],
        received_bal: Arc<Bal>,
        committed_bundle: &BundleState,
    ) -> Result<Vec<BalWorkerOutput>, BalExecutorError>
    where
        C: StateProviderFactory + Clone + Sync + 'static,
    {
        let spec = self.ctx.chain_spec.clone();
        let execution_context = self.ctx.execution_context.clone();
        let evm_env = self.ctx.evm_env;
        let prefix = cache_prestate_from_bundle(EmptyDB::default(), committed_bundle).cache;

        let txs_execution_started = Instant::now();
        let mut worker_outputs = transactions
            .to_vec()
            .into_par_iter()
            .map_init(
                || client.state_by_block_hash(parent_hash),
                |state_provider, (index, tx)| {
                    let state_provider = state_provider.as_ref().map_err(|err| {
                        BalExecutorError::other(Error::other(format!(
                            "failed to create worker state provider: {err}"
                        )))
                    })?;

                    let db = Db::new(StateProviderDatabase::new(
                        state_provider.as_ref().into_evm_state_provider(),
                    ));
                    let worker_state = CacheDB::new(BalPrefix {
                        cache: &prefix,
                        parent: db,
                    });
                    let factory = OpBlockExecutorFactory::new(spec.clone());
                    let evm = factory.evm_with_env(worker_state, evm_env);
                    let mut worker_executor =
                        factory.create_executor(evm, execution_context.clone());
                    worker_executor.resume_at_tx_index(index - 1)?;
                    let bal = &mut worker_executor.evm_mut().overlay_db_mut().bal_context;
                    bal.set_bal(received_bal.clone());
                    bal.set_bal_index(BlockAccessIndex::new(index));

                    let result = worker_executor
                        .execute_transaction_without_commit(tx.clone())
                        .map_err(BalExecutorError::BlockExecutionError)?;

                    Ok(BalWorkerOutput {
                        index,
                        transaction: tx,
                        result,
                    })
                },
            )
            .collect::<Result<Vec<_>, BalExecutorError>>()?;

        worker_outputs.sort_unstable_by_key(|output| output.index);

        self.ctx.attempt_metrics.record_stage_duration(
            PayloadBuildStage::SequencerTxExecution,
            txs_execution_started.elapsed(),
        );

        Ok(worker_outputs)
    }

    fn execute_block<C>(
        mut self,
        client: C,
        diff: ExecutionPayloadFlashblockDeltaV1,
        committed_state: CommittedState,
        payload_id: PayloadId,
    ) -> Result<OpBuiltPayload, BalExecutorError>
    where
        C: StateProviderFactory + Clone + Sync + 'static,
    {
        let FlashblockAccessListData {
            access_list,
            access_list_hash: expected_access_list_hash,
        } = diff
            .access_list_data
            .ok_or(BalValidationError::MissingAccessListData.boxed())
            .map_err(BalExecutorError::from)?;

        // Bind the claimed state changes to the hash that re-execution verifies below.
        let received_access_list_hash = access_list_hash(&access_list);
        if received_access_list_hash != expected_access_list_hash {
            return Err(BalValidationError::ReceivedBalHashMismatch {
                expected: expected_access_list_hash,
                got: received_access_list_hash,
            }
            .boxed()
            .into());
        }

        let min_tx_index = access_list.min_tx_index;
        let max_tx_index = access_list.max_tx_index;
        let transactions_offset = committed_state.transactions.len() as u64 + 1;
        self.validate_min_tx_index(min_tx_index, transactions_offset, &committed_state)?;

        let transactions =
            decode_transactions_with_indices(&diff.transactions, transactions_offset)?;
        self.validate_max_tx_index(max_tx_index, transactions_offset, &transactions)?;

        let received_bal = Arc::new(
            Bal::try_from(access_list.changes.as_slice()).map_err(BalExecutorError::other)?,
        );

        let parent_hash = self.ctx.parent.hash();
        let finish_state_provider = client
            .state_by_block_hash(parent_hash)
            .map_err(BalExecutorError::other)?;

        // Compute the state root in the background from extending the committed [`HashedPostState`] with
        // the [`HashedPostState`] from the current [`FlashblockAccessList`].
        let state_root_started = Instant::now();
        let committed_hashed_state = HashedPostState::from_bundle_state::<KeccakKeyHasher>(
            committed_state.bundle.state.iter(),
        );
        let predicted_hashed_state = access_list
            .clone()
            .into_hashed_post_state(finish_state_provider.as_ref(), committed_hashed_state)
            .map_err(BalExecutorError::other)?;
        let state_root_handle = self.ctx.state_root_strategy.prepare(
            client.clone(),
            parent_hash,
            predicted_hashed_state,
        )?;

        let db = Db::new(StateProviderDatabase::new(
            finish_state_provider.as_ref().into_evm_state_provider(),
        ));
        let db = cache_prestate_from_bundle(db, &committed_state.bundle);
        let executor_factory = self.executor_factory();
        let evm = executor_factory.evm_with_env(db, self.ctx.evm_env);
        let mut canonical_executor =
            executor_factory.create_executor(evm, self.ctx.execution_context.clone());
        let bal = &mut canonical_executor.evm_mut().overlay_db_mut().bal_context;
        bal.enable_bal_builder();
        bal.set_bal_index(BlockAccessIndex::new(min_tx_index));
        let mut canonical_transactions: Vec<_> =
            committed_state.transactions_iter().cloned().collect();

        if committed_state.is_first {
            let pre_execution_changes_started = Instant::now();
            canonical_executor.apply_pre_execution_changes()?;
            self.ctx.attempt_metrics.record_stage_duration(
                PayloadBuildStage::PreExecutionChanges,
                pre_execution_changes_started.elapsed(),
            );
        } else {
            canonical_executor.inner.resume_with_gas_totals(
                transactions_offset - 1,
                committed_state.gas_used,
                committed_state.evm_gas_used,
                committed_state.blob_gas_used,
            )?;
        }

        let worker_outputs = self.execute_workers(
            &client,
            parent_hash,
            &transactions,
            received_bal,
            &committed_state.bundle,
        )?;

        let basefee = self.ctx.evm_env.block_base_fee();
        let block_gas_limit: u64 = self.ctx.evm_env.block.gas_limit.saturating_to();
        let is_regolith = self
            .ctx
            .chain_spec
            .is_regolith_active_at_timestamp(self.ctx.evm_env.block.timestamp.saturating_to());
        let mut fees = U256::ZERO;
        let mut includes_l1_fee_reads = false;
        for output in worker_outputs {
            // Worker isolation does not include usage from the preceding transactions.
            if is_regolith || !output.result.is_deposit() {
                canonical_executor
                    .validate_transaction_gas_limit(output.transaction.gas_limit())?;
            }
            let transaction_da_footprint = output.result.da_footprint();
            let available_block_da_footprint =
                block_gas_limit.saturating_sub(canonical_executor.inner.da_footprint_used());
            if transaction_da_footprint > available_block_da_footprint {
                return Err(BlockExecutionError::from(
                    OpBlockExecutionError::TransactionDaFootprintAboveGasLimit {
                        transaction_da_footprint,
                        available_block_da_footprint,
                    },
                )
                .into());
            }
            canonical_executor
                .evm_mut()
                .overlay_db_mut()
                .bal_context
                .set_bal_index(BlockAccessIndex::new(output.index));
            let gas_output = canonical_executor.commit_transaction(output.result)?;
            if !output.transaction.is_deposit() {
                includes_l1_fee_reads = true;
                let miner_fee = output
                    .transaction
                    .effective_tip_per_gas(basefee)
                    .expect("fee is always valid; execution succeeded");
                fees += U256::from(gas_output.tx_gas_used()) * U256::from(miner_fee);
            }
            canonical_transactions.push(output.transaction);
        }
        canonical_executor
            .evm_mut()
            .overlay_db_mut()
            .bal_context
            .set_bal_index(BlockAccessIndex::new(max_tx_index));
        let finalize_started = Instant::now();
        let mut bal = canonical_executor
            .evm_mut()
            .overlay_db_mut()
            .bal_context
            .take_bal_builder()
            .ok_or_else(|| BlockExecutionError::msg("missing BAL builder state"))?;
        if includes_l1_fee_reads {
            record_op_l1_block_bal_reads(&mut bal);
        }
        let output = canonical_executor.finish()?;
        let mut execution_result = output.result;
        let mut receipts = committed_state.receipts_iter().cloned().collect::<Vec<_>>();
        receipts.extend(execution_result.receipts);
        execution_result.receipts = receipts;
        let computed_access_list = FlashblockAccessList::from_block_access_list(
            bal.to_alloy_bal(),
            (min_tx_index, max_tx_index),
        );
        let computed_access_list_hash = access_list_hash(&computed_access_list);

        if computed_access_list_hash != expected_access_list_hash {
            error!(
                target: "flashblocks::state_executor",
                ?expected_access_list_hash,
                expected = ?expected_access_list_hash,
                got = ?computed_access_list_hash,
                access_list = ?computed_access_list,
                expected_access_list = ?access_list.clone(),
                execution_context = ?self.ctx.execution_context,
                "Access list hash mismatch"
            );
            return Err(BalValidationError::BalHashMismatch {
                expected: expected_access_list_hash,
                got: computed_access_list_hash,
                expected_bal: access_list,
                got_bal: computed_access_list,
            }
            .boxed()
            .into());
        }

        let merge_started = Instant::now();
        let bundle = extend_flashblock_bundle(&committed_state.bundle, output.state);
        self.ctx
            .attempt_metrics
            .record_stage_duration(PayloadBuildStage::MergeTransitions, merge_started.elapsed());

        // Block on the background trie walk kicked off before execution. The result is derived from
        // the received access list and validated against `diff.state_root` during block assembly.
        let StateRootResult {
            state_root,
            trie_updates,
            hashed_state,
        } = state_root_handle.finish()?;
        self.ctx
            .attempt_metrics
            .record_stage_duration(PayloadBuildStage::StateRoot, state_root_started.elapsed());

        let (transactions, senders) = canonical_transactions
            .into_iter()
            .map(|tx| tx.into_parts())
            .unzip();

        let block_assembly_started = Instant::now();
        let assembler = OpBlockAssembler::new(self.ctx.chain_spec.clone());
        let block =
            assembler.assemble_block(BlockAssemblerInput::<OpBlockExecutorFactory>::new(
                self.ctx.evm_env,
                self.ctx.execution_context,
                self.ctx.parent,
                transactions,
                &execution_result,
                &bundle,
                finish_state_provider.as_ref(),
                state_root,
                None,
            ))?;
        self.ctx.attempt_metrics.record_stage_duration(
            PayloadBuildStage::BlockAssembly,
            block_assembly_started.elapsed(),
        );

        let block = RecoveredBlock::new_unhashed(block, senders);

        self.ctx
            .attempt_metrics
            .record_stage_duration(PayloadBuildStage::Finalize, finalize_started.elapsed());

        if block.receipts_root != diff.receipts_root {
            error!(
                target: "flashblocks::state_executor",
                got = ?block.receipts_root,
                expected = ?diff.receipts_root,
                "Receipts root mismatch"
            );
            return Err(BalValidationError::ReceiptsRootMismatch {
                expected: diff.receipts_root,
                got: block.receipts_root,
            }
            .boxed()
            .into());
        }

        if block.state_root != diff.state_root {
            error!(
                target: "flashblocks::state_executor",
                got = ?block.state_root,
                expected = ?diff.state_root,
                expected_bundle = ?bundle,
                "State root mismatch"
            );
            return Err(BalValidationError::StateRootMismatch {
                expected: diff.state_root,
                got: block.state_root,
                bundle_state: bundle.clone(),
            }
            .boxed()
            .into());
        }

        if block.hash() != diff.block_hash {
            error!(
                target: "flashblocks::state_executor",
                got = ?block.hash(),
                expected = ?diff.block_hash,
                "Block hash mismatch"
            );
            return Err(BalValidationError::BalHashMismatch {
                expected: diff.block_hash,
                got: block.hash(),
                expected_bal: access_list,
                got_bal: computed_access_list,
            }
            .boxed()
            .into());
        }

        let sealed_block = Arc::new(block.sealed_block().clone());
        let execution_output = BlockExecutionOutput {
            state: bundle,
            result: execution_result,
        };
        let executed_block: BuiltPayloadExecutedBlock<OpPrimitives> = BuiltPayloadExecutedBlock {
            recovered_block: Arc::new(block),
            execution_output: Arc::new(execution_output),
            hashed_state: Arc::new(hashed_state),
            trie_updates: Arc::new(trie_updates),
        };

        Ok(OpBuiltPayload::new(
            payload_id,
            sealed_block,
            committed_state.fees + fees,
            Some(executed_block),
        ))
    }
}

pub struct FlashblocksLegacyExecutionStrategy;

impl<S: StateRootStrategy> ExecutionStrategy<WorldChainEvmConfig, S>
    for FlashblocksLegacyExecutionStrategy
{
    fn execute(
        &self,
        ctx: ValidationCtx<'_, WorldChainEvmConfig, S>,
        client: impl StateProviderFactory + Clone + Sync + 'static,
        diff: ExecutionPayloadFlashblockDeltaV1,
        committed_state: CommittedState,
        payload_id: PayloadId,
    ) -> Result<OpBuiltPayload, BalExecutorError> {
        let state_provider = client
            .state_by_block_hash(ctx.parent.hash())
            .map_err(BalExecutorError::other)?;
        let db = Db::new(StateProviderDatabase::new(
            state_provider.as_ref().into_evm_state_provider(),
        ));
        let db = cache_prestate_from_bundle(db, &committed_state.bundle);
        let factory = OpBlockExecutorFactory::new(ctx.chain_spec.clone());
        let evm = factory.evm_with_env(db, ctx.evm_env);
        let executor = factory.create_executor(evm, ctx.execution_context.clone());
        let mut builder = FlashblocksBlockBuilder::new(
            ctx.evm_env,
            ctx.execution_context,
            ctx.parent,
            executor,
            ctx.chain_spec,
            committed_state.clone(),
            None,
        )?;

        // Apply pre-execution changes on the first flashblock (no prior committed state).
        if committed_state.is_first {
            let pre_execution_changes_started = Instant::now();
            builder.apply_pre_execution_changes()?;
            ctx.attempt_metrics.record_stage_duration(
                PayloadBuildStage::PreExecutionChanges,
                pre_execution_changes_started.elapsed(),
            );
        }

        let basefee = ctx.evm_env.block_base_fee();
        let transactions = decode_transactions_with_indices(
            &diff.transactions,
            committed_state.transactions_iter().count() as u64,
        )?;

        let mut fees = U256::ZERO;
        let txs_execution_started = Instant::now();
        for (_, tx) in &transactions {
            let gas_used = builder.execute_transaction(tx.clone())?;
            if !tx.is_deposit() {
                let miner_fee = tx
                    .effective_tip_per_gas(basefee)
                    .expect("fee is always valid; execution succeeded");
                fees += U256::from(gas_used.tx_gas_used()) * U256::from(miner_fee);
            }
        }
        ctx.attempt_metrics.record_stage_duration(
            PayloadBuildStage::SequencerTxExecution,
            txs_execution_started.elapsed(),
        );

        let finalize_started = Instant::now();
        let parent_hash = ctx.parent.hash();
        let outcome = builder.finish_with_state_root(state_provider.as_ref(), |output| {
            let hashed_state =
                HashedPostState::from_bundle_state::<KeccakKeyHasher>(output.state.state.iter());
            let result = ctx
                .state_root_strategy
                .prepare(client, parent_hash, hashed_state)?
                .finish()?;
            Ok(Some((result.state_root, result.trie_updates)))
        })?;
        ctx.attempt_metrics
            .record_stage_duration(PayloadBuildStage::Finalize, finalize_started.elapsed());
        let block = outcome.block;
        let sealed_block = Arc::new(block.sealed_block().clone());
        let execution_output = BlockExecutionOutput {
            state: outcome.execution_state,
            result: outcome.execution_result,
        };
        let hashed_state = outcome.hashed_state;
        let trie_updates = outcome.trie_updates;
        let executed_block: BuiltPayloadExecutedBlock<OpPrimitives> = BuiltPayloadExecutedBlock {
            recovered_block: Arc::new(block),
            execution_output: Arc::new(execution_output),
            hashed_state: Arc::new(hashed_state),
            trie_updates: Arc::new(trie_updates),
        };

        Ok(OpBuiltPayload::new(
            payload_id,
            sealed_block,
            committed_state.fees + fees,
            Some(executed_block),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_prefix_matches_a_seeded_worker_cache() {
        let updated = Address::with_last_byte(1);
        let wiped = Address::with_last_byte(2);
        let removed = Address::with_last_byte(3);
        let key = U256::from(1);
        let other_key = U256::from(2);
        let mut parent = CacheDB::new(EmptyDB::default());
        for address in [updated, wiped, removed] {
            parent
                .cache
                .accounts
                .insert(address, Some(AccountInfo::default().with_nonce(1)));
            let slots = &mut parent.cache.storage.entry(address).or_default().slots;
            slots.insert(key, U256::from(7));
            slots.insert(other_key, U256::from(8));
        }

        let mut prefix = Cache::default();
        let updated_info = AccountInfo::default().with_nonce(2);
        prefix.accounts.insert(updated, Some(updated_info.clone()));
        prefix.accounts.insert(removed, None);
        prefix
            .storage
            .entry(updated)
            .or_default()
            .slots
            .insert(key, U256::from(9));
        let recreated = prefix.storage.entry(wiped).or_default();
        recreated.wipe();
        recreated.slots.insert(key, U256::from(10));

        let mut prefix_db = CacheDB::new(BalPrefix {
            cache: &prefix,
            parent: parent.clone(),
        });
        let mut seeded_db = CacheDB::new(parent);
        seeded_db.cache = prefix.clone();
        for (address, expected) in [(updated, [9, 8]), (wiped, [10, 0]), (removed, [0, 0])] {
            assert_eq!(
                prefix_db.get_account(&address).unwrap(),
                seeded_db.get_account(&address).unwrap()
            );
            for (slot, expected) in [(key, expected[0]), (other_key, expected[1])] {
                let actual = prefix_db.get_storage(&address, &slot).unwrap();
                assert_eq!(actual, U256::from(expected));
                assert_eq!(actual, seeded_db.get_storage(&address, &slot).unwrap());
            }
        }
    }
}
