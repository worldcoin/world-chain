use std::sync::Arc;

use alloy_eip7928::{BlockAccessIndex, BlockAccessList};
use crossbeam_channel::Sender;
use evm2::{
    TxResult, TxStateChanges,
    block::{BundleSource, BundleState},
    evm::{Bal, CacheDB},
};
use reth_evm::{
    BlockExecutionError, BlockExecutionOutput, BlockExecutor, CommitChanges, ExecutorTx, GasOutput,
    StateUpdate,
};
use reth_optimism_evm::{OpBlockExecutor, OpRethEvmTypes};
use tracing::error;

use crate::BlockExecutionWitness;

/// Captures execution state after the OP executor successfully finishes a block.
#[derive(Debug)]
pub struct WorldChainBlockExecutor<'a> {
    pub(crate) inner: OpBlockExecutor<'a>,
    pub(crate) sender: Option<Sender<BlockExecutionWitness>>,
}

impl<'a> BlockExecutor for WorldChainBlockExecutor<'a> {
    type Transaction = <OpBlockExecutor<'a> as BlockExecutor>::Transaction;
    type Receipt = <OpBlockExecutor<'a> as BlockExecutor>::Receipt;
    type Evm = <OpBlockExecutor<'a> as BlockExecutor>::Evm;
    type TransactionResultWithState =
        <OpBlockExecutor<'a> as BlockExecutor>::TransactionResultWithState;
    type BlockAccessList = Bal;

    fn evm(&self) -> &Self::Evm {
        self.inner.evm()
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        self.inner.evm_mut()
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.inner.set_state_hook(hook)
    }

    fn convert_block_access_list(bal: &BlockAccessList) -> Result<Bal, BlockExecutionError> {
        OpBlockExecutor::convert_block_access_list(bal)
    }

    fn set_block_access_list(&mut self, bal: Arc<Bal>) {
        self.inner
            .evm_mut()
            .overlay_db_mut()
            .bal_context
            .set_bal(bal);
    }

    fn set_block_access_index(&mut self, index: BlockAccessIndex) {
        self.inner
            .evm_mut()
            .overlay_db_mut()
            .bal_context
            .set_bal_index(index);
    }

    fn enable_block_access_list_builder(&mut self) {
        self.inner
            .evm_mut()
            .overlay_db_mut()
            .bal_context
            .enable_bal_builder();
    }

    fn take_block_access_list(&mut self) -> Option<BlockAccessList> {
        self.inner
            .evm_mut()
            .overlay_db_mut()
            .bal_context
            .take_bal_builder()
            .map(Into::into)
    }

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.inner.apply_pre_execution_changes()
    }

    fn into_state(self) -> BundleState {
        self.inner.into_state()
    }

    fn validate_transaction_gas_limit(
        &mut self,
        gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        self.inner.validate_transaction_gas_limit(gas_limit)
    }

    fn execute_transaction_with_commit_condition(
        &mut self,
        tx: impl ExecutorTx<Self>,
        condition: impl FnOnce(&TxResult<OpRethEvmTypes>, TxStateChanges<'_>) -> CommitChanges,
    ) -> Result<Option<GasOutput>, BlockExecutionError> {
        self.inner
            .execute_transaction_with_commit_condition(tx, condition)
    }

    fn execute_transaction_without_commit(
        &mut self,
        tx: impl ExecutorTx<Self>,
    ) -> Result<Self::TransactionResultWithState, BlockExecutionError> {
        self.inner.execute_transaction_without_commit(tx)
    }

    fn commit_transaction(
        &mut self,
        output: Self::TransactionResultWithState,
    ) -> Result<GasOutput, BlockExecutionError> {
        self.inner.commit_transaction(output)
    }

    fn receipts(&self) -> &[Self::Receipt] {
        self.inner.receipts()
    }

    fn finish_with_block_access_list(
        self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<BlockAccessList>), BlockExecutionError>
    {
        let (output, bal) = self.finish_with_prepared_block_access_list()?;
        Ok((output, bal.map(Into::into)))
    }

    fn finish_with_prepared_block_access_list(
        mut self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<Bal>), BlockExecutionError> {
        let captured_bal = self
            .inner
            .evm_mut()
            .overlay_db_mut()
            .bal_context
            .take_bal_builder();
        let capture = self.sender.map(|sender| {
            let evm = self.inner.evm();
            let block_number = evm.block().number.saturating_to();
            let record = CacheDB {
                cache: evm.overlay_db().cache.clone(),
                ..Default::default()
            };
            (sender, block_number, record)
        });
        let (output, bal) = self.inner.finish_with_prepared_block_access_list()?;
        if let Some((sender, block_number, mut record)) = capture {
            // Commit the block output so the witness retains storage wipes and deployed code.
            record.commit_source(&BundleSource(&output.state));
            let captured = BlockExecutionWitness {
                block_number,
                record,
            };
            if let Err(err) = sender.try_send(captured) {
                error!(target: "world_chain::witness", %block_number, %err, "failed to send captured witness");
            }
        }
        Ok((output, captured_bal.or(bal)))
    }
}
