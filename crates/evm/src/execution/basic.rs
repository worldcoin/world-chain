use std::{sync::Arc, time::Instant};

use alloy_eip7928::{BlockAccessIndex, bal::DecodedBal};
use alloy_primitives::B256;
use crossbeam_channel::Sender;
use evm2::{TxResult, TxStateChanges, block::BundleState, evm::Bal};
use reth_evm::{
    BlockAssemblerInput, BlockBuilder, BlockBuilderOutcome, BlockExecutionError,
    BlockExecutionOutput, BlockExecutor, CommitChanges, ExecutorTx, GasOutput,
    InternalBlockExecutionError, RecoveredTx, StateUpdate,
};
use reth_optimism_evm::{
    OpBlockAssembler, OpBlockExecutionCtx, OpBlockExecutor, OpBlockExecutorFactory, OpEvmEnv,
    OpRethEvmTypes,
};
use reth_optimism_primitives::{OpPrimitives, OpReceipt, OpTransactionSigned};
use reth_primitives_traits::{Recovered, RecoveredBlock, SealedHeader};
use reth_provider::StateProvider;
use reth_trie_common::updates::TrieUpdates;
use world_chain_chainspec::WorldChainSpec;
use world_chain_primitives::access_list::FlashblockAccessList;

use super::bal::{BlockAccessIndexCounter, CommittedState, record_op_l1_block_bal_reads};
use crate::{BlockBuilderExt, FlashblockExecutionMetrics, PayloadBuildStage};

/// Builds one Flashblock fragment on top of the previously committed transactions.
pub struct FlashblocksBlockBuilder<'a> {
    executor: OpBlockExecutor<'a>,
    env: OpEvmEnv,
    ctx: OpBlockExecutionCtx,
    parent: &'a SealedHeader,
    assembler: OpBlockAssembler,
    committed: CommittedState,
    access_list: Option<AccessListCapture>,
}

struct AccessListCapture {
    sender: Sender<FlashblockAccessList>,
    counter: BlockAccessIndexCounter,
    includes_l1_fee_reads: bool,
}

impl<'a> FlashblocksBlockBuilder<'a> {
    /// Constructs a builder over a database containing the committed fragment, if any.
    pub fn new(
        env: OpEvmEnv,
        ctx: OpBlockExecutionCtx,
        parent: &'a SealedHeader,
        mut executor: OpBlockExecutor<'a>,
        chain_spec: Arc<WorldChainSpec>,
        committed: CommittedState,
        access_list: Option<Sender<FlashblockAccessList>>,
    ) -> Result<Self, BlockExecutionError> {
        let prefix = committed.transactions.len() as u64;
        if !committed.is_first {
            executor.inner.resume_with_gas_totals(
                prefix,
                committed.gas_used,
                committed.evm_gas_used,
                committed.blob_gas_used,
            )?;
        }
        let access_list = access_list.map(|sender| {
            let start = if committed.is_first { 0 } else { prefix + 1 };
            let bal = &mut executor.evm_mut().overlay_db_mut().bal_context;
            bal.enable_bal_builder();
            bal.set_bal_index(BlockAccessIndex::new(start));
            AccessListCapture {
                sender,
                counter: BlockAccessIndexCounter::new(start),
                includes_l1_fee_reads: false,
            }
        });
        Ok(Self {
            executor,
            env,
            ctx,
            parent,
            assembler: OpBlockAssembler::new(chain_spec),
            committed,
            access_list,
        })
    }

    fn record_committed_transaction(&mut self, tx: impl RecoveredTx<OpTransactionSigned>) {
        if let Some(capture) = &mut self.access_list {
            capture.includes_l1_fee_reads |= !tx.tx().is_deposit();
            self.executor
                .evm_mut()
                .overlay_db_mut()
                .bal_context
                .set_bal_index(BlockAccessIndex::new(capture.counter.inc()));
        }
        self.committed.transactions.push((
            self.committed.transactions.len() as u64,
            Recovered::new_unchecked(tx.tx().clone(), *tx.signer()),
        ));
    }
}

impl<'a> BlockBuilder for FlashblocksBlockBuilder<'a> {
    type Primitives = OpPrimitives;
    type Executor = OpBlockExecutor<'a>;
    type EvmEnv = OpEvmEnv;

    fn evm_env(&self) -> &Self::EvmEnv {
        &self.env
    }

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.executor.apply_pre_execution_changes()?;
        if let Some(capture) = &mut self.access_list {
            self.executor
                .evm_mut()
                .overlay_db_mut()
                .bal_context
                .set_bal_index(BlockAccessIndex::new(capture.counter.inc()));
        }
        Ok(())
    }

    fn execute_transaction_with_commit_condition(
        &mut self,
        tx: impl ExecutorTx<Self::Executor>,
        condition: impl FnOnce(&TxResult<OpRethEvmTypes>, TxStateChanges<'_>) -> CommitChanges,
    ) -> Result<Option<GasOutput>, BlockExecutionError> {
        let (env, tx) = tx.into_parts();
        let outcome = self
            .executor
            .execute_transaction_with_commit_condition((env, &tx), condition)?;
        if outcome.is_some() {
            self.record_committed_transaction(tx);
        }
        Ok(outcome)
    }

    fn execute_transaction_with_result_closure(
        &mut self,
        tx: impl ExecutorTx<Self::Executor>,
        inspect: impl FnOnce(&<Self::Executor as BlockExecutor>::TransactionResultWithState),
    ) -> Result<GasOutput, BlockExecutionError> {
        let (env, tx) = tx.into_parts();
        let result = self
            .executor
            .execute_transaction_without_commit((env, &tx))?;
        inspect(&result);
        let gas = self.executor.commit_transaction(result)?;
        self.record_committed_transaction(tx);
        Ok(gas)
    }

    fn finish_with_state_root(
        self,
        state: impl StateProvider,
        state_root: impl FnOnce(
            &BlockExecutionOutput<OpReceipt>,
        ) -> Result<Option<(B256, TrieUpdates)>, BlockExecutionError>,
    ) -> Result<BlockBuilderOutcome<OpPrimitives>, BlockExecutionError> {
        self.assemble(state, (), state_root)
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.executor.set_state_hook(hook)
    }

    fn executor_mut(&mut self) -> &mut Self::Executor {
        &mut self.executor
    }

    fn executor(&self) -> &Self::Executor {
        &self.executor
    }

    fn into_executor(self) -> Self::Executor {
        self.executor
    }
}

impl BlockBuilderExt for FlashblocksBlockBuilder<'_> {
    fn finish_with_bundle(
        self,
        state: impl StateProvider,
        metrics: impl FlashblockExecutionMetrics,
    ) -> Result<(BlockBuilderOutcome<OpPrimitives>, BundleState), BlockExecutionError> {
        let outcome = self.assemble(state, metrics, |_| Ok(None))?;
        let bundle = outcome.execution_state.clone();
        Ok((outcome, bundle))
    }
}

impl FlashblocksBlockBuilder<'_> {
    fn assemble(
        mut self,
        state: impl StateProvider,
        mut metrics: impl FlashblockExecutionMetrics,
        state_root: impl FnOnce(
            &BlockExecutionOutput<OpReceipt>,
        ) -> Result<Option<(B256, TrieUpdates)>, BlockExecutionError>,
    ) -> Result<BlockBuilderOutcome<OpPrimitives>, BlockExecutionError> {
        let capture = self
            .access_list
            .take()
            .map(|capture| {
                let mut list = self
                    .executor
                    .evm_mut()
                    .overlay_db_mut()
                    .bal_context
                    .take_bal_builder()
                    .ok_or_else(|| InternalBlockExecutionError::msg("missing BAL builder state"))?;
                if capture.includes_l1_fee_reads {
                    record_op_l1_block_bal_reads(&mut list);
                }
                Ok::<_, BlockExecutionError>((capture, decode_bal(&list)))
            })
            .transpose()?;
        let executed = self.executor.finish()?;
        let merge_started = Instant::now();
        let bundle = crate::utils::extend_flashblock_bundle(&self.committed.bundle, executed.state);
        let mut result = executed.result;
        let mut receipts = self
            .committed
            .receipts
            .into_iter()
            .map(|(_, receipt)| receipt)
            .collect::<Vec<_>>();
        receipts.extend(result.receipts);
        result.receipts = receipts;
        let executed = BlockExecutionOutput {
            result,
            state: bundle,
        };
        metrics.record_stage_duration(PayloadBuildStage::MergeTransitions, merge_started.elapsed());

        let state_root_started = Instant::now();
        let hashed_state = state
            .hashed_post_state(&executed.state)
            .map_err(BlockExecutionError::other)?;
        let (state_root, trie_updates) = match state_root(&executed)? {
            Some(root) => root,
            None => state
                .state_root_with_updates(hashed_state.clone())
                .map_err(BlockExecutionError::other)?,
        };
        metrics.record_stage_duration(PayloadBuildStage::StateRoot, state_root_started.elapsed());

        let (transactions, senders) = self
            .committed
            .transactions
            .into_iter()
            .map(|(_, tx)| tx.into_parts())
            .unzip();
        let assembly_started = Instant::now();
        let block =
            self.assembler
                .assemble_block(BlockAssemblerInput::<OpBlockExecutorFactory>::new(
                    self.env,
                    self.ctx,
                    self.parent,
                    transactions,
                    &executed.result,
                    &executed.state,
                    &state,
                    state_root,
                    None,
                ))?;
        metrics.record_stage_duration(PayloadBuildStage::BlockAssembly, assembly_started.elapsed());

        let block_access_list = if let Some((capture, list)) = capture {
            let sidecar = FlashblockAccessList::from_block_access_list(
                list.as_bal().as_slice().to_vec(),
                capture.counter.finish(),
            );
            capture
                .sender
                .send(sidecar)
                .map_err(BlockExecutionError::other)?;
            Some(list)
        } else {
            None
        };
        Ok(BlockBuilderOutcome {
            execution_result: executed.result,
            execution_state: executed.state,
            hashed_state,
            trie_updates,
            block: RecoveredBlock::new_unhashed(block, senders),
            block_access_list,
        })
    }
}

fn decode_bal(list: &Bal) -> DecodedBal {
    let list = list.to_alloy_bal();
    let mut encoded = Vec::new();
    let hash = alloy_eip7928::compute_block_access_list_hash_with_buf(&list, &mut encoded);
    DecodedBal::new_unchecked(list.into(), encoded.into(), hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Header, SignableTransaction, TxEip1559};
    use alloy_eips::Encodable2718;
    use alloy_primitives::{Address, Bytes, Signature, TxKind, U256};
    use alloy_trie::{
        TrieAccount,
        root::{state_root_unhashed, storage_root_unhashed},
    };
    use crossbeam_channel::bounded;
    use evm2::{
        block::BundleSource,
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
    };
    use op_evm2::constants::L1_BLOCK_CONTRACT;
    use reth_evm::{BlockExecutorFactory, ConfigureEvm};
    use reth_optimism_evm::PostExecMode;
    use reth_provider::noop::NoopProvider;
    use world_chain_chainspec::WorldChainSpecExt;

    const CALLER: Address = Address::repeat_byte(0x33);
    const TARGET: Address = Address::repeat_byte(0x44);

    fn root(mut db: InMemoryDB, state: &BundleState) -> B256 {
        db.commit_source(&BundleSource(state));
        state_root_unhashed(db.cache.accounts.iter().filter_map(|(&address, account)| {
            let account = account.as_ref()?;
            let storage_root = storage_root_unhashed(
                db.cache
                    .storage
                    .get(&address)
                    .into_iter()
                    .flat_map(|storage| storage.slots.iter())
                    .filter(|(_, value)| !value.is_zero())
                    .map(|(slot, &value)| (B256::from(*slot), value)),
            );
            Some((
                address,
                TrieAccount {
                    nonce: account.nonce,
                    balance: account.balance,
                    storage_root,
                    code_hash: account.code_hash,
                },
            ))
        }))
    }

    fn tx(chain_id: u64, nonce: u64, gas_limit: u64) -> Recovered<OpTransactionSigned> {
        let tx = TxEip1559 {
            chain_id,
            nonce,
            gas_limit,
            to: TxKind::Call(TARGET),
            ..Default::default()
        }
        .into_signed(Signature::new(U256::from(1), U256::from(2), false));
        Recovered::new_unchecked(tx.into(), CALLER)
    }

    fn committed(outcome: BlockBuilderOutcome<OpPrimitives>) -> CommittedState {
        CommittedState {
            is_first: false,
            gas_used: outcome.execution_result.gas_used,
            evm_gas_used: outcome.execution_result.gas_used,
            blob_gas_used: outcome.execution_result.blob_gas_used,
            bundle: outcome.execution_state,
            receipts: outcome
                .execution_result
                .receipts
                .into_iter()
                .enumerate()
                .map(|(index, receipt)| (index as u64, receipt))
                .collect(),
            transactions: outcome
                .block
                .clone_transactions_recovered()
                .enumerate()
                .map(|(index, transaction)| (index as u64, transaction))
                .collect(),
            ..Default::default()
        }
    }

    fn legacy_replay(
        db: &InMemoryDB,
        spec: &WorldChainSpec,
        header: &Header,
        ctx: &OpBlockExecutionCtx,
    ) -> (B256, Vec<OpReceipt>, alloy_eip7928::BlockAccessList) {
        use alloy_evm::{
            Evm as LegacyEvm, EvmFactory, FromTxWithEncoded, block::BlockExecutor as LegacyExecutor,
        };
        use alloy_op_evm::{OpEvmFactory, block::OpAlloyReceiptBuilder, evm_env_for_op_block};
        use revm::{
            database::State,
            state::{AccountInfo as LegacyAccount, Bytecode as LegacyBytecode},
        };

        let mut state = State::builder()
            .with_bundle_update()
            .with_bal_builder()
            .build();
        for (&address, account) in &db.cache.accounts {
            if let Some(account) = account {
                state.insert_account(
                    address,
                    LegacyAccount {
                        balance: account.balance,
                        nonce: account.nonce,
                        code_hash: account.code_hash,
                        code: db
                            .cache
                            .contracts
                            .get(&account.code_hash)
                            .map(|code| LegacyBytecode::new_raw(code.original_bytes())),
                        ..Default::default()
                    },
                );
            }
        }
        let chain_id = spec.chain.id();
        let env = evm_env_for_op_block(header, spec, chain_id);
        let evm = OpEvmFactory::<alloy_op_evm::OpTx>::default().create_evm(&mut state, env);
        let context = alloy_op_evm::OpBlockExecutionCtx {
            parent_hash: ctx.parent_hash,
            parent_beacon_block_root: ctx.parent_beacon_block_root,
            extra_data: ctx.extra_data.clone(),
            no_user_tx_activation_block: ctx.no_user_tx_activation_block,
            post_exec_mode: alloy_op_evm::PostExecMode::Disabled,
        };
        let mut executor = alloy_op_evm::OpBlockExecutor::new(
            evm,
            context,
            spec,
            OpAlloyReceiptBuilder::default(),
        );
        executor.apply_pre_execution_changes().unwrap();
        for nonce in 0..2 {
            executor
                .evm
                .db_mut()
                .set_bal_index(BlockAccessIndex::new(nonce + 1));
            let recovered = tx(chain_id, nonce, 75_000);
            let input = alloy_op_evm::OpTx::from_encoded_tx(
                recovered.inner(),
                recovered.signer(),
                recovered.encoded_2718().into(),
            );
            executor.execute_transaction((input, &recovered)).unwrap();
        }
        let (_, execution) = executor.finish().unwrap();
        let legacy_bal = state.bal_state.bal_builder.as_mut().unwrap();
        let account = legacy_bal.accounts.entry(L1_BLOCK_CONTRACT).or_default();
        for slot in super::super::bal::OP_L1_BLOCK_BAL_READ_SLOTS {
            account.storage.storage.entry(slot).or_default();
        }
        let access_list = state.take_built_alloy_bal().unwrap();
        let root = state_root_unhashed(state.cache.accounts.iter().filter_map(
            |(&address, account)| {
                let account = account.account.as_ref()?;
                Some((
                    address,
                    TrieAccount {
                        nonce: account.info.nonce,
                        balance: account.info.balance,
                        code_hash: account.info.code_hash,
                        storage_root: storage_root_unhashed(
                            account
                                .storage
                                .iter()
                                .filter(|(_, value)| !value.is_zero())
                                .map(|(slot, &value)| (B256::from(*slot), value)),
                        ),
                    },
                ))
            },
        ));
        (
            root,
            execution.receipts.into_iter().map(Into::into).collect(),
            access_list,
        )
    }

    #[test]
    fn flashblock_continuation_preserves_receipts_state_and_access_indexes() {
        let spec = WorldChainSpec::dev();
        let chain_id = spec.chain.id();
        let config = crate::WorldChainEvmConfig::optimism(spec.clone());
        let factory = OpBlockExecutorFactory::new(spec.clone());
        let parent = SealedHeader::seal_slow(Header {
            number: 5,
            timestamp: 5,
            ..Default::default()
        });
        let header = Header {
            number: 6,
            timestamp: 6,
            gas_limit: 150_000,
            base_fee_per_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        };
        let env = config.evm_env(&header).unwrap();
        let ctx = OpBlockExecutionCtx {
            parent_hash: parent.hash(),
            parent_beacon_block_root: Some(B256::ZERO),
            no_user_tx_activation_block: false,
            extra_data: Bytes::new(),
            post_exec_mode: PostExecMode::Disabled,
        };
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &CALLER,
            AccountInfo::default().with_balance(U256::from(1_000_000)),
        );
        db.insert_account_info(
            &TARGET,
            AccountInfo::default().with_code(Bytecode::new_raw(Bytes::from_static(&[
                0x60, 0x07, 0x60, 0x00, 0x55, 0x00,
            ]))),
        );

        let build = |prefix: CommittedState, nonces: &[u64], reject_prefix: bool| {
            let initial = crate::utils::cache_prestate_from_bundle(db.clone(), &prefix.bundle);
            let evm = factory.evm_with_env(initial, env);
            let executor = factory.create_executor(evm, ctx.clone());
            let (send, receive) = bounded(1);
            let first = prefix.is_first;
            let mut builder = FlashblocksBlockBuilder::new(
                env,
                ctx.clone(),
                &parent,
                executor,
                spec.clone(),
                prefix,
                Some(send),
            )
            .unwrap();
            if first {
                builder.apply_pre_execution_changes().unwrap();
            }
            if reject_prefix {
                // The suffix can fit by itself but the combined block would exceed its gas limit.
                let error = builder
                    .execute_transaction(tx(chain_id, nonces[0], 120_000))
                    .unwrap_err();
                assert!(matches!(error, BlockExecutionError::Validation(
                    reth_evm::BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas { .. }
                )));
            }
            for &nonce in nonces {
                builder
                    .execute_transaction(tx(chain_id, nonce, 75_000))
                    .unwrap();
            }
            let outcome = builder
                .finish_with_state_root(
                    NoopProvider::<WorldChainSpec, OpPrimitives>::new(spec.clone()),
                    |out| Ok(Some((root(db.clone(), &out.state), Default::default()))),
                )
                .unwrap();
            (outcome, receive.try_recv().unwrap())
        };

        let first = CommittedState {
            is_first: true,
            ..Default::default()
        };
        let (serial, serial_bal) = build(first.clone(), &[0, 1], false);
        let (legacy_root, legacy_receipts, legacy_bal) = legacy_replay(&db, &spec, &header, &ctx);
        assert_eq!(serial.block.header().state_root, legacy_root);
        assert_eq!(serial.execution_result.receipts, legacy_receipts);
        assert_eq!(serial_bal.changes, legacy_bal.as_slice());
        let (prefix, prefix_bal) = build(first, &[0], false);
        let prefix = committed(prefix);
        let (suffix, suffix_bal) = build(prefix.clone(), &[1], true);
        let (clean_suffix, clean_bal) = build(prefix, &[1], false);

        assert_eq!((prefix_bal.min_tx_index, prefix_bal.max_tx_index), (0, 2));
        assert_eq!((suffix_bal.min_tx_index, suffix_bal.max_tx_index), (2, 3));
        assert_eq!(suffix_bal, clean_bal);
        assert_eq!(suffix.block.hash(), clean_suffix.block.hash());
        assert_eq!(suffix.block.hash(), serial.block.hash());
        assert_eq!(
            suffix.execution_result.receipts,
            serial.execution_result.receipts
        );
        let decoded = suffix.block_access_list.unwrap();
        let reparsed = DecodedBal::from_rlp_bytes(decoded.as_raw().clone()).unwrap();
        assert_eq!(reparsed.as_bal().as_slice(), suffix_bal.changes.as_slice());
        assert_eq!(
            reparsed.hash(),
            alloy_eip7928::compute_block_access_list_hash(&suffix_bal.changes)
        );
        assert!(suffix_bal.changes.iter().any(
            |account| account.address == L1_BLOCK_CONTRACT && !account.storage_reads.is_empty()
        ));
    }
}
