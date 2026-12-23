use alloy_primitives::B256;
use alloy_rpc_types_engine::PayloadId;
use parking_lot::Mutex;
use reth_basic_payload_builder::{BuildArguments, BuildOutcome, PayloadBuilder};
use reth_node_api::PayloadBuilderError;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use crate::payload_builder_metrics::PayloadBuildMetrics;
use world_chain_primitives::access_list::FlashblockAccessList;

const MAX_REVERTED_PBH_TRANSACTIONS: usize = 4096;

#[derive(Debug)]
struct PbhFailure {
    prefix: Option<B256>,
    retried: bool,
}

#[derive(Debug, Default)]
struct PbhRejections {
    active_prefix: Option<B256>,
    failures: HashMap<B256, PbhFailure>,
    discarded_gas: u64,
    work_limit: Option<u64>,
}

/// Rejected transactions and discarded execution work for one payload job.
#[derive(Debug, Default)]
pub struct RevertedPbhTransactions(Mutex<PbhRejections>);

impl RevertedPbhTransactions {
    /// Set the committed prefix before spawning its workers.
    pub fn set_prefix(&self, prefix: Option<B256>) {
        self.0.lock().active_prefix = prefix;
    }

    pub(crate) fn excludes(&self, hash: &B256, prefix: Option<B256>, work_limit: u64) -> bool {
        let mut reverted = self.0.lock();
        let work_limit = *reverted.work_limit.get_or_insert(work_limit);
        // Already-running workers can each finish one attempt after the work limit is crossed.
        reverted.active_prefix != prefix
            || reverted.discarded_gas >= work_limit
            || reverted.failures.len() >= MAX_REVERTED_PBH_TRANSACTIONS
            || reverted
                .failures
                .get(hash)
                .is_some_and(|failure| failure.retried || failure.prefix == prefix)
    }

    pub(crate) fn record(&self, hash: B256, prefix: Option<B256>, gas_spent: u64) {
        let mut reverted = self.0.lock();
        reverted.discarded_gas = reverted.discarded_gas.saturating_add(gas_spent);
        if reverted.active_prefix != prefix {
            return;
        }
        if let Some(failure) = reverted.failures.get_mut(&hash) {
            failure.retried |= failure.prefix != prefix;
            return;
        }
        if reverted.failures.len() < MAX_REVERTED_PBH_TRANSACTIONS {
            reverted.failures.insert(
                hash,
                PbhFailure {
                    prefix,
                    retried: false,
                },
            );
            if reverted.failures.len() == MAX_REVERTED_PBH_TRANSACTIONS {
                tracing::warn!(target: "flashblocks::payload_builder", "PBH rejection limit reached for this payload");
            }
        }
    }
}

/// Locates basic-job rejection state while a builder resource lease owns it.
#[derive(Clone, Debug, Default)]
pub struct RevertedPbhJobs(Arc<Mutex<HashMap<PayloadId, Weak<RevertedPbhTransactions>>>>);

impl RevertedPbhJobs {
    pub fn lease(&self, id: PayloadId) -> Arc<RevertedPbhTransactions> {
        let mut jobs = self.0.lock();
        jobs.retain(|_, state| state.strong_count() > 0);
        if let Some(state) = jobs.get(&id).and_then(Weak::upgrade) {
            return state;
        }
        let state = Arc::new(RevertedPbhTransactions::default());
        jobs.insert(id, Arc::downgrade(&state));
        state
    }

    pub(crate) fn get(&self, id: PayloadId) -> Option<Arc<RevertedPbhTransactions>> {
        self.0.lock().get(&id).and_then(Weak::upgrade)
    }
}

pub trait FlashblockPayloadBuilder: PayloadBuilder + Send + Sync + Clone {
    fn payload_build_metrics(&self) -> Arc<PayloadBuildMetrics>;

    fn basic_pbh_jobs(&self) -> RevertedPbhJobs;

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
        current_payload.record(rejected, None, 1);
        current_payload.record(rejected, None, 1);
        assert!(current_payload.excludes(&rejected, None, u64::MAX));
        assert!(!current_payload.excludes(&alternative, None, u64::MAX));
        assert!(!next_payload.excludes(&rejected, None, u64::MAX));

        let next_prefix = Some(B256::repeat_byte(2));
        current_payload.set_prefix(next_prefix);
        assert!(!current_payload.excludes(&rejected, next_prefix, u64::MAX));
        current_payload.record(rejected, next_prefix, 1);
        let later_prefix = Some(B256::repeat_byte(3));
        current_payload.set_prefix(later_prefix);
        assert!(current_payload.excludes(&rejected, later_prefix, u64::MAX));

        for index in 1..=MAX_REVERTED_PBH_TRANSACTIONS {
            current_payload.record(
                B256::left_padding_from(&(index as u64).to_be_bytes()),
                later_prefix,
                1,
            );
        }
        assert_eq!(
            current_payload.0.lock().failures.len(),
            MAX_REVERTED_PBH_TRANSACTIONS
        );
        assert!(current_payload.excludes(&alternative, later_prefix, u64::MAX));
    }

    #[test]
    fn late_failure_spends_work_but_cannot_consume_the_active_prefix_retry() {
        let tracker = RevertedPbhTransactions::default();
        let wrapper = B256::repeat_byte(4);
        let other = B256::repeat_byte(5);
        let latest = Some(B256::repeat_byte(1));
        tracker.set_prefix(latest);
        tracker.record(wrapper, latest, 4);
        tracker.record(wrapper, None, 5);
        tracker.record(other, None, 1);

        assert!(tracker.excludes(&wrapper, latest, u64::MAX));
        assert_eq!(tracker.0.lock().discarded_gas, 10);
        assert!(!tracker.excludes(&other, latest, u64::MAX));

        let next = Some(B256::repeat_byte(2));
        tracker.set_prefix(next);
        assert!(!tracker.excludes(&wrapper, next, u64::MAX));
        tracker.record(wrapper, next, 1);
        let later = Some(B256::repeat_byte(3));
        tracker.set_prefix(later);
        assert!(tracker.excludes(&wrapper, later, u64::MAX));
        assert!(!tracker.excludes(&other, later, u64::MAX));
    }

    #[test]
    fn discarded_work_limit_survives_a_committed_prefix() {
        let tracker = RevertedPbhTransactions::default();
        let failed = B256::repeat_byte(1);
        let other = B256::repeat_byte(2);
        let next_prefix = Some(B256::repeat_byte(3));

        assert!(!tracker.excludes(&failed, None, 70));
        tracker.record(failed, None, 50);
        tracker.set_prefix(next_prefix);
        assert!(!tracker.excludes(&other, next_prefix, 35));
        tracker.record(failed, next_prefix, 20);
        assert!(tracker.excludes(&other, next_prefix, 100));
    }

    #[test]
    fn basic_job_workers_share_failures_only_while_a_lease_is_alive() {
        let jobs = RevertedPbhJobs::default();
        let id = PayloadId::default();
        let hash = B256::repeat_byte(1);
        let lease = jobs.lease(id);
        jobs.get(id).unwrap().record(hash, None, 10);
        assert!(jobs.get(id).unwrap().excludes(&hash, None, u64::MAX));
        assert!(jobs.lease(id).excludes(&hash, None, u64::MAX));
        assert!(
            !jobs
                .lease(PayloadId::new([2; 8]))
                .excludes(&hash, None, u64::MAX)
        );

        drop(lease);
        assert!(jobs.get(id).is_none());
        assert!(!jobs.lease(id).excludes(&hash, None, u64::MAX));
    }
}
