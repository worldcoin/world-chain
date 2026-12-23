use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ::eyre::eyre::eyre;
use alloy_primitives::B256;
use futures::FutureExt;
use reth_basic_payload_builder::{
    HeaderForPayload, PayloadBuilder, PayloadConfig, PayloadState, PayloadTaskGuard, PrecachedState,
};
use reth_evm::cached::CachedReads;
use reth_optimism_node::OpBuiltPayload;
use reth_optimism_payload_builder::OpPayloadAttrs;
use reth_payload_builder::{BuildNewPayload, PayloadId, PayloadJobGenerator};
use reth_payload_primitives::{PayloadAttributes, PayloadBuilderError};
use reth_primitives_traits::NodePrimitives;
use reth_provider::{
    BlockReaderIdExt, CanonStateNotification, ChainSpecProvider, StateProviderFactory,
};
use reth_tasks::Runtime;
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use tracing::{debug, warn};
use world_chain_chainspec::WorldChainSpec;
use world_chain_p2p::protocol::handler::FlashblocksHandle;
use world_chain_primitives::{
    ed25519_dalek::SigningKey, p2p::Authorization, payload_id::force_op_payload_id_v3,
};

use crate::job::{CommittedPayloadState, ExecutedPrefix, FlashblocksPayloadJob};
use world_chain_builder::{
    signing_deadline::SigningDeadlines, traits::payload_builder::FlashblockPayloadBuilder,
};
use world_chain_primitives::flashblocks::{Flashblock, Flashblocks};
use world_chain_validator::coordinator::{CoordinatorSnapshot, FlashblocksExecutionCoordinator};

/// A type that initiates payload building jobs on the [`crate::builder::FlashblocksPayloadBuilder`].
pub struct FlashblocksPayloadJobGenerator<Client, Builder> {
    /// The client that can interact with the chain.
    client: Client,
    /// The task executor to spawn payload building tasks on.
    executor: Runtime,
    /// The configuration for the job generator.
    config: FlashblocksJobGeneratorConfig,
    /// The type responsible for building payloads.
    ///
    /// See [`PayloadBuilder`]
    builder: Builder,
    /// Stored `cached_reads` for new payload jobs.
    pre_cached: Option<PrecachedState>,
    /// An optional signing key used to override authorizations.
    override_authorizer_sk: Option<SigningKey>,
    /// Whether to publish payloads even when no authorization has been received.
    force_publish: bool,
    /// The P2P handler for flashblocks.
    p2p_handler: FlashblocksHandle,
    /// The current flashblocks state
    flashblocks_state: FlashblocksExecutionCoordinator,
    signing_deadlines: Option<SigningDeadlines>,
    grant_signer: Option<world_chain_signer::GrantSigner>,
    fallback_build_slot: Arc<Semaphore>,
}

impl<Client, Builder> FlashblocksPayloadJobGenerator<Client, Builder> {
    /// Creates a new [`WorldChainPayloadJobGenerator`] with the given config and custom
    /// [`PayloadBuilder`]
    #[allow(clippy::too_many_arguments)]
    pub fn with_builder(
        client: Client,
        executor: Runtime,
        config: FlashblocksJobGeneratorConfig,
        builder: Builder,
        p2p_handler: FlashblocksHandle,
        override_authorizer_sk: Option<SigningKey>,
        force_publish: bool,
        flashblocks_state: FlashblocksExecutionCoordinator,
    ) -> Self {
        Self {
            client,
            executor,
            config,
            builder,
            flashblocks_state,
            pre_cached: None,
            p2p_handler,
            signing_deadlines: None,
            grant_signer: None,
            fallback_build_slot: Arc::new(Semaphore::new(1)),
            override_authorizer_sk,
            force_publish,
        }
    }

    pub fn with_signing_deadlines(mut self, deadlines: Option<SigningDeadlines>) -> Self {
        self.signing_deadlines = deadlines;
        self
    }

    pub fn with_grant_signer(mut self, signer: Option<world_chain_signer::GrantSigner>) -> Self {
        self.grant_signer = signer;
        self
    }

    /// Returns the maximum duration a job should be allowed to run.
    ///
    /// This adheres to the following specification:
    /// > Client software SHOULD stop the updating process when either a call to engine_getPayload
    /// > with the build process's payloadId is made or SECONDS_PER_SLOT (12s in the Mainnet
    /// > configuration) have passed since the point in time identified by the timestamp parameter.
    ///
    /// See also <https://github.com/ethereum/execution-apis/blob/431cf72fd3403d946ca3e3afc36b973fc87e0e89/src/engine/paris.md?plain=1#L137>
    #[inline]
    fn max_job_duration(&self, unix_timestamp: u64) -> Duration {
        let duration_until_timestamp = duration_until(unix_timestamp);

        // safety in case clocks are bad
        let duration_until_timestamp = duration_until_timestamp.min(self.config.deadline * 3);

        self.config.deadline + duration_until_timestamp
    }

    /// Returns the [Instant](tokio::time::Instant) at which the job should be terminated because it
    /// is considered timed out.
    #[inline]
    fn job_deadline(&self, unix_timestamp: u64) -> tokio::time::Instant {
        tokio::time::Instant::now() + self.max_job_duration(unix_timestamp)
    }

    /// Returns a reference to the tasks type
    pub const fn tasks(&self) -> &Runtime {
        &self.executor
    }

    /// Returns the pre-cached reads for the given parent header if it matches the cached state's
    /// block.
    fn maybe_pre_cached(&self, parent: B256) -> Option<CachedReads> {
        self.pre_cached
            .as_ref()
            .filter(|pc| pc.block == parent)
            .map(|pc| pc.cached.clone())
    }
}

impl<Client, Builder> PayloadJobGenerator for FlashblocksPayloadJobGenerator<Client, Builder>
where
    Client: StateProviderFactory
        + BlockReaderIdExt<Header = HeaderForPayload<Builder::BuiltPayload>>
        + ChainSpecProvider<ChainSpec = WorldChainSpec>
        + Clone
        + Unpin
        + 'static,
    Builder: PayloadBuilder<BuiltPayload = OpBuiltPayload, Attributes = OpPayloadAttrs>
        + FlashblockPayloadBuilder
        + Unpin
        + Clone
        + 'static,
{
    type Job = FlashblocksPayloadJob<Builder>;

    fn new_payload_job(
        &self,
        mut input: BuildNewPayload<Builder::Attributes>,
        id: PayloadId,
    ) -> Result<Self::Job, PayloadBuilderError> {
        let id = force_op_payload_id_v3(id);

        let parent_header = if input.parent_hash.is_zero() {
            // Use latest header for genesis block case
            self.client
                .latest_header()
                .map_err(PayloadBuilderError::from)?
                .ok_or(PayloadBuilderError::MissingParentHeader(B256::ZERO))?
        } else {
            // Fetch specific header by hash
            self.client
                .sealed_header_by_hash(input.parent_hash)
                .map_err(PayloadBuilderError::from)?
                .ok_or(PayloadBuilderError::MissingParentHeader(input.parent_hash))?
        };

        let config = PayloadConfig::new(Arc::new(parent_header.clone()), input.attributes, id);

        let timestamp = config.attributes.timestamp();
        let abandoned = self.p2p_handler.is_abandoned_local_slot(timestamp);
        let until = self.job_deadline(timestamp);
        if let Some(deadlines) = &self.signing_deadlines {
            let lease = deadlines
                .register(id, until.into_std())
                .map_err(|error| PayloadBuilderError::other(std::io::Error::other(error)))?;
            input.resources = input
                .resources
                .with_lease(reth_payload_builder::PayloadBuilderLease::new(lease));
        }
        let deadline = Box::pin(tokio::time::sleep_until(until));
        let flashblock_deadline = Box::pin(tokio::time::sleep(self.config.interval));
        let recommit_interval = tokio::time::interval(self.config.recommitment_interval);

        let cached_reads = self.maybe_pre_cached(parent_header.hash());

        let payload_task_guard = PayloadTaskGuard::new(self.config.max_payload_tasks);

        let maybe_pre_state = if abandoned {
            None
        } else {
            executed_prefix(&self.flashblocks_state, id, parent_header.hash(), None)?
        };

        let payload_id = config.payload_id();
        let remote_grant = self.grant_signer.is_some();
        let pending_grant = if let Some(signer) = &self.grant_signer
            && !config.attributes.no_tx_pool.unwrap_or(false)
        {
            match self
                .p2p_handler
                .request_grant_until(signer.clone(), payload_id, timestamp, until)
            {
                Ok(pending) => Some(pending),
                Err(error) => {
                    self.p2p_handler
                        .ctx
                        .metrics
                        .publishing_signing_failed
                        .increment(1);
                    self.p2p_handler
                        .ctx
                        .metrics
                        .publishing_disabled
                        .increment(1);
                    warn!(target: "flashblocks::payload_builder", %error, "grant unavailable; starting execution-only payload job");
                    None
                }
            }
        } else {
            None
        };
        let authorization = if !remote_grant && !abandoned && self.p2p_handler.can_publish() {
            self.p2p_handler
                .take_build_authorization(payload_id, timestamp)
        } else {
            None
        };

        let can_override = self.force_publish || authorization.is_some();

        let authorization = match (
            &self.override_authorizer_sk,
            self.p2p_handler.builder_sk().ok(),
            can_override,
        ) {
            (Some(override_authorizer_sk), Some(builder_sk), true) => Some(Authorization::new(
                payload_id,
                timestamp,
                override_authorizer_sk,
                builder_sk.verifying_key(),
            )),
            _ => authorization,
        };

        let mut authorization = authorization.filter(|_| self.p2p_handler.can_publish());

        let publishing_lease = if let Some(auth) = authorization {
            // Notify the P2P handler to start publishing for this authorization
            match self.p2p_handler.start_publishing_until(auth, until) {
                Ok(lease) => Some(lease),
                Err(error) => {
                    self.p2p_handler
                        .ctx
                        .metrics
                        .publishing_disabled
                        .increment(1);
                    self.p2p_handler
                        .ctx
                        .metrics
                        .publishing_signing_failed
                        .increment(1);
                    warn!(target: "flashblocks::payload_builder", %error, "publication unavailable; starting execution-only payload job");
                    authorization = None;
                    None
                }
            }
        } else {
            None
        };

        let pending_prefix = (!config.attributes.no_tx_pool.unwrap_or(false)
            && (authorization.is_some() || pending_grant.is_some())
            && self
                .p2p_handler
                .received_prefix_head(id, timestamp)
                .is_some_and(|(index, hash)| {
                    maybe_pre_state.as_ref().is_none_or(|(payload, next, _)| {
                        payload.block().hash() != hash || index.checked_add(1) != Some(*next)
                    })
                }))
        .then(|| {
            await_executed_prefix(
                self.flashblocks_state.clone(),
                self.p2p_handler.clone(),
                id,
                timestamp,
                parent_header.hash(),
                until.min(Instant::now() + self.config.interval),
            )
            .boxed()
        });

        // Use the last executed prefix as a starting point for local execution.
        let (pre_state, index, access_list) = maybe_pre_state
            .map(|(pre_state, index, access_list)| (Some(pre_state), index, access_list))
            .unwrap_or((None, 0, None));

        let committed_payload = if let (Some(pre_state), access_list) = (pre_state, access_list) {
            CommittedPayloadState::from((PayloadState::Frozen(pre_state), access_list))
        } else {
            CommittedPayloadState::Empty
        };

        let best_payload = if committed_payload.is_frozen() {
            (
                PayloadState::Frozen(committed_payload.clone_payload().unwrap()),
                committed_payload
                    .access_list()
                    .cloned()
                    .map(|a| a.access_list),
            )
        } else {
            (PayloadState::Missing, None)
        };

        let mut job = FlashblocksPayloadJob {
            config,
            pending_prefix,
            pending_grant,
            _publishing_lease: publishing_lease,
            pending_publication: None,
            publishing_clearance: None,
            executor: self.executor.clone(),
            deadline,
            committed_payload,
            flashblock_interval: self.config.interval,
            flashblock_deadline,
            recommit_interval,
            best_payload,
            pending_block: None,
            cached_reads,
            payload_task_guard,
            reverted_pbh: Default::default(),
            fallback_build_slot: self.fallback_build_slot.clone(),
            builder: self.builder.clone(),
            authorization,
            p2p_handler: self.p2p_handler.clone(),
            flashblocks_state: self.flashblocks_state.clone(),
            block_index: index,
            execution_cache: input.resources.take_execution_cache(),
            state_root_handle: input.resources.take_state_root_handle(),
            leases: input.resources.take_leases(),
        };

        // start the first job right away
        job.spawn_build_job();

        Ok(job)
    }

    fn on_new_state<N: NodePrimitives>(&mut self, new_state: CanonStateNotification<N>) {
        let mut cached = CachedReads::default();

        // extract the state from the notification and put it into the cache
        let committed = new_state.committed();
        let new_execution_outcome = committed.execution_outcome();
        for (addr, acc) in new_execution_outcome.bundle_accounts_iter() {
            if let Some(info) = acc.info.clone() {
                // we want pre cache existing accounts and their storage
                // this only includes changed accounts and storage but is better than nothing
                let storage = acc
                    .storage
                    .iter()
                    .map(|(key, slot)| (*key, slot.present_value))
                    .collect();
                cached.insert_account(addr, info, storage);
            }
        }

        self.pre_cached = Some(PrecachedState {
            block: committed.tip().hash(),
            cached,
        });
    }
}

fn executed_prefix(
    coordinator: &FlashblocksExecutionCoordinator,
    id: PayloadId,
    parent: B256,
    expected: Option<(u64, B256)>,
) -> Result<Option<ExecutedPrefix>, PayloadBuilderError> {
    let CoordinatorSnapshot {
        latest_payload: payload,
        flashblocks,
    } = coordinator.snapshot();

    let Some((latest, index)) = payload.filter(|(latest, index)| {
        latest.id() == id
            && latest.block().parent_hash == parent
            && expected.is_none_or(|(expected_index, hash)| {
                *index == expected_index && latest.block().hash() == hash
            })
    }) else {
        return Ok(None);
    };

    let payload_hash = latest.block().hash();
    let executed_pos = usize::try_from(index).map_err(PayloadBuilderError::other)?;
    if flashblocks
        .flashblocks()
        .get(executed_pos)
        .is_none_or(|frame| frame.diff().block_hash != payload_hash)
    {
        return Err(PayloadBuilderError::Other(
            eyre!("No flashblock matching payload hash {payload_hash} at index {index}").into(),
        ));
    }

    let composed_flashblock = Flashblock::reduce(Flashblocks(
        flashblocks.flashblocks()[..=executed_pos].to_vec(),
    ))
    .map_err(|e| PayloadBuilderError::Other(eyre!("Failed to reduce flashblocks: {}", e).into()))?;

    // If we have a pre-confirmed state, we can use it to build the payload
    debug!(target: "flashblocks::payload_builder", payload_id = %id, "Using pre-confirmed state for payload");

    Ok(Some((
        latest,
        composed_flashblock.flashblock().index + 1,
        composed_flashblock
            .diff()
            .access_list_data
            .as_ref()
            .map(|d| d.access_list.clone()),
    )))
}

async fn await_executed_prefix(
    coordinator: FlashblocksExecutionCoordinator,
    p2p: FlashblocksHandle,
    id: PayloadId,
    timestamp: u64,
    parent: B256,
    until: Instant,
) -> Result<Option<ExecutedPrefix>, PayloadBuilderError> {
    let mut progress = coordinator.pending_block();
    timeout_at(until, async {
        loop {
            let Some((index, hash)) = p2p.received_prefix_head(id, timestamp) else {
                return Ok(None);
            };
            if let Some(prefix) = executed_prefix(&coordinator, id, parent, Some((index, hash)))? {
                return Ok(Some(prefix));
            }
            if progress.changed().await.is_err() {
                return Err(PayloadBuilderError::ChannelClosed);
            }
        }
    })
    .await
    .unwrap_or(Ok(None))
}

/// Settings for the [`FlashblockJobGenerator`]
#[derive(Debug, Clone)]
pub struct FlashblocksJobGeneratorConfig {
    /// The interval at which the job should build a new payload after the last.
    interval: Duration,
    /// The interval at which the job should recommit to the transaction pool.
    recommitment_interval: Duration,
    /// The maximum number of concurrent payload build tasks.
    max_payload_tasks: usize,
    /// The deadline for when the payload builder job should resolve.
    ///
    /// By default this is [`SLOT_DURATION`]: 12s
    deadline: Duration,
}

// === impl Flashblocks ===

impl FlashblocksJobGeneratorConfig {
    /// Sets the interval at which the job should build a new payload after the last.
    pub const fn interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Sets the deadline when this job should resolve.
    pub const fn deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Sets the recommitment interval at which the job should re-commit to the transaction pool.
    pub const fn recommitment_interval(mut self, interval: Duration) -> Self {
        self.recommitment_interval = interval;
        self
    }

    /// Sets the maximum number of concurrent payload build tasks.
    pub const fn max_payload_tasks(mut self, max: usize) -> Self {
        self.max_payload_tasks = max;
        self
    }
}

impl Default for FlashblocksJobGeneratorConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_millis(200),
            recommitment_interval: Duration::from_millis(50),
            deadline: Duration::from_secs(2),
            max_payload_tasks: 4,
        }
    }
}

/// Returns the duration until the given unix timestamp in seconds.
///
/// Returns `Duration::ZERO` if the given timestamp is in the past.
fn duration_until(unix_timestamp_secs: u64) -> Duration {
    let unix_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let timestamp = Duration::from_secs(unix_timestamp_secs);
    timestamp.saturating_sub(unix_now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use world_chain_primitives::{
        p2p::AuthorizedPayload,
        primitives::{ExecutionPayloadBaseV1, FlashblocksPayloadV1},
    };

    #[tokio::test]
    async fn catchup_resumes_from_the_exact_executed_prefix_with_its_access_list() {
        use world_chain_test_utils::builder::{
            BenchProvider, CHAIN_SPEC, EVM_CONFIG, build_flashblock_sequence_fixture_eth_transfers,
        };
        use world_chain_validator::{
            coordinator::process_flashblock,
            flashblock_validation_metrics::FlashblockValidationMetrics,
        };

        let key = SigningKey::from_bytes(&[7; 32]);
        let p2p = FlashblocksHandle::new(key.verifying_key(), Some(key.clone()));
        let (pending, _) = tokio::sync::watch::channel(None);
        let coordinator = FlashblocksExecutionCoordinator::new(p2p.clone(), pending.clone());
        let frames = build_flashblock_sequence_fixture_eth_transfers(2, 1, true);
        let base = frames[0].base.as_ref().unwrap();
        let parent = base.parent_hash;
        let timestamp = base.timestamp;
        let id = frames[0].payload_id;
        let grant = Authorization::new(id, timestamp, &key, key.verifying_key());
        p2p.start_publishing(grant).unwrap();
        for frame in &frames {
            p2p.publish_new(AuthorizedPayload::new(&key, grant, frame.clone()))
                .unwrap();
        }
        let expected = frames[1].diff.block_hash;
        assert_eq!(p2p.received_prefix_head(id, timestamp), Some((1, expected)));

        let mut catchup = std::pin::pin!(await_executed_prefix(
            coordinator.clone(),
            p2p,
            id,
            timestamp,
            parent,
            Instant::now() + Duration::from_secs(2),
        ));
        assert!(futures::poll!(&mut catchup).is_pending());

        let provider = BenchProvider::new();
        let metrics = Arc::new(FlashblockValidationMetrics::default());
        let composed = Flashblock::reduce(Flashblocks(
            frames
                .iter()
                .map(|frame| Flashblock {
                    flashblock: frame.clone(),
                })
                .collect(),
        ))
        .unwrap();
        let expected_access_list = &composed
            .diff()
            .access_list_data
            .as_ref()
            .unwrap()
            .access_list;
        for (index, frame) in frames.into_iter().enumerate() {
            process_flashblock(
                provider.clone(),
                &EVM_CONFIG,
                &coordinator,
                CHAIN_SPEC.clone(),
                frame,
                pending.clone(),
                metrics.clone(),
            )
            .unwrap();
            if index == 0 {
                assert!(futures::poll!(&mut catchup).is_pending());
            }
        }
        let (payload, index, access_list) = catchup.await.unwrap().unwrap();
        assert_eq!(payload.block().hash(), expected);
        assert_eq!(index, 2);
        assert_eq!(access_list.as_ref(), Some(expected_access_list));
    }

    #[tokio::test]
    async fn an_unexecuted_received_prefix_does_not_extend_the_publication_wait() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let p2p = FlashblocksHandle::new(key.verifying_key(), Some(key.clone()));
        let (pending, _) = tokio::sync::watch::channel(None);
        let coordinator = FlashblocksExecutionCoordinator::new(p2p.clone(), pending);
        let id = PayloadId::new([1; 8]);
        let parent = B256::repeat_byte(2);
        let timestamp = 1;
        let grant = Authorization::new(id, timestamp, &key, key.verifying_key());
        p2p.start_publishing(grant).unwrap();
        let mut frame = FlashblocksPayloadV1 {
            payload_id: id,
            base: Some(ExecutionPayloadBaseV1 {
                parent_hash: parent,
                timestamp,
                ..Default::default()
            }),
            ..Default::default()
        };
        frame.diff.block_hash = B256::repeat_byte(3);
        p2p.publish_new(AuthorizedPayload::new(&key, grant, frame))
            .unwrap();
        assert_eq!(
            p2p.received_prefix_head(id, timestamp),
            Some((0, B256::repeat_byte(3)))
        );

        let until = Instant::now() + Duration::from_millis(20);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            await_executed_prefix(coordinator, p2p, id, timestamp, parent, until),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(Instant::now() >= until);
        assert!(result.is_none());
    }
}
