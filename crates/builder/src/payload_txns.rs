use std::collections::{HashMap, HashSet};

use alloy_consensus::Transaction;
use alloy_primitives::{Address, TxHash};
use reth_payload_util::PayloadTransactions;
use reth_transaction_pool::PoolTransaction;
use world_chain_evm::execution::bal::CommittedState;

/// A wrapper around [`PayloadTransactions`] that drains previously observed transactions
/// before yielding new transactions.
pub struct BestPayloadTxns<I>
where
    I: PayloadTransactions,
{
    /// The inner payload transactions iterator
    inner: I,

    /// Transactions to be skipped that were previously observed.
    prev: HashSet<TxHash>,

    /// Highest committed user transaction nonce per sender in this payload.
    committed_nonces: HashMap<Address, u64>,

    /// Any transactions that were newly observed.
    observed: Vec<TxHash>,
}

pub struct BestPayloadTxnsGuard<'a, I>
where
    I: PayloadTransactions,
{
    inner: &'a mut BestPayloadTxns<I>,
}

impl<I> BestPayloadTxns<I>
where
    I: PayloadTransactions,
{
    pub fn new(inner: I) -> Self {
        Self {
            inner,
            prev: HashSet::new(),
            committed_nonces: HashMap::new(),
            observed: Vec::new(),
        }
    }

    pub fn with_prev(mut self, prev: Vec<TxHash>) -> Self {
        self.prev.extend(prev);
        self
    }

    pub(crate) fn with_committed(mut self, committed: &CommittedState) -> Self {
        self.prev.extend(committed.transaction_hashes_iter());
        for tx in committed.transactions_iter().filter(|tx| !tx.is_deposit()) {
            let nonce = tx.nonce();
            self.committed_nonces
                .entry(tx.signer())
                .and_modify(|previous| *previous = (*previous).max(nonce))
                .or_insert(nonce);
        }
        self
    }

    pub fn take_observed(self) -> (impl Iterator<Item = TxHash>, impl Iterator<Item = TxHash>) {
        (self.prev.into_iter(), self.observed.into_iter())
    }

    pub fn guard(&mut self) -> BestPayloadTxnsGuard<'_, I> {
        BestPayloadTxnsGuard { inner: self }
    }
}

impl<'a, I> PayloadTransactions for BestPayloadTxnsGuard<'a, I>
where
    I: PayloadTransactions<Transaction: PoolTransaction + Clone>,
{
    type Transaction = I::Transaction;

    fn next(&mut self, ctx: ()) -> Option<Self::Transaction> {
        while let Some(n) = self.inner.inner.next(ctx) {
            if self.inner.prev.contains(n.hash())
                || self
                    .inner
                    .committed_nonces
                    .get(&n.sender())
                    .is_some_and(|nonce| n.nonce() <= *nonce)
            {
                continue;
            }
            self.inner.observed.push(*n.hash());
            return Some(n);
        }

        None
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        self.inner.inner.mark_invalid(sender, nonce);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Signed, TxEip1559};
    use alloy_primitives::{Signature, U256};
    use reth_optimism_node::txpool::OpPooledTransaction;
    use reth_optimism_primitives::OpTransactionSigned;
    use reth_payload_util::PayloadTransactionsFixed;
    use reth_primitives_traits::Recovered;

    fn pool_tx(sender: u8, nonce: u64, tip: u128) -> OpPooledTransaction {
        let tx = OpTransactionSigned::Eip1559(Signed::new_unhashed(
            TxEip1559 {
                nonce,
                max_priority_fee_per_gas: tip,
                max_fee_per_gas: tip + 10,
                ..Default::default()
            },
            Signature::new(U256::from(1), U256::from(1), false),
        ));
        OpPooledTransaction::try_from_consensus(Recovered::new_unchecked(
            tx,
            Address::with_last_byte(sender),
        ))
        .expect("pool transaction fixture")
    }

    #[test]
    fn skips_consumed_nonces_only_for_the_committed_sender() {
        let committed_tx = pool_tx(1, 3, 10);
        let replacement = pool_tx(1, 3, 12);
        let earlier = pool_tx(1, 2, 12);
        let next = pool_tx(1, 4, 12);
        let other_sender = pool_tx(2, 3, 13);
        assert_ne!(committed_tx.hash(), replacement.hash());

        let committed = CommittedState {
            transactions: vec![(0, committed_tx.clone_into_consensus())],
            ..Default::default()
        };
        let iter = PayloadTransactionsFixed::new(vec![
            committed_tx,
            replacement,
            earlier,
            other_sender.clone(),
            next.clone(),
        ]);
        let mut candidates = BestPayloadTxns::new(iter).with_committed(&committed);
        let mut candidates = candidates.guard();
        assert_eq!(
            candidates.next(()).expect("other sender").hash(),
            other_sender.hash()
        );
        assert_eq!(candidates.next(()).expect("next nonce").hash(), next.hash());
        assert!(candidates.next(()).is_none());
    }
}
