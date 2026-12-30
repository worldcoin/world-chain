use reth_payload_builder::{
    BuildNewPayload, PayloadBuilderLease, PayloadId, PayloadJob, PayloadJobGenerator,
};
use reth_payload_primitives::{PayloadAttributes, PayloadBuilderError};
use reth_primitives_traits::NodePrimitives;
use reth_provider::CanonStateNotification;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use world_chain_builder::{
    signing_deadline::SigningDeadlines, traits::payload_builder::RevertedPbhJobs,
};

pub(crate) fn payload_deadline(
    timestamp: u64,
    duration: Duration,
) -> Result<Instant, PayloadBuilderError> {
    let now = Instant::now();
    let timestamp = UNIX_EPOCH
        .checked_add(Duration::from_secs(timestamp))
        .ok_or_else(|| {
            PayloadBuilderError::other(std::io::Error::other("payload timestamp overflow"))
        })?;
    Ok(now
        + duration
        + timestamp
            .duration_since(SystemTime::now())
            .unwrap_or_default()
            .min(duration * 3))
}

/// Basic Reth jobs retain signing budgets and PBH rejections through resource leases.
pub struct DeadlineGenerator<G> {
    inner: G,
    deadlines: Option<SigningDeadlines>,
    duration: Duration,
    basic_pbh_jobs: RevertedPbhJobs,
}

impl<G> DeadlineGenerator<G> {
    pub fn new(
        inner: G,
        deadlines: Option<SigningDeadlines>,
        duration: Duration,
        basic_pbh_jobs: RevertedPbhJobs,
    ) -> Self {
        Self {
            inner,
            deadlines,
            duration,
            basic_pbh_jobs,
        }
    }
}

impl<G: PayloadJobGenerator> PayloadJobGenerator for DeadlineGenerator<G> {
    type Job = G::Job;
    fn new_payload_job(
        &self,
        mut input: BuildNewPayload<<Self::Job as PayloadJob>::PayloadAttributes>,
        id: PayloadId,
    ) -> Result<Self::Job, PayloadBuilderError> {
        if let Some(deadlines) = &self.deadlines {
            // Start before parent lookup: this cannot extend Reth's later internal deadline.
            let until = payload_deadline(input.attributes.timestamp(), self.duration)?;
            let lease = deadlines
                .register(id, until)
                .map_err(|error| PayloadBuilderError::other(std::io::Error::other(error)))?;
            input.resources = input.resources.with_lease(PayloadBuilderLease::new(lease));
        }
        let lease = self.basic_pbh_jobs.lease(id);
        input.resources = input.resources.with_lease(PayloadBuilderLease::new(lease));
        self.inner.new_payload_job(input, id)
    }
    fn on_new_state<N: NodePrimitives>(&mut self, state: CanonStateNotification<N>) {
        self.inner.on_new_state(state);
    }
}
