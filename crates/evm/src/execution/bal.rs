//! A block executor and builder for flashblocks that constructs a BAL (Block Access List) sidecar.

use alloy_consensus::{BlockHeader, transaction::TxHashRef};
use alloy_primitives::{FixedBytes, U256};
use evm2::{block::BundleState, evm::Bal};
use op_alloy_consensus::OpReceipt;
use op_evm2::constants::{
    DA_FOOTPRINT_GAS_SCALAR_SLOT, ECOTONE_L1_BLOB_BASE_FEE_SLOT, ECOTONE_L1_FEE_SCALARS_SLOT,
    L1_BASE_FEE_SLOT, L1_BLOCK_CONTRACT, L1_OVERHEAD_SLOT, L1_SCALAR_SLOT,
};
use reth_evm::{BlockExecutionError, RecoveredTx};
use reth_optimism_payload_builder::OpBuiltPayload;
use reth_optimism_primitives::OpTransactionSigned;
use reth_payload_primitives::BuiltPayload;
use reth_primitives_traits::Recovered;
use world_chain_primitives::access_list::FlashblockAccessList;

pub(super) const OP_L1_BLOCK_BAL_READ_SLOTS: [U256; 6] = [
    L1_BASE_FEE_SLOT,
    L1_OVERHEAD_SLOT,
    L1_SCALAR_SLOT,
    ECOTONE_L1_BLOB_BASE_FEE_SLOT,
    ECOTONE_L1_FEE_SCALARS_SLOT,
    DA_FOOTPRINT_GAS_SCALAR_SLOT,
];

/// Includes OP fee and DA predeploy reads that occur outside a transaction's detached state.
pub fn record_op_l1_block_bal_reads(bal: &mut Bal) {
    let account = bal.accounts.entry(L1_BLOCK_CONTRACT).or_default();
    for slot in OP_L1_BLOCK_BAL_READ_SLOTS {
        account.storage.storage.entry(slot).or_default();
    }
}

/// Reconstructs pre-refund EVM gas for committed transactions.
///
/// The block header and receipts carry canonical gas after SDM/post-exec refunds. The matching
/// post-exec transaction carries the refund entries, so adding them back gives the executor's
/// pre-refund gas counter for the committed payload.
pub fn pre_refund_gas_used<'a>(
    gas_used: u64,
    transactions: impl IntoIterator<Item = &'a Recovered<OpTransactionSigned>>,
) -> u64 {
    let gas_refunded = transactions
        .into_iter()
        .filter_map(|tx| tx.tx().as_post_exec())
        .flat_map(|tx| tx.inner().payload.gas_refund_entries.iter())
        .fold(0u64, |sum, entry| sum.saturating_add(entry.gas_refund));

    gas_used.saturating_add(gas_refunded)
}

#[derive(thiserror::Error, Debug, serde::Serialize)]
pub enum BalValidationError {
    #[error("Received BAL hash mismatch: expected {expected:?}, got {got:?}")]
    ReceivedBalHashMismatch {
        expected: FixedBytes<32>,
        got: FixedBytes<32>,
    },
    #[error("BAL hash mismatch: expected {expected:?}, got {got:?}")]
    BalHashMismatch {
        expected: FixedBytes<32>,
        got: FixedBytes<32>,
        expected_bal: FlashblockAccessList,
        got_bal: FlashblockAccessList,
    },
    #[error("BAL {index} tx index mismatch: expected {expected}, got {got}")]
    BalIndexMismatch {
        index: &'static str,
        expected: u64,
        got: u64,
    },
    #[error("State Root Mismatch: expected {expected:?}, got {got:?}")]
    StateRootMismatch {
        expected: FixedBytes<32>,
        got: FixedBytes<32>,
        bundle_state: BundleState,
    },
    #[error("Receipts Root Mismatch: expected {expected:?}, got: {got:?}")]
    ReceiptsRootMismatch {
        expected: FixedBytes<32>,
        got: FixedBytes<32>,
    },
    #[error("Missing access list data")]
    MissingAccessListData,
}

impl BalValidationError {
    pub fn boxed(self) -> Box<Self> {
        Box::new(self)
    }
}

#[derive(thiserror::Error, Debug, serde::Serialize)]
pub enum BalExecutorError {
    #[error(transparent)]
    #[serde(skip_serializing)]
    BlockExecutionError(#[from] BlockExecutionError),
    #[error("Missing executed block in built payload")]
    MissingExecutedBlock,
    #[error(transparent)]
    BalValidationError(#[from] Box<BalValidationError>),
    #[error("Inernal Error: {0}")]
    #[serde(skip_serializing)]
    Other(#[from] Box<dyn core::error::Error + Send + Sync>),
}

impl BalExecutorError {
    pub fn other<E: core::error::Error + Send + Sync + 'static>(err: E) -> Self {
        BalExecutorError::Other(Box::new(err))
    }
}

/// Simple counter to track sub pre-confirmation block access index bounds.
pub struct BlockAccessIndexCounter {
    current_index: u64,
    start_index: u64,
}

impl BlockAccessIndexCounter {
    pub fn new(start_index: u64) -> Self {
        Self {
            current_index: start_index,
            start_index,
        }
    }

    pub fn inc(&mut self) -> u64 {
        self.current_index += 1;
        self.current_index
    }

    pub fn finish(self) -> (u64, u64) {
        (self.start_index, self.current_index)
    }
}

/// [`CommittedState`] holds all relevant information about the intra block state committment
/// for which we are executing on top of.
#[derive(Default, Debug, Clone)]
pub struct CommittedState {
    /// True when there is no prior committed payload (i.e. this is the first flashblock).
    pub is_first: bool,
    /// The total canonical gas used in previous committed transactions.
    pub gas_used: u64,
    /// The total pre-refund EVM gas used in previous committed transactions.
    pub evm_gas_used: u64,
    /// The total DA footprint in previous committed transactions.
    ///
    /// Post-Jovian this is stored in the block header's `blob_gas_used` field.
    pub blob_gas_used: u64,
    /// The total fees accumulated in previous committed transactions.
    pub fees: U256,
    /// The bundle state accumulated so far from the State Transitions
    pub bundle: BundleState,
    /// Ordered receipts of previous committed transactions.
    pub receipts: Vec<(u64, OpReceipt)>,
    /// Ordered transactions which have been executed
    pub transactions: Vec<(u64, Recovered<OpTransactionSigned>)>,
}

impl CommittedState {
    /// Iterator over committed transactions
    pub fn transactions_iter(
        &self,
    ) -> impl Iterator<Item = &'_ Recovered<OpTransactionSigned>> + '_ {
        self.transactions.iter().map(|(_, tx)| tx)
    }

    /// Iterator over committed transaction hashes
    pub fn transaction_hashes_iter(&self) -> impl Iterator<Item = FixedBytes<32>> + '_
    where
        OpTransactionSigned: Clone + TxHashRef,
    {
        self.transactions
            .iter()
            .map(|(_, tx)| tx.tx_hash())
            .copied()
    }

    /// Iterator over committed receipts
    pub fn receipts_iter(&self) -> impl Iterator<Item = &'_ OpReceipt> + '_ {
        self.receipts.iter().map(|(_, r)| r)
    }
}

impl TryFrom<Option<&OpBuiltPayload>> for CommittedState {
    type Error = BalExecutorError;

    fn try_from(value: Option<&OpBuiltPayload>) -> Result<Self, Self::Error> {
        if let Some(value) = value {
            let executed_block = value
                .executed_block()
                .ok_or(BalExecutorError::MissingExecutedBlock)?;

            let gas_used = executed_block.recovered_block.gas_used();
            let blob_gas_used = executed_block
                .recovered_block
                .blob_gas_used()
                .unwrap_or_default();

            let bundle = value
                .executed_block()
                .ok_or(BalExecutorError::MissingExecutedBlock)?
                .execution_output
                .state
                .clone();

            let fees = value.fees();

            let transactions: Vec<_> = executed_block
                .recovered_block
                .clone_transactions_recovered()
                .enumerate()
                .map(|(index, tx)| (index as u64, tx))
                .collect();
            let evm_gas_used = pre_refund_gas_used(gas_used, transactions.iter().map(|(_, tx)| tx));

            let receipts: Vec<_> = executed_block
                .execution_output
                .result
                .receipts
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, r)| (index as u64, r))
                .collect();

            Ok(Self {
                is_first: false,
                transactions,
                receipts,
                gas_used,
                evm_gas_used,
                blob_gas_used,
                fees,
                bundle,
            })
        } else {
            Ok(Self {
                is_first: true,
                transactions: vec![],
                receipts: vec![],
                gas_used: 0,
                evm_gas_used: 0,
                blob_gas_used: 0,
                fees: U256::ZERO,
                bundle: BundleState::default(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockAccessIndexCounter, pre_refund_gas_used};
    use alloy_consensus::Sealable;
    use alloy_primitives::Address;
    use op_alloy_consensus::{SDMGasEntry, build_post_exec_tx};
    use reth_optimism_primitives::OpTransactionSigned;
    use reth_primitives_traits::Recovered;

    #[test]
    fn test_block_access_index_counter_finish() {
        let mut counter = BlockAccessIndexCounter::new(5);

        counter.inc();
        assert_eq!(counter.current_index, 6);
        counter.inc();
        assert_eq!(counter.current_index, 7);
        counter.inc();
        assert_eq!(counter.current_index, 8);

        let (start, end) = counter.finish();
        assert_eq!(start, 5);
        assert_eq!(end, 8);
    }

    #[test]
    fn pre_refund_gas_used_adds_post_exec_refunds() {
        let post_exec = OpTransactionSigned::from(
            build_post_exec_tx(
                42,
                vec![
                    SDMGasEntry {
                        index: 0,
                        gas_refund: 7,
                    },
                    SDMGasEntry {
                        index: 1,
                        gas_refund: 11,
                    },
                ],
            )
            .seal_slow(),
        );
        let transactions = [Recovered::new_unchecked(post_exec, Address::ZERO)];

        assert_eq!(pre_refund_gas_used(100, transactions.iter()), 118);
    }
}
