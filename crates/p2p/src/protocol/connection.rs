use crate::protocol::{
    handler::{
        FlashblocksP2PNetworkHandle, FlashblocksP2PProtocol, FlashblocksP2PState,
        MAX_FLASHBLOCK_INDEX, MAX_FRAME, PublishingStatus, RECEIVE_FLASHBLOCK_GRACE_WINDOW,
    },
    metrics::FlashblocksPeerMetrics,
};
use alloy_primitives::bytes::{Bytes, BytesMut};
use alloy_rpc_types_engine::PayloadId;
use chrono::Utc;
use futures::{Stream, StreamExt};
use reth_ethereum::network::{api::PeerId, eth_wire::multiplex::ProtocolConnection};
use reth_network::types::ReputationChangeKind;
use world_chain_primitives::{
    p2p::{
        Authorization, AuthorizedMsg, AuthorizedPayload, FlashblocksP2PMsg, FlashblocksP2PMsgParts,
        StartPublish, StopPublish,
    },
    primitives::FlashblocksPayloadV1,
};

/// Maximum number of outbound messages buffered per peer before dropping.
const OUTBOUND_CHANNEL_CAPACITY: usize = 100;
const OUTBOUND_CONTROL_SLOTS: usize = 4;

use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::Instant,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

/// Allow out-of-order relay of pending epochs within this window.
const AUTHORIZATION_TIMESTAMP_GRACE_SEC: u64 = 10;
// The relay advances at most one base per timestamp, including both ends of the grace window.
const FORWARDED_BASE_HISTORY: usize = AUTHORIZATION_TIMESTAMP_GRACE_SEC as usize + 1;

fn is_stale_flashblock(state: &FlashblocksP2PState, timestamp: u64) -> bool {
    state
        .canonical_timestamp
        .is_some_and(|tip| timestamp <= tip)
        || timestamp
            < state
                .payload_timestamp
                .saturating_sub(AUTHORIZATION_TIMESTAMP_GRACE_SEC)
}

/// Keep the relay queue bounded independently of the transport's own buffer.
const OUTBOUND_FRAME_BUDGET: usize = 2 * MAX_FRAME;

#[derive(Debug)]
pub(crate) struct OutboundMessage {
    bytes: Bytes,
    _budget: Option<OwnedSemaphorePermit>,
}

impl OutboundMessage {
    pub(crate) fn control(bytes: Bytes) -> Self {
        Self {
            bytes,
            _budget: None,
        }
    }

    fn into_wire(self) -> BytesMut {
        self.bytes
            .try_into_mut()
            .unwrap_or_else(|bytes| BytesMut::from(bytes.as_ref()))
    }
}

#[cfg(test)]
impl AsRef<[u8]> for OutboundMessage {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_ref()
    }
}

/// Represents the current flashblocks receive status for a peer connection.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ReceiveStatus {
    /// We are not currently receiving flashblocks from this peer.
    #[default]
    NotReceiving,
    /// We are currently receiving flashblocks from this peer.
    ///
    /// Score used for adaptive timeouts and peer selection.
    /// Lower is better. Corresponds the moving average of flashblock latency, with missed blocks
    /// counting as 10s.
    Receiving { score: Score },
    /// We have sent a request for flashblocks to this peer and are awaiting their response.
    Requesting,
    /// The receive slot was released, but the request still has one outstanding response.
    TimedOut,
    /// A receive relationship is ending and its cancellation is waiting for outbound capacity.
    Cancelling,
    /// Cancel was queued. Discard frames that were already in flight.
    Draining,
}

#[derive(Clone)]
pub(crate) struct PeerDisconnect(pub(crate) Arc<dyn Fn(PeerId) + Send + Sync>);

impl std::fmt::Debug for PeerDisconnect {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PeerDisconnect")
    }
}

/// Shared connection metadata for a single peer connection.
#[derive(Clone, Debug)]
pub struct FlashblocksPeerState {
    /// Metric handles bound to this peer's current label set.
    /// Peers begin as `untrusted` until trust classification resolves.
    pub metrics: FlashblocksPeerMetrics,
    /// Whether this peer is marked as trusted or not.
    pub trusted: bool,
    /// Whether we are currently sending flashblocks to this peer.
    pub send_enabled: bool,
    /// Current status of receiving flashblocks from this peer.
    pub receive_status: ReceiveStatus,
    /// Timestamp of the last receive-side state transition for this peer.
    /// Used for late-message grace checks and receive retry cooldown.
    pub receive_status_timestamp: u64,
    /// Per-peer channel for sending serialized protocol messages to this peer.
    pub(crate) outbound_tx: Option<mpsc::Sender<OutboundMessage>>,
    outbound_frame_budget: Arc<Semaphore>,
    pub(crate) reset: Arc<CancellationToken>,
    pub(crate) disconnect: Option<PeerDisconnect>,
    pub(crate) draining_previous_receive: bool,
    pub(crate) receive_control_since: Instant,
    pub(crate) trust_lookup: Option<Arc<CancellationToken>>,
    pub(crate) send_request_pending: bool,
    receive_epoch: Option<((u64, PayloadId), bool)>,
    pub(crate) missing_base_epoch: Option<(u64, PayloadId)>,
    forwarded_bases: VecDeque<(u64, PayloadId)>,
    /// Number of control messages received in the current rate-limit window.
    pub control_msg_count: u32,
    /// Start of the current rate-limit window.
    pub control_msg_window_start: Instant,
    stale_flashblocks: VecDeque<(PayloadId, u64)>,
}

impl FlashblocksPeerState {
    pub(crate) fn new(peer_id: PeerId) -> Self {
        Self {
            metrics: FlashblocksPeerMetrics::for_peer(peer_id, false),
            trusted: false,
            send_enabled: false,
            receive_status: ReceiveStatus::NotReceiving,
            receive_status_timestamp: 0,
            outbound_tx: None,
            outbound_frame_budget: Arc::new(Semaphore::new(OUTBOUND_FRAME_BUDGET)),
            reset: Arc::default(),
            disconnect: None,
            draining_previous_receive: false,
            receive_control_since: Instant::now(),
            trust_lookup: None,
            send_request_pending: false,
            receive_epoch: None,
            missing_base_epoch: None,
            forwarded_bases: VecDeque::new(),
            control_msg_count: 0,
            control_msg_window_start: Instant::now(),
            stale_flashblocks: VecDeque::new(),
        }
    }

    pub(crate) fn restart_trust_lookup(&mut self) -> Arc<CancellationToken> {
        let lookup = Arc::new(self.reset.child_token());
        if let Some(previous) = self.trust_lookup.replace(lookup.clone()) {
            previous.cancel();
        }
        lookup
    }

    pub(crate) fn note_receive_epoch(
        &mut self,
        payload_id: PayloadId,
        timestamp: u64,
        has_base: bool,
    ) {
        let epoch = (timestamp, payload_id);
        let has_base = has_base || self.forwarded_bases.contains(&epoch);
        if has_base && self.missing_base_epoch == Some(epoch) {
            self.missing_base_epoch = None;
        }
        match &mut self.receive_epoch {
            Some((latest, seen)) if epoch == *latest => *seen |= has_base,
            Some((latest, seen)) if timestamp > latest.0 => {
                if latest.0 >= self.receive_status_timestamp.saturating_add(2) {
                    self.missing_base_epoch = (!*seen).then_some(*latest);
                }
                self.receive_epoch = Some((epoch, has_base));
            }
            None => self.receive_epoch = Some((epoch, has_base)),
            _ => {}
        }
    }

    pub(crate) fn note_forwarded_base(&mut self, payload_id: PayloadId, timestamp: u64) {
        let epoch = (timestamp, payload_id);
        if !self.forwarded_bases.contains(&epoch) {
            if self.forwarded_bases.len() == FORWARDED_BASE_HISTORY {
                self.forwarded_bases.pop_front();
            }
            self.forwarded_bases.push_back(epoch);
        }
        if self.missing_base_epoch == Some(epoch) {
            self.missing_base_epoch = None;
        }
        if let Some((latest, seen)) = &mut self.receive_epoch
            && *latest == epoch
        {
            *seen = true;
        }
    }

    pub(crate) fn try_send_control(&self, bytes: Bytes) -> bool {
        !self.reset.is_cancelled()
            && self
                .outbound_tx
                .as_ref()
                .is_some_and(|tx| tx.try_send(OutboundMessage::control(bytes)).is_ok())
    }

    pub(crate) fn try_send_frame(&self, bytes: &Bytes) -> bool {
        if self.reset.is_cancelled() {
            return false;
        }
        let Some(tx) = &self.outbound_tx else {
            return false;
        };
        if tx.capacity() <= OUTBOUND_CONTROL_SLOTS {
            return false;
        }
        let Ok(slot) = tx.try_reserve() else {
            return false;
        };
        let Ok(size) = u32::try_from(bytes.len()) else {
            return false;
        };
        let Ok(budget) = self
            .outbound_frame_budget
            .clone()
            .try_acquire_many_owned(size)
        else {
            return false;
        };
        slot.send(OutboundMessage {
            bytes: bytes.clone(),
            _budget: Some(budget),
        });
        true
    }

    pub(crate) fn reset_connection(&self, peer_id: PeerId, reason: &'static str) {
        if !self.reset.is_cancelled() {
            tracing::debug!(target: "flashblocks::p2p", %peer_id, reason, "resetting Flashblocks connection");
            self.reset.cancel();
            // The transport can stop polling the subprotocol while its writer is saturated.
            if let Some(disconnect) = &self.disconnect {
                (disconnect.0)(peer_id);
            }
        }
    }

    pub(crate) fn set_receive_control(&mut self, status: ReceiveStatus, timestamp: u64) {
        if matches!(status, ReceiveStatus::Receiving { .. }) {
            self.receive_epoch = None;
            self.missing_base_epoch = None;
        }
        self.receive_status = status;
        self.receive_status_timestamp = timestamp;
        self.receive_control_since = Instant::now();
    }

    fn note_stale_flashblock(&mut self, payload_id: PayloadId, index: u64) -> bool {
        let frame = (payload_id, index);
        if self.stale_flashblocks.contains(&frame) {
            return false;
        }
        if self.stale_flashblocks.len() >= RECEIVE_FLASHBLOCK_GRACE_WINDOW {
            self.stale_flashblocks.pop_front();
        }
        self.stale_flashblocks.push_back(frame);
        true
    }

    pub(crate) fn set_trusted(&mut self, peer_id: PeerId, trusted: bool) {
        if self.trusted == trusted {
            return;
        }

        self.trusted = trusted;
        self.metrics = FlashblocksPeerMetrics::for_peer(peer_id, trusted);
    }
}

/// Represents a single P2P connection for the flashblocks protocol.
///
/// This struct manages the bidirectional communication with a single peer in the flashblocks
/// P2P network. It handles incoming messages from the peer, validates and processes them,
/// and also streams serialized outgoing messages queued for this peer.
///
/// The connection implements the `Stream` trait to provide outgoing message bytes that
/// should be sent to the connected peer over the underlying protocol connection.
pub struct FlashblocksConnection<N> {
    /// The flashblocks protocol handler that manages the overall protocol state.
    protocol: FlashblocksP2PProtocol<N>,
    /// The underlying protocol connection for sending and receiving raw bytes.
    conn: ProtocolConnection,
    /// The unique identifier of the connected peer.
    peer_id: PeerId,
    /// Receiver for already serialized protocol messages targeted at this specific peer.
    outbound_rx: mpsc::Receiver<OutboundMessage>,
    reset: Arc<CancellationToken>,
    reset_wait: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl<N: FlashblocksP2PNetworkHandle> FlashblocksConnection<N> {
    /// Creates a new `FlashblocksConnection` instance.
    ///
    /// # Arguments
    /// * `protocol` - The flashblocks protocol handler managing the connection.
    /// * `conn` - The underlying protocol connection for sending and receiving messages.
    /// * `peer_id` - The unique identifier of the connected peer.
    pub(crate) fn new(
        protocol: FlashblocksP2PProtocol<N>,
        conn: ProtocolConnection,
        peer_id: PeerId,
    ) -> Self {
        let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_CHANNEL_CAPACITY);

        let reset =
            protocol
                .handle
                .on_peer_connected(protocol.network.clone(), peer_id, outbound_tx);
        let reset_wait = Box::pin(reset.as_ref().clone().cancelled_owned());

        Self {
            protocol,
            conn,
            peer_id,
            outbound_rx,
            reset,
            reset_wait,
        }
    }
}

impl<N> Drop for FlashblocksConnection<N> {
    fn drop(&mut self) {
        tracing::trace!(
            target: "flashblocks::p2p",
            peer_id = %self.peer_id,
            "dropping flashblocks connection"
        );

        self.protocol
            .handle
            .on_peer_disconnected(self.peer_id, &self.reset);
    }
}

impl<N: FlashblocksP2PNetworkHandle> Stream for FlashblocksConnection<N> {
    type Item = BytesMut;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        loop {
            if this.reset_wait.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            if let Poll::Ready(Some(bytes)) = this.outbound_rx.poll_recv(cx) {
                tracing::trace!(
                    target: "flashblocks::p2p",
                    peer_id = %this.peer_id,
                    "Sending serialized flashblocks protocol message to peer"
                );
                return Poll::Ready(Some(bytes.into_wire()));
            }

            // Check if there are any messages from the peer.
            let Some(buf) = ready!(this.conn.poll_next_unpin(cx)) else {
                return Poll::Ready(None);
            };

            let msg = match FlashblocksP2PMsg::parse(&buf[..]) {
                Ok(msg) => msg,
                Err(error) => {
                    tracing::warn!(
                        target: "flashblocks::p2p",
                        peer_id = %this.peer_id,
                        %error,
                        "failed to decode flashblocks message from peer",
                    );
                    this.protocol
                        .network
                        .reputation_change(this.peer_id, ReputationChangeKind::BadMessage);
                    return Poll::Ready(None);
                }
            };

            match msg {
                FlashblocksP2PMsgParts::Authorized(parts) => {
                    if let Err(error) = parts.verify(this.protocol.handle.ctx.authorizer_vk) {
                        tracing::warn!(
                            target: "flashblocks::p2p",
                            peer_id = %this.peer_id,
                            %error,
                            "failed to verify flashblock",
                        );
                        this.protocol
                            .network
                            .reputation_change(this.peer_id, ReputationChangeKind::BadMessage);
                        return Poll::Ready(None);
                    }

                    if Ok(parts.authorization.builder_vk) == this.protocol.handle.publisher_key() {
                        tracing::trace!(
                            target: "flashblocks::p2p",
                            peer_id = %this.peer_id,
                            "received our own message from peer",
                        );
                        continue;
                    }

                    // Sender is authenticated; only now is it safe to decode the message body.
                    let authorized = match parts.into_authorized() {
                        Ok(authorized) => authorized,
                        Err(error) => {
                            tracing::warn!(
                                target: "flashblocks::p2p",
                                peer_id = %this.peer_id,
                                %error,
                                "failed to decode authorized flashblocks message from peer",
                            );
                            this.protocol
                                .network
                                .reputation_change(this.peer_id, ReputationChangeKind::BadMessage);
                            continue;
                        }
                    };

                    match &authorized.msg {
                        AuthorizedMsg::FlashblocksPayloadV1(_) => {
                            this.handle_flashblocks_payload_v1(authorized.into_unchecked(), buf);
                        }
                        AuthorizedMsg::StartPublish(_) => {
                            this.handle_start_publish(authorized.into_unchecked());
                        }
                        AuthorizedMsg::StopPublish(_) => {
                            this.handle_stop_publish(authorized.into_unchecked());
                        }
                    }
                }
                FlashblocksP2PMsgParts::RequestFlashblocks => {
                    tracing::trace!(
                        target: "flashblocks::p2p",
                        peer_id = %this.peer_id,
                        "received RequestFlashblocks from peer",
                    );
                    if this
                        .protocol
                        .handle
                        .handle_request_message(
                            this.protocol.network.clone(),
                            this.peer_id,
                            &this.reset,
                        )
                        .is_err()
                    {
                        this.protocol
                            .network
                            .reputation_change(this.peer_id, ReputationChangeKind::BadMessage);
                    }
                }
                FlashblocksP2PMsgParts::AcceptFlashblocks => {
                    tracing::trace!(
                        target: "flashblocks::p2p",
                        peer_id = %this.peer_id,
                        "received AcceptFlashblocks from peer",
                    );
                    if this
                        .protocol
                        .handle
                        .handle_accept_message(this.peer_id)
                        .is_err()
                    {
                        this.protocol
                            .network
                            .reputation_change(this.peer_id, ReputationChangeKind::BadMessage);
                    }
                }
                FlashblocksP2PMsgParts::RejectFlashblocks => {
                    tracing::trace!(
                        target: "flashblocks::p2p",
                        peer_id = %this.peer_id,
                        "received RejectFlashblocks from peer",
                    );
                    if this
                        .protocol
                        .handle
                        .handle_reject_message(this.peer_id)
                        .is_err()
                    {
                        this.protocol
                            .network
                            .reputation_change(this.peer_id, ReputationChangeKind::BadMessage);
                    }
                }
                FlashblocksP2PMsgParts::CancelFlashblocks => {
                    tracing::trace!(
                        target: "flashblocks::p2p",
                        peer_id = %this.peer_id,
                        "received CancelFlashblocks from peer",
                    );
                    if this
                        .protocol
                        .handle
                        .handle_cancel_message(this.peer_id)
                        .is_err()
                    {
                        this.protocol
                            .network
                            .reputation_change(this.peer_id, ReputationChangeKind::BadMessage);
                    }
                }
            }
        }
    }
}

fn apply_publisher_stop(status: &mut PublishingStatus, stop: Authorization) -> bool {
    let (active_publishers, waiting) = match status {
        PublishingStatus::Publishing { .. } => return false,
        PublishingStatus::WaitingToPublish {
            active_publishers,
            authorization,
        } => (active_publishers, Some(*authorization)),
        PublishingStatus::NotPublishing { active_publishers } => (active_publishers, None),
    };
    let Some(index) = active_publishers.iter().position(|publisher| {
        publisher.builder_vk == stop.builder_vk && publisher.timestamp <= stop.timestamp
    }) else {
        return false;
    };
    active_publishers.remove(index);
    if active_publishers.is_empty()
        && let Some(authorization) = waiting
    {
        *status = PublishingStatus::Publishing { authorization };
    }
    true
}

impl<N: FlashblocksP2PNetworkHandle> FlashblocksConnection<N> {
    /// Handles incoming flashblock payload messages from a peer.
    ///
    /// This method validates the flashblock payload, checks for duplicates and ordering,
    /// updates the active publisher tracking, and forwards valid payloads for processing.
    /// It also manages peer reputation based on message validity and prevents spam attacks.
    ///
    /// # Arguments
    /// * `authorized_payload` - The authorized flashblock payload received from the peer
    ///
    /// # Behavior
    /// - Validates timestamp to prevent replay attacks
    /// - Tracks duplicate detection across recently seen payloads
    /// - Prevents duplicate flashblock spam from the same peer
    /// - Updates active publisher information from base payload data
    /// - Forwards valid payloads to the protocol handler for processing
    fn handle_flashblocks_payload_v1(
        &mut self,
        authorized_payload: AuthorizedPayload<FlashblocksPayloadV1>,
        wire: BytesMut,
    ) {
        let authorization = &authorized_payload.authorized.authorization;
        let msg = authorized_payload.msg();
        let flashblock_timestamp = msg.metadata.flashblock_timestamp;
        let mut p2p_state = self.protocol.handle.state.lock();

        // Check if the payload index is within the allowed range
        if msg.index as usize > MAX_FLASHBLOCK_INDEX {
            tracing::error!(
                target: "flashblocks::p2p",
                peer_id = %self.peer_id,
                index = msg.index,
                payload_id = %msg.payload_id,
                max_index = MAX_FLASHBLOCK_INDEX,
                "Received flashblocks payload with index exceeding maximum"
            );
            return;
        }

        let stale = is_stale_flashblock(&p2p_state, authorization.timestamp);
        let already_received =
            stale && p2p_state.peer_received_flashblock(self.peer_id, msg.payload_id, msg.index);
        let Some(peer_state) = p2p_state.connection_state_mut(&self.peer_id) else {
            return;
        };

        let peer_metrics = peer_state.metrics.clone();
        peer_metrics.record_inbound_bandwidth_bytes(wire.len());

        if peer_state.draining_previous_receive {
            return;
        }

        if stale {
            let first_stale = peer_state.note_stale_flashblock(msg.payload_id, msg.index);
            self.protocol
                .handle
                .ctx
                .metrics
                .stale_flashblocks
                .increment(1);
            if already_received || !first_stale {
                self.protocol
                    .network
                    .reputation_change(self.peer_id, ReputationChangeKind::AlreadySeenTransaction);
            }
            return;
        }

        match &peer_state.receive_status {
            ReceiveStatus::Requesting | ReceiveStatus::TimedOut => {
                tracing::warn!(
                    target: "flashblocks::p2p",
                    peer_id = %self.peer_id,
                    payload_id = %msg.payload_id,
                    index = msg.index,
                    "received flashblock before request was accepted",
                );
                self.protocol
                    .network
                    .reputation_change(self.peer_id, ReputationChangeKind::BadMessage);
                return;
            }
            ReceiveStatus::Cancelling | ReceiveStatus::Draining => return,
            ReceiveStatus::NotReceiving => {
                if peer_state.receive_status_timestamp + 2 < authorization.timestamp {
                    tracing::warn!(
                        target: "flashblocks::p2p",
                        peer_id = %self.peer_id,
                        payload_id = %msg.payload_id,
                        index = msg.index,
                        "received flashblock from peer outside receive window",
                    );
                    self.protocol
                        .network
                        .reputation_change(self.peer_id, ReputationChangeKind::BadMessage);
                }
                return;
            }
            ReceiveStatus::Receiving { .. } => {}
        }

        // Check if this peer is spamming us with the same payload index.
        if !p2p_state.note_peer_received_flashblock(authorization, msg, self.peer_id) {
            tracing::warn!(
                target: "flashblocks::p2p",
                peer_id = %self.peer_id,
                payload_id = %msg.payload_id,
                index = msg.index,
                "received duplicate flashblock from peer",
            );
            self.protocol
                .network
                .reputation_change(self.peer_id, ReputationChangeKind::AlreadySeenTransaction);
            return;
        }

        p2p_state.publishing_status.send_modify(|status| {
            let active_publishers = match status {
                PublishingStatus::Publishing { .. } => {
                    tracing::error!(
                        target: "flashblocks::p2p",
                        peer_id = %self.peer_id,
                        "received flashblock while already building",
                    );
                    return;
                }
                PublishingStatus::WaitingToPublish {
                    active_publishers, ..
                } => active_publishers,
                PublishingStatus::NotPublishing { active_publishers } => active_publishers,
            };

            super::handler::note_active_publisher(active_publishers, *authorization);
        });

        if let Some(peer_state) = p2p_state.connection_state_mut(&self.peer_id) {
            peer_state.note_receive_epoch(
                msg.payload_id,
                authorization.timestamp,
                msg.index == 0 && msg.base.is_some(),
            );
        }
        if let Some(flashblock_timestamp) = flashblock_timestamp {
            let now = Utc::now()
                .timestamp_nanos_opt()
                .expect("time went backwards");
            let latency = now - flashblock_timestamp;
            let latency_secs = latency as f64 / 1_000_000_000.0;
            peer_metrics.record_flashblock_latency_seconds(latency_secs);
            if let Some(peer_state) = p2p_state.connection_state_mut(&self.peer_id)
                && let ReceiveStatus::Receiving { score } = &mut peer_state.receive_status
            {
                score.record(latency);
                if peer_state.trusted
                    && let Some(value) = score.value()
                {
                    peer_metrics.set_score(value);
                }
            }
        }

        self.protocol
            .handle
            .ctx
            .publish_frame(&mut p2p_state, authorized_payload, Some(wire));
    }

    /// Handles incoming `StartPublish` messages from a peer.
    ///
    /// # Arguments
    /// * `authorized_payload` - The authorized `StartPublish` message received from the peer
    ///
    /// # Behavior
    /// - Validates the timestamp to prevent replay attacks
    /// - Updates the publishing status to reflect the new publisher
    /// - If we are currently publishing, sends a `StopPublish` message to ourselves
    /// - If we are waiting to publish, updates the list of active publishers
    /// - If we are not publishing, adds the new publisher to the list of active publishers
    fn handle_start_publish(&mut self, authorized_payload: AuthorizedPayload<StartPublish>) {
        let authorization = authorized_payload.authorized.authorization;
        if let Err(error) = self
            .protocol
            .handle
            .peer_start_publishing(self.peer_id, authorization)
        {
            match error {
                super::error::FlashblocksP2PError::ExpiredAuthorization => {
                    self.protocol
                        .network
                        .reputation_change(self.peer_id, ReputationChangeKind::BadMessage);
                }
                super::error::FlashblocksP2PError::StaleControlMessage => {
                    tracing::debug!(
                        target: "flashblocks::p2p",
                        peer_id = %self.peer_id,
                        %error,
                        "discarding superseded publisher handover response",
                    );
                }
                _ => {
                    tracing::warn!(
                        target: "flashblocks::p2p",
                        peer_id = %self.peer_id,
                        %error,
                        "failed to sign publisher handover response",
                    );
                }
            }
        }
    }

    /// Handles incoming `StopPublish` messages from a peer.
    ///
    /// # Arguments
    /// * `authorized_payload` - The authorized `StopPublish` message received from the peer
    ///
    /// # Behavior
    /// - Validates the timestamp to prevent replay attacks
    /// - Updates the publishing status based on the current state
    /// - If we are currently publishing, logs a warning
    /// - If we are waiting to publish, removes the publisher from the list of active publishers and checks if we can start publishing
    /// - If we are not publishing, removes the publisher from the list of active publishers
    fn handle_stop_publish(&mut self, authorized_payload: AuthorizedPayload<StopPublish>) {
        let authorization = &authorized_payload.authorized.authorization;
        let state = self.protocol.handle.state.lock();

        // Check if the request is expired for dos protection.
        // It's important to ensure that this `StopPublish` request
        // is very recent, or it could be used in a replay attack.
        if state.payload_timestamp > authorization.timestamp {
            tracing::warn!(
                target: "flashblocks::p2p",
                peer_id = %self.peer_id,
                current_timestamp = state.payload_timestamp,
                timestamp = authorized_payload.authorized.authorization.timestamp,
                "Received initiate build response with outdated timestamp",
            );
            drop(state);
            self.protocol
                .network
                .reputation_change(self.peer_id, ReputationChangeKind::BadMessage);
            return;
        }

        state
            .publishing_status
            .send_if_modified(|status| apply_publisher_stop(status, *authorization));
    }
}

/// A lightweight moving average with a configurable smoothing window.
#[derive(Clone, Debug, PartialEq)]
pub struct Score {
    value: Option<i64>,
    window: i64,
}

impl Score {
    pub(crate) fn new(window: i64) -> Self {
        Self {
            value: None,
            window: window.max(1),
        }
    }

    pub(crate) fn record(&mut self, sample: i64) {
        self.value = Some(match self.value {
            Some(current) => (current * (self.window - 1) + sample) / self.window,
            None => sample,
        });
    }

    pub(crate) fn value(&self) -> Option<i64> {
        self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::handler::{FlashblocksHandle, tests::MockNetwork};
    use ed25519_dalek::SigningKey;
    use futures::{SinkExt, stream};
    use reth_eth_wire::{
        Capability, EthVersion, P2PStream, capability::SharedCapabilities, errors::P2PStreamError,
        multiplex::RlpxProtocolMultiplexer, protocol::Protocol,
    };
    use std::time::Duration;
    use tokio_util::codec::{Framed, LengthDelimitedCodec};
    use world_chain_primitives::p2p::Authorized;

    #[tokio::test]
    async fn invalid_authentication_closes_the_flashblock_session() {
        let authorizer = SigningKey::from_bytes(&[1; 32]);
        let builder = SigningKey::from_bytes(&[2; 32]);
        let other = SigningKey::from_bytes(&[3; 32]);
        let eth = Capability::eth(EthVersion::Eth68);
        let flashblocks = FlashblocksP2PProtocol::<MockNetwork>::capability();
        let shared = SharedCapabilities::try_new(
            vec![
                Protocol::eth(EthVersion::Eth68),
                Protocol::new(flashblocks.clone(), 5),
            ],
            vec![eth.clone(), flashblocks.clone()],
        )
        .unwrap();
        let offset = shared
            .find(&flashblocks)
            .unwrap()
            .relative_message_id_offset();

        for invalid_authorization in [false, true] {
            let handle = FlashblocksHandle::new(authorizer.verifying_key(), Some(builder.clone()));
            let network = MockNetwork::default();
            let peer = PeerId::random();
            let (incoming, outgoing) = tokio::io::duplex(16 * 1024);
            let mut receiver = RlpxProtocolMultiplexer::new(P2PStream::new(
                Framed::new(incoming, LengthDelimitedCodec::new()),
                shared.clone(),
            ));
            receiver
                .install_protocol(&flashblocks, |conn| {
                    FlashblocksConnection::new(
                        FlashblocksP2PProtocol::new(network.clone(), handle.clone()),
                        conn,
                        peer,
                    )
                })
                .unwrap();
            let mut receiver = receiver
                .into_satellite_stream(&eth, |proxy| {
                    stream::once(async move {
                        let _proxy = proxy;
                        futures::future::pending::<Result<(), P2PStreamError>>().await
                    })
                    .boxed()
                })
                .unwrap();
            let mut sender = P2PStream::new(
                Framed::new(outgoing, LengthDelimitedCodec::new()),
                shared.clone(),
            );
            let encode = |signer: &SigningKey, grant: Authorization| {
                let mut wire = FlashblocksP2PMsg::Authorized(Authorized::new(
                    signer,
                    grant,
                    StartPublish.into(),
                ))
                .encode();
                wire[0] += offset;
                wire.freeze()
            };
            let make_grant = |authorizer, builder| {
                Authorization::new(PayloadId::new([1; 8]), 10, authorizer, builder)
            };
            sender
                .send(encode(
                    &other,
                    make_grant(&authorizer, other.verifying_key()),
                ))
                .await
                .unwrap();
            let healthy = futures::poll!(receiver.next());
            assert!(healthy.is_pending(), "{healthy:?}");
            assert!(matches!(
                handle.publishing_status(),
                PublishingStatus::NotPublishing { active_publishers }
                    if active_publishers.len() == 1
            ));

            let authorizer = if invalid_authorization {
                &other
            } else {
                &authorizer
            };
            let grant = make_grant(authorizer, builder.verifying_key());
            sender.send(encode(&other, grant)).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_secs(1), receiver.next())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(matches!(
                network.reputation_changes.lock().as_slice(),
                [(id, ReputationChangeKind::BadMessage)] if *id == peer
            ));
        }
    }

    #[tokio::test]
    async fn rotation_drain_ignores_authentic_inflight_frames_but_rejects_bad_signatures() {
        use world_chain_primitives::primitives::{
            ExecutionPayloadBaseV1, ExecutionPayloadFlashblockDeltaV1,
        };

        let authorizer = SigningKey::from_bytes(&[1; 32]);
        let builder = SigningKey::from_bytes(&[2; 32]);
        let handle = FlashblocksHandle::new(authorizer.verifying_key(), None);
        let network = MockNetwork::default();
        let peer = PeerId::random();
        let eth = Capability::eth(EthVersion::Eth68);
        let flashblocks = FlashblocksP2PProtocol::<MockNetwork>::capability();
        let shared = SharedCapabilities::try_new(
            vec![
                Protocol::eth(EthVersion::Eth68),
                Protocol::new(flashblocks.clone(), 5),
            ],
            vec![eth.clone(), flashblocks.clone()],
        )
        .unwrap();
        let offset = shared
            .find(&flashblocks)
            .unwrap()
            .relative_message_id_offset();
        let (incoming, outgoing) = tokio::io::duplex(16 * 1024);
        let mut receiver = RlpxProtocolMultiplexer::new(P2PStream::new(
            Framed::new(incoming, LengthDelimitedCodec::new()),
            shared.clone(),
        ));
        receiver
            .install_protocol(&flashblocks, |conn| {
                FlashblocksConnection::new(
                    FlashblocksP2PProtocol::new(network.clone(), handle.clone()),
                    conn,
                    peer,
                )
            })
            .unwrap();
        let mut receiver = receiver
            .into_satellite_stream(&eth, |proxy| {
                stream::once(async move {
                    let _proxy = proxy;
                    futures::future::pending::<Result<(), P2PStreamError>>().await
                })
                .boxed()
            })
            .unwrap();
        let mut sender = P2PStream::new(Framed::new(outgoing, LengthDelimitedCodec::new()), shared);
        let payload_id = PayloadId::new([1; 8]);
        let grant = Authorization::new(payload_id, 10, &authorizer, builder.verifying_key());
        let encode = |signer: &SigningKey| {
            let payload = FlashblocksPayloadV1 {
                payload_id,
                index: 0,
                base: Some(ExecutionPayloadBaseV1::default()),
                diff: ExecutionPayloadFlashblockDeltaV1::default(),
                metadata: Default::default(),
            };
            let mut wire =
                FlashblocksP2PMsg::Authorized(Authorized::new(signer, grant, payload.into()))
                    .encode();
            wire[0] += offset;
            wire.freeze()
        };

        for status in [ReceiveStatus::Cancelling, ReceiveStatus::Draining] {
            {
                let mut state = handle.state.lock();
                let peer_state = state.connection_state_mut(&peer).unwrap();
                peer_state.set_receive_control(status, 1);
                peer_state.draining_previous_receive = true;
            }
            sender.send(encode(&builder)).await.unwrap();
            assert!(futures::poll!(receiver.next()).is_pending());
            assert!(network.reputation_changes.lock().is_empty());
        }

        sender
            .send(encode(&SigningKey::from_bytes(&[3; 32])))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), receiver.next())
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            network.reputation_changes.lock().as_slice(),
            [(id, ReputationChangeKind::BadMessage)] if *id == peer
        ));
    }

    #[test]
    fn rejects_canonical_epochs_and_preserves_pending_relay_grace() {
        let mut state = FlashblocksP2PState {
            canonical_timestamp: Some(20),
            payload_timestamp: 32,
            ..Default::default()
        };

        assert!(is_stale_flashblock(&state, 20));
        assert!(is_stale_flashblock(&state, 21));
        assert!(!is_stale_flashblock(&state, 22));

        state.canonical_timestamp = Some(24);
        assert!(is_stale_flashblock(&state, 24));
        assert!(!is_stale_flashblock(&state, 25));

        state.canonical_timestamp = Some(22);
        assert!(!is_stale_flashblock(&state, 24));
    }

    #[test]
    fn stale_replay_detection_is_bounded_and_peer_local() {
        let mut peer = FlashblocksPeerState::new(PeerId::random());
        let mut other = FlashblocksPeerState::new(PeerId::random());
        let id = PayloadId::new([1; 8]);

        assert!(peer.note_stale_flashblock(id, 0));
        assert!(!peer.note_stale_flashblock(id, 0));
        assert!(other.note_stale_flashblock(id, 0));

        for index in 1..=RECEIVE_FLASHBLOCK_GRACE_WINDOW as u64 {
            assert!(peer.note_stale_flashblock(id, index));
        }
        assert_eq!(
            peer.stale_flashblocks.len(),
            RECEIVE_FLASHBLOCK_GRACE_WINDOW
        );
        assert!(peer.note_stale_flashblock(id, 0));
    }

    #[test]
    fn relay_queue_leaves_room_for_ordered_control() {
        let peer_id = PeerId::random();
        let mut peer = FlashblocksPeerState::new(peer_id);
        let (tx, mut rx) = mpsc::channel(OUTBOUND_CHANNEL_CAPACITY);
        peer.outbound_tx = Some(tx);
        let data = Bytes::from_static(b"data");
        let control = Bytes::from_static(b"control");
        let frame_slots = OUTBOUND_CHANNEL_CAPACITY - OUTBOUND_CONTROL_SLOTS;
        for _ in 0..frame_slots {
            assert!(peer.try_send_frame(&data));
        }
        assert!(!peer.try_send_frame(&data));
        assert!(peer.try_send_control(control.clone()));
        for _ in 0..frame_slots {
            assert_eq!(rx.try_recv().unwrap().as_ref(), data.as_ref());
        }
        assert_eq!(rx.try_recv().unwrap().as_ref(), control.as_ref());
    }
    #[test]
    fn older_stop_preserves_newer_grant_and_current_stop_releases_waiter() {
        let authorizer = SigningKey::from_bytes(&[1; 32]);
        let peer = SigningKey::from_bytes(&[2; 32]).verifying_key();
        let waiter = SigningKey::from_bytes(&[3; 32]).verifying_key();
        let make_grant = |timestamp, key| {
            Authorization::new(PayloadId::new([1; 8]), timestamp, &authorizer, key)
        };
        let own = make_grant(13, waiter);
        let mut active_publishers = Vec::new();
        super::super::handler::note_active_publisher(&mut active_publishers, make_grant(12, peer));
        super::super::handler::note_active_publisher(&mut active_publishers, make_grant(11, peer));
        let mut status = PublishingStatus::WaitingToPublish {
            authorization: own,
            active_publishers,
        };
        assert!(!apply_publisher_stop(&mut status, make_grant(11, peer)));
        assert!(
            matches!(&status, PublishingStatus::WaitingToPublish { active_publishers, .. }
                if active_publishers.iter().map(|p| (p.builder_vk, p.timestamp)).eq([(peer, 12)]))
        );
        assert!(apply_publisher_stop(&mut status, make_grant(12, peer)));
        assert!(
            matches!(status, PublishingStatus::Publishing { authorization } if authorization == own)
        );
    }
}
