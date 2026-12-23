use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use crate::generator::await_executed_prefix;
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{B256, ruint::aliases::U256};
use futures::{
    FutureExt,
    future::{BoxFuture, Either, select},
};
use reth_basic_payload_builder::{
    BuildArguments, BuildOutcome, HeaderForPayload, PayloadBuilder, PayloadConfig, PayloadState,
    PayloadTaskGuard, PendingPayload, ResolveBestPayload,
};
use reth_evm::cached::CachedReads;
use reth_execution_cache::SavedCache;
use reth_optimism_payload_builder::{OpBuiltPayload, OpPayloadAttrs};
use reth_payload_builder::{KeepPayloadJobAlive, PayloadBuilderLease, PayloadJob};
use reth_payload_primitives::{BuiltPayload, PayloadAttributes, PayloadBuilderError, PayloadKind};
use reth_primitives_traits::BlockBody;
use reth_tasks::{CancelOnDrop, Runtime};
use reth_trie_parallel::state_root_task::PayloadStateRootHandle;
use tokio::{
    sync::{Semaphore, oneshot},
    time::{Instant, Interval, Sleep, timeout_at},
};
use tracing::{debug, error, info, span, trace, warn};
use world_chain_builder::traits::payload_builder::{
    FlashblockPayloadBuilder, RevertedPbhTransactions,
};
use world_chain_p2p::protocol::{error::FlashblocksP2PError, handler::FlashblocksHandle};
use world_chain_primitives::{
    access_list::{FlashblockAccessList, FlashblockAccessListData},
    flashblocks::Flashblock,
    p2p::{Authorization, AuthorizedPayload},
    primitives::FlashblocksPayloadV1,
};
use world_chain_validator::coordinator::FlashblocksExecutionCoordinator;

const MAX_SEALING_GRACE: Duration = Duration::from_millis(200);

pub(crate) type ExecutedPrefix = (OpBuiltPayload, u64, Option<FlashblockAccessList>);
type PendingPrefix = BoxFuture<'static, Result<Option<ExecutedPrefix>, PayloadBuilderError>>;

#[cfg(test)]
mod tests;

/// A future that resolves to the result of the block building job.
#[derive(Debug)]
pub struct FlashblocksPendingPayload<P> {
    /// The marker to cancel the job on drop
    _cancel: CancelOnDrop,
    /// The build outcome channel.
    ///
    /// This is intentionally identical in shape to [`PendingPayload`]'s channel so the
    /// conversion into reth's type is a plain field move (see the [`From`] impl below).
    payload: oneshot::Receiver<Result<BuildOutcome<P>, PayloadBuilderError>>,
    /// Side channel for the access list produced alongside a successful build.
    ///
    /// The build task sends the access list *before* the outcome, so once [`Self::payload`]
    /// resolves `Ok` this receiver is guaranteed to already hold the access list — or to be
    /// closed if the build produced `None`.
    access_list: oneshot::Receiver<FlashblockAccessList>,
}

impl<P> From<FlashblocksPendingPayload<P>> for PendingPayload<P> {
    /// Converts into reth's [`PendingPayload`] by handing over the outcome channel directly.
    ///
    /// The flashblocks access list is only needed while the job drives its own build loop, so
    /// it is dropped here.
    fn from(value: FlashblocksPendingPayload<P>) -> Self {
        PendingPayload::new(value._cancel, value.payload)
    }
}

impl<P> FlashblocksPendingPayload<P> {
    /// Constructs a [`FlashblocksPendingPayload`] future.
    pub const fn new(
        cancel: CancelOnDrop,
        payload: oneshot::Receiver<Result<BuildOutcome<P>, PayloadBuilderError>>,
        access_list: oneshot::Receiver<FlashblockAccessList>,
    ) -> Self {
        Self {
            _cancel: cancel,
            payload,
            access_list,
        }
    }
}

impl<P> Future for FlashblocksPendingPayload<P> {
    type Output = Result<(BuildOutcome<P>, Option<FlashblockAccessList>), PayloadBuilderError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let outcome = ready!(self.payload.poll_unpin(cx))
            .map_err(PayloadBuilderError::from)
            .and_then(|outcome| outcome);

        // The access list (if any) is guaranteed to be available once the outcome resolves, as
        // the build task sends it first. A closed channel simply means there was none.
        Poll::Ready(outcome.map(|outcome| (outcome, self.access_list.try_recv().ok())))
    }
}

#[derive(Clone)]
pub enum CommittedPayloadState<P> {
    Frozen {
        payload: P,
        access_list: Option<FlashblockAccessListData>,
    },
    Best {
        payload: P,
        access_list: Option<FlashblockAccessListData>,
    },
    Empty,
}

impl<P: BuiltPayload> CommittedPayloadState<P> {
    pub fn payload(&self) -> Option<&P> {
        match self {
            CommittedPayloadState::Frozen { payload, .. } => Some(payload),
            CommittedPayloadState::Best { payload, .. } => Some(payload),
            CommittedPayloadState::Empty => None,
        }
    }

    pub fn block_hash(&self) -> Option<B256> {
        match self {
            CommittedPayloadState::Frozen { payload, .. } => Some(payload.block().hash()),
            CommittedPayloadState::Best { payload, .. } => Some(payload.block().hash()),
            CommittedPayloadState::Empty => None,
        }
    }

    pub fn is_frozen(&self) -> bool {
        matches!(self, CommittedPayloadState::Frozen { .. })
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, CommittedPayloadState::Empty)
    }

    pub fn fees(&self) -> Option<U256> {
        match self {
            CommittedPayloadState::Frozen { payload, .. } => Some(payload.fees()),
            CommittedPayloadState::Best { payload, .. } => Some(payload.fees()),
            CommittedPayloadState::Empty => None,
        }
    }

    pub fn access_list(&self) -> Option<&FlashblockAccessListData> {
        match self {
            CommittedPayloadState::Frozen { access_list, .. } => access_list.as_ref(),
            CommittedPayloadState::Best { access_list, .. } => access_list.as_ref(),
            CommittedPayloadState::Empty => None,
        }
    }

    pub fn take_access_list(&mut self) -> Option<FlashblockAccessListData> {
        match self {
            CommittedPayloadState::Frozen { access_list, .. } => {
                access_list.as_mut().map(|a| FlashblockAccessListData {
                    access_list_hash: a.access_list_hash,
                    access_list: core::mem::take(&mut a.access_list),
                })
            }
            CommittedPayloadState::Best { access_list, .. } => {
                access_list.as_mut().map(|a| FlashblockAccessListData {
                    access_list_hash: a.access_list_hash,
                    access_list: core::mem::take(&mut a.access_list),
                })
            }
            CommittedPayloadState::Empty => None,
        }
    }

    pub fn clone_payload(&self) -> Option<P>
    where
        P: Clone,
    {
        match self {
            CommittedPayloadState::Frozen { payload, .. }
            | CommittedPayloadState::Best { payload, .. } => Some(payload.clone()),
            CommittedPayloadState::Empty => None,
        }
    }
}

impl<P> From<(PayloadState<P>, Option<FlashblockAccessList>)> for CommittedPayloadState<P>
where
    P: Clone,
{
    fn from((state, access_list): (PayloadState<P>, Option<FlashblockAccessList>)) -> Self {
        let access_list_data = access_list.map(|access_list| FlashblockAccessListData {
            access_list_hash: world_chain_primitives::access_list::access_list_hash(&access_list),
            access_list,
        });
        match state {
            PayloadState::Frozen(payload) => CommittedPayloadState::Frozen {
                payload: payload.clone(),
                access_list: access_list_data,
            },
            PayloadState::Best(payload) => CommittedPayloadState::Best {
                payload: payload.clone(),
                access_list: access_list_data,
            },
            PayloadState::Missing => {
                panic!("Cannot convert Missing payload state to CommittedPayloadState")
            }
        }
    }
}

/// One owned frame awaiting signing before its payload can be committed.
pub(crate) struct PendingPublication {
    signing: futures::future::BoxFuture<
        'static,
        Result<AuthorizedPayload<FlashblocksPayloadV1>, FlashblocksP2PError>,
    >,
    payload: OpBuiltPayload,
    access_list: Option<FlashblockAccessList>,
}

/// A payload job that continuously spawns new build tasks at regular intervals, each building on top of the previous `best_payload`.
///
/// This type is a [`PayloadJob`] and [`Future`] that terminates when the deadline is reached or
/// when the job is resolved: [`PayloadJob::resolve`].
///
/// This [`FlashblocksPayloadJob`] implementation spawns new payload build tasks at fixed intervals. Each new build
/// task uses the current `best_payload` as an absolute prestate, allowing for each successive build to be a pre-commitment to the next.
///
/// The spawning continues until the job is resolved, the deadline is reached, or the built payload
/// is marked as frozen: [`BuildOutcome::Freeze`]. Once a frozen payload is returned, no additional
/// payloads will be built and this future will wait to be resolved: [`PayloadJob::resolve`] or
/// terminated if the deadline is reached.
pub struct FlashblocksPayloadJob<Builder: PayloadBuilder> {
    pub(crate) pending_prefix: Option<PendingPrefix>,
    pub(crate) prefix_wait_until: Option<Instant>,
    pub(crate) pending_grant: Option<world_chain_p2p::protocol::PendingGrant>,
    pub(crate) pending_publication: Option<PendingPublication>,
    pub(crate) publishing_clearance:
        Option<futures::future::BoxFuture<'static, Result<(), FlashblocksP2PError>>>,
    pub(crate) _publishing_lease: Option<world_chain_p2p::protocol::PublishingLease>,
    /// The configuration for how the payload will be created.
    pub(crate) config: PayloadConfig<Builder::Attributes, HeaderForPayload<Builder::BuiltPayload>>,
    /// How to spawn building tasks
    pub(crate) executor: Runtime,
    /// The best payload so far and its state.
    pub(crate) best_payload: (
        PayloadState<Builder::BuiltPayload>,
        Option<FlashblockAccessList>,
    ),
    /// The best payload that has been committed, and published to the network.
    /// This payload is a pre-commitment to all future payloads.
    pub(crate) committed_payload: CommittedPayloadState<Builder::BuiltPayload>,
    /// Receiver for the block that is currently being built.
    pub(crate) pending_block: Option<FlashblocksPendingPayload<Builder::BuiltPayload>>,
    /// Restricts how many generator tasks can be executed at once.
    pub(crate) payload_task_guard: PayloadTaskGuard,
    pub(crate) reverted_pbh: Arc<RevertedPbhTransactions>,
    /// One independent fallback build slot shared by jobs for this node.
    pub(crate) fallback_build_slot: Arc<Semaphore>,
    /// Caches all disk reads for the state the new payloads builds on
    ///
    /// This is used to avoid reading the same state over and over again when new attempts are
    /// triggered, because during the building process we'll repeatedly execute the transactions.
    pub(crate) cached_reads: Option<CachedReads>,
    /// Optional execution cache shared with the engine.
    pub(crate) execution_cache: Option<SavedCache>,
    /// Optional state root task handle, shared with the engine.
    pub(crate) state_root_handle: Option<PayloadStateRootHandle>,
    /// Resource leases retained while this job or its detached build tasks run.
    pub(crate) leases: Vec<PayloadBuilderLease>,
    /// The type responsible for building payloads.
    ///
    /// See [`PayloadBuilder`]
    pub(crate) builder: Builder,
    /// Am optional [`Authorization`] for this payload job. If `Some`, the incremental `committed_payload`s will be published
    /// to the [`FlashblocksHandle`] with this authorization.
    pub(crate) authorization: Option<Authorization>,
    /// The deadline when this job should resolve.
    pub(crate) deadline: Pin<Box<Sleep>>,
    /// The interval at which we should attempt to build new payloads
    pub(crate) flashblock_deadline: Pin<Box<Sleep>>,
    /// Whether a new commitment can publish before the next timer tick.
    pub(crate) publication_due: bool,
    /// The interval timer for spawning new build tasks
    pub(crate) flashblock_interval: Duration,
    /// The recommit interval duration
    pub(crate) recommit_interval: Interval,
    /// The p2p handler for flashblocks
    pub(crate) p2p_handler: FlashblocksHandle,
    /// The flashblocks state executor
    pub(crate) flashblocks_state: FlashblocksExecutionCoordinator,
    /// Block index
    pub(crate) block_index: u64,
}

impl<Builder> FlashblocksPayloadJob<Builder>
where
    Builder: PayloadBuilder<BuiltPayload = OpBuiltPayload, Attributes = OpPayloadAttrs>
        + FlashblockPayloadBuilder
        + Unpin
        + 'static,
    Builder::Attributes: Unpin + Clone,
    Builder::BuiltPayload: Unpin + Clone,
{
    fn disable_publication(&mut self, error: FlashblocksP2PError) {
        self.p2p_handler
            .ctx
            .metrics
            .publishing_disabled
            .increment(1);
        match error {
            FlashblocksP2PError::NotClearedToPublish
            | FlashblocksP2PError::StaleControlMessage
            | FlashblocksP2PError::ExpiredAuthorization => {
                debug!(target: "flashblocks::payload_builder", %error, "publication fenced; continuing execution payload building");
            }
            _ => {
                warn!(target: "flashblocks::payload_builder", %error, "publication unavailable; continuing execution payload building");
            }
        }
        self.authorization = None;
        self.pending_grant.take();
        self.publishing_clearance.take();
        self.pending_publication.take();
        self._publishing_lease.take();
    }

    fn refresh_prefix_catchup(&mut self) -> bool {
        if self.pending_prefix.is_some() {
            return true;
        }
        if self.config.attributes.no_tx_pool.unwrap_or(false)
            || (self.authorization.is_none() && self.pending_grant.is_none())
        {
            return false;
        }
        let id = self.config.payload_id();
        let timestamp = self.config.attributes.timestamp();
        let Some((index, hash)) = self.p2p_handler.received_prefix_head(id, timestamp) else {
            return false;
        };
        if self.committed_payload.block_hash() == Some(hash)
            && index.checked_add(1) == Some(self.block_index)
        {
            return false;
        }

        let now = Instant::now();
        let until = *self
            .prefix_wait_until
            .get_or_insert((now + self.flashblock_interval).min(self.deadline.deadline()));
        if now >= until {
            return false;
        }

        self.pending_publication.take();
        self.pending_prefix = Some(
            await_executed_prefix(
                self.flashblocks_state.clone(),
                self.p2p_handler.clone(),
                id,
                timestamp,
                self.config.parent_header.hash(),
                until,
            )
            .boxed(),
        );
        true
    }

    fn handle_publication_failure(&mut self, error: FlashblocksP2PError) {
        if error != FlashblocksP2PError::StaleControlMessage || !self.refresh_prefix_catchup() {
            self.disable_publication(error);
        }
    }

    /// Spawns a new payload build task that builds on top of the current `best_payload`.
    ///
    /// This method creates a new build job using the current `best_payload` as the base,
    /// allowing each successive build to improve upon the previous one.
    pub(crate) fn spawn_build_job(&mut self) {
        trace!(target: "flashblocks::payload_builder", id = %self.config.payload_id(), "spawn new payload build task");
        let (tx, rx) = oneshot::channel();
        let (access_list_tx, access_list_rx) = oneshot::channel();
        let cancel = CancelOnDrop::default();
        let _cancel = cancel.clone();
        let guard = self.payload_task_guard.clone();
        let payload_config = self.config.clone();
        let best_payload = self.best_payload.0.payload().cloned();
        let committed_payload = self.committed_payload.clone();

        let cached_reads = self.cached_reads.take().unwrap_or_default();
        let execution_cache = self.execution_cache.clone();
        let state_root_handle = self.state_root_handle.take();
        let leases = self.leases.clone();
        let builder = self.builder.clone();
        let reverted_pbh = self.reverted_pbh.clone();
        reverted_pbh.set_prefix(committed_payload.block_hash());

        self.executor.spawn_blocking_task(Box::pin(async move {
            let _permit = guard.acquire().await;
            let args = BuildArguments {
                cached_reads,
                config: payload_config,
                cancel,
                best_payload,
                execution_cache,
                state_root_handle,
            };

            trace!(
                target: "flashblocks::payload_builder",
                id = %args.config.payload_id(),
                committed = ?committed_payload.payload().is_none(),
                "starting payload build task"
            );
            // Send the access list before the outcome so it is observable as soon as the
            // outcome resolves. See [`FlashblocksPendingPayload`].
            let outcome = match builder.try_build_with_precommit(
                args,
                committed_payload.payload(),
                &reverted_pbh,
            ) {
                Ok((outcome, access_list)) => {
                    if let Some(access_list) = access_list {
                        let _ = access_list_tx.send(access_list);
                    }
                    Ok(outcome)
                }
                Err(err) => Err(err),
            };
            drop(leases);
            let _ = tx.send(outcome);
        }));

        self.pending_block = Some(FlashblocksPendingPayload::new(_cancel, rx, access_list_rx));
    }

    fn flashblock_for(
        &self,
        payload: &OpBuiltPayload,
        access_list: Option<FlashblockAccessList>,
        prev: &Option<OpBuiltPayload>,
    ) -> FlashblocksPayloadV1 {
        let tx_offset = prev
            .as_ref()
            .map_or(0, |p| p.block().body().transactions().count());
        let withdrawals_offset = prev
            .as_ref()
            .map_or(0, |p| p.block().body().withdrawals().map_or(0, |w| w.len()));
        Flashblock::new(
            payload,
            &self.config,
            self.block_index,
            tx_offset,
            withdrawals_offset,
            access_list,
        )
        .into_flashblock()
    }

    pub(crate) fn publish_payload(
        &self,
        payload: &OpBuiltPayload,
        access_list: Option<FlashblockAccessList>,
        prev: &Option<OpBuiltPayload>,
        authorization: Authorization,
    ) -> eyre::Result<()> {
        let authorized = self.authorization_for(
            self.flashblock_for(payload, access_list, prev),
            authorization,
        )?;
        self.flashblocks_state.publish_built_payload(
            authorized,
            payload.clone(),
            prev.as_ref().map(|p| p.block().hash()),
        )
    }

    fn begin_remote_publication(
        &mut self,
        payload: OpBuiltPayload,
        access_list: Option<FlashblockAccessList>,
        authorization: Authorization,
    ) {
        let message = self.flashblock_for(
            &payload,
            access_list.clone(),
            &self.committed_payload.payload().cloned(),
        );
        let handle = self.p2p_handler.clone();
        let deadline = self.deadline.deadline();
        self.pending_publication = Some(PendingPublication {
            signing: Box::pin(async move {
                handle
                    .authorize_payload(message, authorization, deadline)
                    .await
            }),
            payload,
            access_list,
        });
    }

    pub(crate) fn authorization_for(
        &self,
        payload: FlashblocksPayloadV1,
        authorization: Authorization,
    ) -> Result<AuthorizedPayload<FlashblocksPayloadV1>, FlashblocksP2PError> {
        self.p2p_handler.check_local_publication(authorization)?;
        Ok(AuthorizedPayload::new(
            self.p2p_handler.builder_sk()?,
            authorization,
            payload,
        ))
    }

    pub(crate) fn record_payload_metrics(
        &self,
        payload: &OpBuiltPayload,
        prev_totals: Option<(u64, u64, u64, U256)>,
        flashblock_index: u64,
    ) {
        let (cum_bytes, cum_gas, cum_tx, cum_fees) = payload_totals(payload);
        let (prev_bytes, prev_gas, prev_tx, prev_fees) =
            prev_totals.unwrap_or((0, 0, 0, U256::ZERO));
        self.builder
            .payload_build_metrics()
            .record_committed_payload(
                cum_bytes.saturating_sub(prev_bytes),
                cum_gas.saturating_sub(prev_gas),
                cum_tx.saturating_sub(prev_tx),
                cum_fees.saturating_sub(prev_fees).saturating_to::<u128>() as f64,
                flashblock_index,
            );
    }
}

fn payload_totals(payload: &OpBuiltPayload) -> (u64, u64, u64, U256) {
    let block = payload.block();
    let payload_bytes: usize = block
        .body()
        .transactions()
        .map(|tx| tx.encoded_2718().len())
        .sum();
    let gas_used = block.header().gas_used;
    let tx_count = block.body().transactions().count();
    (
        payload_bytes as u64,
        gas_used,
        tx_count as u64,
        payload.fees(),
    )
}

impl<Builder> Future for FlashblocksPayloadJob<Builder>
where
    Builder: PayloadBuilder<BuiltPayload = OpBuiltPayload, Attributes = OpPayloadAttrs>
        + FlashblockPayloadBuilder
        + Unpin
        + 'static,
    Builder::Attributes: Unpin + Clone,
    Builder::BuiltPayload: Unpin + Clone,
{
    type Output = Result<(), PayloadBuilderError>;

    /// Polls the payload builder job to drive payload construction and management.
    ///
    /// This implementation follows a state-driven approach with the following logic:
    ///
    /// # Flow
    ///
    /// 1. **Deadline Check**: First checks if the payload building deadline has been reached.
    ///    If so, returns [`Poll::Ready(Ok(()))`] to complete the job.
    ///
    /// 2. **Interval Tick**: Polls the interval timer to determine when to spawn new build jobs.
    ///    - If the interval is ready, continues to spawn a new build job
    ///    - If pending, schedules a wake-up and returns [`Poll::Pending`]
    ///
    /// 3. **Pending Block Processing**: If there's a pending block being built:
    ///    - Processes build outcomes ([`BuildOutcome::Better`], [`BuildOutcome::Freeze`], [`BuildOutcome::Aborted`])
    ///    - [`BuildOutcome::Better`]:
    ///         - Each successive payload is a pre-commitment to the next payload.
    ///         - We will continuously build on top of the best payload until the job is resolved.
    ///    - [`BuildOutcome::Freeze`]: marks payload as frozen and stops further building
    ///    - [`BuildOutcome::Aborted`]: handles cancellation and potential respawning
    ///    - On errors: logs and continues operation
    ///    - If still pending: restores the future and returns [`Poll::Pending`]
    ///
    /// 4. **New Job Spawning**: If no pending block exists, spawns a new build job
    ///    and continues polling.
    ///
    /// # Pre-confirmation Behavior
    ///
    /// Each time we hit [`BuildOutcome::Better`], we increment `block_index` and create a new
    /// pre-confirmation on top of the current best payload. This allows for iterative improvement
    /// where each successive build acts as a pre-commitment to the next block state.
    ///
    /// # Returns
    ///
    /// The polling continues until either the deadline is reached or an error occurs, returning
    /// [`Poll::Pending`] for ongoing work or [`Poll::Ready`] when complete.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let _span =
            span!(target: "flashblocks::payload_builder", tracing::Level::TRACE, "poll").entered();
        let _enter = _span.enter();
        let this = self.get_mut();

        // check if the deadline is reached
        if this.deadline.as_mut().poll(cx).is_ready() {
            trace!(target: "flashblocks::payload_builder", "payload building deadline reached");
            if this.p2p_handler.is_remote_publisher() {
                this.pending_block.take();
            }
            this.pending_publication.take();
            this.pending_grant.take();
            this.publishing_clearance.take();
            this._publishing_lease.take();
            return Poll::Ready(Ok(()));
        }

        this.refresh_prefix_catchup();
        if let Some(mut pending) = this.pending_prefix.take() {
            match pending.poll_unpin(cx) {
                Poll::Pending => this.pending_prefix = Some(pending),
                Poll::Ready(Ok(Some((prefix, index, access_list)))) => {
                    this.pending_block.take();
                    this.cached_reads.take();
                    this.committed_payload = CommittedPayloadState::from((
                        PayloadState::Frozen(prefix.clone()),
                        access_list.clone(),
                    ));
                    this.best_payload = (PayloadState::Best(prefix), access_list);
                    this.block_index = index;
                    this.spawn_build_job();
                    this.recommit_interval.reset();
                }
                Poll::Ready(result) => {
                    debug!(target: "flashblocks::payload_builder", error = ?result.err(),
                        "Could not execute the received Flashblock prefix before publication");
                    this.disable_publication(FlashblocksP2PError::StaleControlMessage);
                }
            }
        }

        if let Some(mut pending) = this.pending_grant.take() {
            match pending.poll_unpin(cx) {
                Poll::Pending => this.pending_grant = Some(pending),
                Poll::Ready(Ok((authorization, lease))) => {
                    this.authorization = Some(authorization);
                    this._publishing_lease = Some(lease);
                }
                Poll::Ready(Err(error)) => {
                    this.p2p_handler
                        .ctx
                        .metrics
                        .publishing_signing_failed
                        .increment(1);
                    this.disable_publication(error);
                }
            }
        }

        if let Some(mut pending) = this.pending_publication.take() {
            match pending.signing.poll_unpin(cx) {
                Poll::Pending => {
                    this.pending_publication = Some(pending);
                    return Poll::Pending;
                }
                Poll::Ready(Err(error)) => {
                    this.p2p_handler
                        .ctx
                        .metrics
                        .publishing_signing_failed
                        .increment(1);
                    this.disable_publication(error);
                }
                Poll::Ready(Ok(authorized)) => {
                    let result = match &this._publishing_lease {
                        Some(lease) => this.flashblocks_state.publish_built_payload_with_lease(
                            authorized,
                            pending.payload.clone(),
                            this.committed_payload.block_hash(),
                            lease,
                        ),
                        None => Err(eyre::eyre::eyre!(
                            "remote publication lost its publishing lease"
                        )),
                    };
                    if let Err(error) = result {
                        if let Some(error) = error.downcast_ref::<FlashblocksP2PError>() {
                            this.handle_publication_failure(error.clone());
                            cx.waker().wake_by_ref();
                        } else {
                            this._publishing_lease.take();
                            this.pending_block.take();
                            return Poll::Ready(Err(PayloadBuilderError::Other(error.into())));
                        }
                    } else {
                        let prev_totals = this.committed_payload.payload().map(payload_totals);
                        this.committed_payload = CommittedPayloadState::from((
                            PayloadState::Best(pending.payload.clone()),
                            pending.access_list,
                        ));
                        this.record_payload_metrics(
                            &pending.payload,
                            prev_totals,
                            this.block_index,
                        );
                        this.block_index += 1;
                        this.spawn_build_job();
                        this.recommit_interval.reset();
                        this.publication_due = false;
                        this.flashblock_deadline
                            .as_mut()
                            .reset(tokio::time::Instant::now() + this.flashblock_interval);
                    }
                }
            }
        }

        if this.recommit_interval.poll_tick(cx).is_ready()
            && !this.best_payload.0.is_frozen()
            && this.pending_block.is_none()
        {
            trace!(target: "flashblocks::payload_builder", "recommit interval reached, spawning new build job");
            this.spawn_build_job();
        }

        if this.publishing_clearance.is_none()
            && let Some(authorization) = this.authorization
        {
            let handle = this.p2p_handler.clone();
            this.publishing_clearance = Some(Box::pin(async move {
                handle.await_authorized_clearance(authorization).await
            }));
        }
        let clearance = this
            .publishing_clearance
            .as_mut()
            .map_or(Poll::Ready(Ok(())), |future| future.poll_unpin(cx));
        let clearance = match clearance {
            Poll::Ready(Ok(())) => {
                this.publishing_clearance.take();
                true
            }
            Poll::Ready(Err(error)) => {
                this.disable_publication(error);
                cx.waker().wake_by_ref();
                false
            }
            Poll::Pending => false,
        };
        let interval_ready = this.flashblock_deadline.as_mut().poll(cx).is_ready();
        this.publication_due |= interval_ready;
        let can_continue = this.pending_grant.is_none()
            && this.pending_prefix.is_none()
            && clearance
            && !this.best_payload.0.is_frozen();
        if can_continue
            && this.publication_due
            && let (Some(payload), access_list) = (
                this.best_payload.0.payload().cloned(),
                this.best_payload.1.clone(),
            )
            && this.committed_payload.block_hash() != Some(payload.block().hash())
        {
            trace!(target: "flashblocks::payload_builder", id=%this.config.payload_id(), "publishing new best payload");

            if let Some(authorization) = &this.authorization {
                if this.p2p_handler.is_remote_publisher() {
                    this.begin_remote_publication(
                        payload.clone(),
                        access_list.clone(),
                        *authorization,
                    );
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                // publish the new payload to the p2p network
                if let Err(err) = this.publish_payload(
                    &payload,
                    access_list.clone(),
                    &this.committed_payload.payload().cloned(),
                    *authorization,
                ) {
                    if let Some(error) = err.downcast_ref::<FlashblocksP2PError>() {
                        this.handle_publication_failure(error.clone());
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    error!(target: "flashblocks::payload_builder", %err, "failed to publish new payload to p2p network");
                } else {
                    trace!(target: "flashblocks::payload_builder", id=%this.config.payload_id(), "published new best payload to p2p network");
                }
            }

            let prev_totals = this.committed_payload.payload().map(payload_totals);

            // commit to the best payload
            this.committed_payload =
                CommittedPayloadState::from((this.best_payload.0.clone(), access_list));
            this.record_payload_metrics(&payload, prev_totals, this.block_index);

            // increment the pre-confirmation index
            this.block_index += 1;

            this.spawn_build_job();
            this.recommit_interval.reset();
            this.publication_due = false;
            this.flashblock_deadline
                .as_mut()
                .reset(Instant::now() + this.flashblock_interval);
        } else if can_continue
            && interval_ready
            && this.pending_block.is_none()
            && this.best_payload.0.payload().is_some()
        {
            this.spawn_build_job();
            this.recommit_interval.reset();
            this.flashblock_deadline
                .as_mut()
                .reset(Instant::now() + this.flashblock_interval);
        }

        // poll the pending block
        if let Some(mut fut) = this.pending_block.take() {
            match fut.poll_unpin(cx) {
                Poll::Ready(Ok((outcome, access_list))) => match outcome {
                    BuildOutcome::Better {
                        payload,
                        cached_reads,
                    } => {
                        if this
                            .committed_payload
                            .payload()
                            .is_none_or(|p| p.block().hash() != payload.block().hash())
                        {
                            this.cached_reads = Some(cached_reads);
                            this.best_payload = (PayloadState::Best(payload), access_list);
                            // Publication has already been checked in this poll.
                            if this.publication_due {
                                cx.waker().wake_by_ref();
                            }
                        }
                    }
                    BuildOutcome::Freeze(payload) => {
                        trace!(target: "flashblocks::payload_builder", "payload frozen, no further building will occur");
                        // If the payload is frozen, we need to commit it into `committed_payload` so
                        // that it can later be returned to the CL's `getPayload` request, because
                        // no further payload building will occur.
                        if this
                            .committed_payload
                            .payload()
                            .is_none_or(|p| p.block().hash() != payload.block().hash())
                        {
                            this.committed_payload = CommittedPayloadState::from((
                                PayloadState::Frozen(payload.clone()),
                                access_list.clone(),
                            ))
                        }
                        this.best_payload = (PayloadState::Frozen(payload), access_list);
                    }
                    BuildOutcome::Aborted { fees, cached_reads } => {
                        this.cached_reads = Some(cached_reads);
                        trace!(target: "flashblocks::payload_builder", worse_fees = %fees, "skipped payload build of worse block");
                    }
                    BuildOutcome::Cancelled => {
                        unreachable!("the cancel signal never fired")
                    }
                },
                Poll::Ready(Err(error)) => {
                    // job failed, but we simply try again next interval
                    debug!(target: "flashblocks::payload_builder", %error, "payload build attempt failed");
                }
                Poll::Pending => {
                    this.pending_block = Some(fut);
                }
            }
            if can_continue
                && interval_ready
                && this.pending_block.is_none()
                && !this.best_payload.0.is_frozen()
            {
                cx.waker().wake_by_ref();
            }
        }

        Poll::Pending
    }
}

impl<Builder> PayloadJob for FlashblocksPayloadJob<Builder>
where
    Builder: PayloadBuilder<BuiltPayload = OpBuiltPayload, Attributes = OpPayloadAttrs>
        + FlashblockPayloadBuilder
        + Unpin
        + 'static,
    Builder::Attributes: Unpin + Clone,
    Builder::BuiltPayload: Unpin + Clone,
{
    type PayloadAttributes = Builder::Attributes;
    type ResolvePayloadFuture = BoxFuture<'static, Result<Self::BuiltPayload, PayloadBuilderError>>;
    type BuiltPayload = Builder::BuiltPayload;

    fn best_payload(&self) -> Result<Self::BuiltPayload, PayloadBuilderError> {
        if let Some(payload) = self.committed_payload.payload() {
            trace!(target: "flashblocks::payload_builder", id=%self.config.payload_id(), value = %payload.fees(), "returning best payload");
            Ok(payload.clone())
        } else {
            info!(target: "flashblocks::payload_builder", id=%self.config.payload_id(), "no best payload available, building empty payload");
            // No payload has been built yet, but we need to return something that the CL then
            // can deliver, so we need to return an empty payload.
            //
            // Note: it is assumed that this is unlikely to happen, as the payload job is
            // started right away and the first full block should have been
            // built by the time CL is requesting the payload.
            self.builder.build_empty_payload(self.config.clone())
        }
    }

    fn payload_attributes(&self) -> Result<Self::PayloadAttributes, PayloadBuilderError> {
        Ok(self.config.attributes.clone())
    }

    fn resolve_kind(
        &mut self,
        kind: PayloadKind,
    ) -> (Self::ResolvePayloadFuture, KeepPayloadJobAlive) {
        info!(target: "flashblocks::payload_builder", id=%self.config.payload_id(), ?kind, "resolving payload job");

        self.refresh_prefix_catchup();
        self.pending_grant.take();
        let pending_prefix = self.pending_prefix.take();
        let prefix_grace_end = (Instant::now() + self.flashblock_interval.min(MAX_SEALING_GRACE))
            .min(self.deadline.deadline());

        let remote_execution = if self.p2p_handler.is_remote_publisher() {
            // Sealing needs the executed block, not an optional Flashblock signature.
            let pending = self.pending_publication.take();
            self.publishing_clearance.take();
            self._publishing_lease.take();
            pending
                .map(|pending| pending.payload)
                .or_else(|| self.best_payload.0.payload().cloned())
        } else {
            None
        };
        let best_payload = remote_execution
            .or_else(|| {
                if self.authorization.is_none() {
                    self.best_payload.0.payload().cloned()
                } else {
                    None
                }
            })
            .or_else(|| self.committed_payload.clone_payload())
            .or_else(|| self.best_payload.0.payload().cloned());

        if best_payload.is_none() && self.pending_block.is_none() {
            trace!(target: "flashblocks::payload_builder", id=%self.config.payload_id(), "no best payload yet and no active build job, spawning new build job");
            // ensure we have a job scheduled if we don't have a best payload yet and none is active
            self.spawn_build_job();
        }

        let deterministic = self.config.attributes.no_tx_pool.unwrap_or(false);
        let pending = if deterministic || best_payload.is_none() {
            self.pending_block.take()
        } else {
            None
        };
        let fallback = (best_payload.is_none() && !deterministic && kind == PayloadKind::Earliest)
            .then(|| {
                let grace_end = (tokio::time::Instant::now()
                    + self.flashblock_interval.min(MAX_SEALING_GRACE))
                .min(self.deadline.deadline());
                (
                    grace_end,
                    pending.as_ref().map(|pending| pending._cancel.clone()),
                    self.fallback_build_slot.clone(),
                )
            });
        let mut primary = ResolveBestPayload {
            best_payload,
            maybe_better: pending.map(Into::into),
            empty_payload: None,
        };
        let config = self.config.clone();
        let executor = self.executor.clone();
        let builder = self.builder.clone();
        let leases = self.leases.clone();
        let fut = async move {
            if let Some(pending_prefix) = pending_prefix {
                match timeout_at(prefix_grace_end, pending_prefix).await {
                    Ok(Ok(Some((prefix, _, _)))) => return Ok(prefix),
                    Ok(Err(error)) => debug!(target: "flashblocks::payload_builder", %error, "prefix catch-up failed during payload resolution"),
                    Ok(Ok(None)) | Err(_) => {}
                }
            }

            let Some((grace_end, cancel, fallback_slot)) = fallback else {
                return primary.await;
            };
            // Give fast builds time to include optional transactions before requesting a seal.
            let primary_error = match tokio::time::timeout_at(grace_end, &mut primary).await {
                Ok(Ok(payload)) => return Ok(payload),
                Ok(Err(error)) => Some(error),
                Err(_) => None,
            };
            if let Some(cancel) = &cancel {
                cancel.request_finalization();
            }
            let Ok(permit) = fallback_slot.try_acquire_owned() else {
                return match primary_error {
                    Some(error) => Err(error),
                    None => primary.await,
                };
            };
            let (tx, fallback) = oneshot::channel();
            executor.spawn_blocking_task(Box::pin(async move {
                let _permit = permit;
                let result = builder.build_empty_payload(config);
                drop(leases);
                let _ = tx.send(result);
            }));
            if let Some(error) = primary_error {
                debug!(target: "flashblocks::payload_builder", %error, "waiting for fallback after primary payload failure");
                return fallback.await?;
            }
            match select(primary, fallback).await {
                Either::Left((Ok(payload), _)) | Either::Right((Ok(Ok(payload)), _)) => Ok(payload),
                Either::Left((Err(error), fallback)) => {
                    debug!(target: "flashblocks::payload_builder", %error, "waiting for fallback after primary payload failure");
                    fallback.await?
                }
                Either::Right((result, primary)) => {
                    warn!(target: "flashblocks::payload_builder", ?result, "fallback payload failed");
                    primary.await
                }
            }
        }.boxed();

        (fut, KeepPayloadJobAlive::No)
    }
}
