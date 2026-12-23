use alloy_primitives::B256;
use parking_lot::Mutex;
use reth_basic_payload_builder::{BuildArguments, BuildOutcome, PayloadBuilder};
use reth_node_api::PayloadBuilderError;
use std::{collections::HashSet, sync::Arc};

use crate::payload_builder_metrics::PayloadBuildMetrics;
use world_chain_primitives::access_list::FlashblockAccessList;

const MAX_REVERTED_PBH_TRANSACTIONS: usize = 4096;

/// Exact transactions rejected during construction of one payload.
#[derive(Debug, Default)]
pub struct RevertedPbhTransactions(Mutex<HashSet<B256>>);

impl RevertedPbhTransactions {
    pub(crate) fn excludes(&self, hash: &B256) -> bool {
        let reverted = self.0.lock();
        reverted.len() >= MAX_REVERTED_PBH_TRANSACTIONS || reverted.contains(hash)
    }

    pub(crate) fn record(&self, hash: B256) {
        let mut reverted = self.0.lock();
        if reverted.len() < MAX_REVERTED_PBH_TRANSACTIONS {
            reverted.insert(hash);
            if reverted.len() == MAX_REVERTED_PBH_TRANSACTIONS {
                tracing::warn!(target: "flashblocks::payload_builder", "PBH rejection limit reached for this payload");
            }
        }
    }
}

pub trait FlashblockPayloadBuilder: PayloadBuilder + Send + Sync + Clone {
    fn payload_build_metrics(&self) -> Arc<PayloadBuildMetrics>;

    /// Tries to build a transaction payload using provided arguments.
    ///
    /// Constructs a transaction payload based on the given arguments,
    /// returning a `Result` indicating success or an error if building fails.
    ///
    /// # Arguments
    ///
    /// - `args`: Build arguments containing necessary components.
    ///
    /// # Returns
    ///
    /// A `Result` indicating the build outcome, and block access list or an error.
    fn try_build_with_precommit(
        &self,
        args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
        committed_payload: Option<&Self::BuiltPayload>,
        reverted_pbh: &RevertedPbhTransactions,
    ) -> Result<
        (
            BuildOutcome<Self::BuiltPayload>,
            Option<FlashblockAccessList>,
        ),
        PayloadBuilderError,
    >;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_only_the_reverted_wrapper_until_the_rejection_limit() {
        let current_payload = RevertedPbhTransactions::default();
        let next_payload = RevertedPbhTransactions::default();
        let rejected = B256::ZERO;
        let alternative = B256::repeat_byte(1);
        current_payload.record(rejected);
        current_payload.record(rejected);
        assert!(current_payload.excludes(&rejected));
        assert!(!current_payload.excludes(&alternative));
        assert!(!next_payload.excludes(&rejected));

        for index in 1..=MAX_REVERTED_PBH_TRANSACTIONS {
            current_payload.record(B256::left_padding_from(&(index as u64).to_be_bytes()));
        }
        assert_eq!(
            current_payload.0.lock().len(),
            MAX_REVERTED_PBH_TRANSACTIONS
        );
        assert!(current_payload.excludes(&alternative));
    }
}
