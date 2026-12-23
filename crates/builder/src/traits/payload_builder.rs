use alloy_primitives::B256;
use parking_lot::Mutex;
use reth_basic_payload_builder::{BuildArguments, BuildOutcome, PayloadBuilder};
use reth_node_api::PayloadBuilderError;
use std::{collections::HashMap, sync::Arc};

use crate::payload_builder_metrics::PayloadBuildMetrics;
use world_chain_primitives::access_list::FlashblockAccessList;

const MAX_REVERTED_PBH_TRANSACTIONS: usize = 4096;

#[derive(Debug)]
struct PbhFailure {
    prefix: Option<B256>,
    retried: bool,
}

/// Exact transactions rejected during construction of one payload.
#[derive(Debug, Default)]
pub struct RevertedPbhTransactions(Mutex<HashMap<B256, PbhFailure>>);

impl RevertedPbhTransactions {
    pub(crate) fn excludes(&self, hash: &B256, prefix: Option<B256>) -> bool {
        let reverted = self.0.lock();
        reverted.len() >= MAX_REVERTED_PBH_TRANSACTIONS
            || reverted
                .get(hash)
                .is_some_and(|failure| failure.retried || failure.prefix == prefix)
    }

    pub(crate) fn record(&self, hash: B256, prefix: Option<B256>) {
        let mut reverted = self.0.lock();
        if let Some(failure) = reverted.get_mut(&hash) {
            failure.retried |= failure.prefix != prefix;
            return;
        }
        if reverted.len() < MAX_REVERTED_PBH_TRANSACTIONS {
            reverted.insert(
                hash,
                PbhFailure {
                    prefix,
                    retried: false,
                },
            );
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
        current_payload.record(rejected, None);
        current_payload.record(rejected, None);
        assert!(current_payload.excludes(&rejected, None));
        assert!(!current_payload.excludes(&alternative, None));
        assert!(!next_payload.excludes(&rejected, None));

        let next_prefix = Some(B256::repeat_byte(2));
        assert!(!current_payload.excludes(&rejected, next_prefix));
        current_payload.record(rejected, next_prefix);
        assert!(current_payload.excludes(&rejected, Some(B256::repeat_byte(3))));

        for index in 1..=MAX_REVERTED_PBH_TRANSACTIONS {
            current_payload.record(B256::left_padding_from(&(index as u64).to_be_bytes()), None);
        }
        assert_eq!(
            current_payload.0.lock().len(),
            MAX_REVERTED_PBH_TRANSACTIONS
        );
        assert!(current_payload.excludes(&alternative, None));
    }
}
