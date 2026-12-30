use crate::protocol::{
    connection::{
        FlashblocksConnection, FlashblocksPeerState, OutboundMessage, PeerDisconnect,
        ReceiveStatus, Score,
    },
    error::FlashblocksP2PError,
    event::{ChainEvent, WorldChainEvent, WorldChainEventsStream, world_chain_events_stream},
    metrics::FlashblocksP2PMetrics,
    recorder::{FlashblocksRecorder, FlashblocksRecorderConfig},
};
use alloy_primitives::{B256, bytes::Bytes};
use alloy_rlp::BytesMut;
use alloy_rpc_types_engine::PayloadId;
use chrono::Utc;
use ed25519_dalek::{SigningKey, VerifyingKey};
use futures::{Stream, StreamExt, stream};
use parking_lot::Mutex;
use rand::Rng;
use reth_eth_wire::Capability;
use reth_ethereum::{
    network::{api::PeerId, protocol::ProtocolHandler},
    primitives::{AlloyBlockHeader, NodePrimitives},
};
use reth_network::{Peers, PeersInfo};
use reth_provider::{BlockNumReader, CanonStateSubscriptions, HeaderProvider};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_stream::wrappers::BroadcastStream;
use tokio_util::sync::CancellationToken;
use world_chain_cli::cli::FanoutArgs;
use world_chain_primitives::{
    p2p::{Authorization, AuthorizedPayload, FlashblocksP2PMsg},
    primitives::FlashblocksPayloadV1,
};

use reth_ethereum::network::{
    api::Direction,
    eth_wire::{capability::SharedCapabilities, multiplex::ProtocolConnection, protocol::Protocol},
    protocol::{ConnectionHandler, OnNotSupported},
};
/// Maximum frame size for rlpx messages.
pub(crate) const MAX_FRAME: usize = 1 << 24; // 16 MiB

/// Maximum index for flashblocks payloads.
/// Not intended to ever be hit. Since we resize the flashblocks vector dynamically,
/// this is just a sanity check to prevent excessive memory usage.
pub(crate) const MAX_FLASHBLOCK_INDEX: usize = 100;

/// The maximum number of broadcast channel messages we will buffer
/// before dropping them. In practice, we should rarely need to buffer any messages.
const BROADCAST_BUFFER_CAPACITY: usize = 100;

/// A missed flashblock should dominate modest latency differences when rotating receive peers.
const MISSED_FLASHBLOCK_PENALTY_NS: i64 = 1_000_000_000;
/// Grace window in number of flashblocks to receive late flashblocks from peers before scoring them for missing flashblocks.
///
/// This must be at least long enough to cover AUTHORIZATION_TIMESTAMP_GRACE_SEC to prevent a spam
/// attack.
pub(crate) const RECEIVE_FLASHBLOCK_GRACE_WINDOW: usize = 50;

/// Maximum number of control messages (Request/Accept/Reject/Cancel) a peer may send
/// within a sliding window before being penalized.
const MAX_CONTROL_MSGS_PER_WINDOW: u32 = 10;

/// Duration of the per-peer control-message rate-limit window.
const CONTROL_MSG_WINDOW: Duration = Duration::from_secs(30);
/// Maximum time to wait for a peer to answer a `RequestFlashblocks` message.
const RECEIVE_REQUEST_TIMEOUT_SECS: u64 = 2;
const PEER_TRUST_LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);

/// Trait bound for network handles that can be used with the flashblocks P2P protocol.
///
/// This trait combines all the necessary bounds for a network handle to be used
/// in the flashblocks P2P system, including peer management capabilities.
pub trait FlashblocksP2PNetworkHandle:
    Clone + Unpin + Peers + PeersInfo + std::fmt::Debug + 'static
{
}

impl<N: Clone + Unpin + Peers + PeersInfo + std::fmt::Debug + 'static> FlashblocksP2PNetworkHandle
    for N
{
}

/// The current publishing status of this node in the flashblocks P2P network.
///
/// This enum tracks whether we are actively publishing flashblocks, waiting to publish,
/// or not publishing at all. It also maintains information about other active publishers
/// to coordinate multi-builder scenarios and handle failover situations.
#[derive(Clone, Debug)]
pub enum PublishingStatus {
    /// We are currently publishing flashblocks.
    Publishing {
        /// The authorization token that grants us permission to publish.
        authorization: Authorization,
    },
    /// We are waiting for the previous publisher to stop.
    WaitingToPublish {
        /// The authorization token we will use once we start publishing.
        authorization: Authorization,
        /// Peers with a recent authorization to publish.
        active_publishers: Vec<ActivePublisher>,
    },
    /// We are not currently publishing flashblocks.
    NotPublishing {
        /// Peers with a recent authorization to publish.
        active_publishers: Vec<ActivePublisher>,
    },
}

impl Default for PublishingStatus {
    fn default() -> Self {
        Self::NotPublishing {
            active_publishers: Vec::new(),
        }
    }
}

/// The freshest publishing grant observed for a remote builder.
#[derive(Clone, Debug)]
pub struct ActivePublisher {
    /// The builder authorized to publish.
    pub builder_vk: VerifyingKey,
    /// The authorized slot timestamp.
    pub timestamp: u64,
    pub(super) observed_at: Instant,
}

impl ActivePublisher {
    /// Records a grant received on the local monotonic clock.
    pub fn new(builder_vk: VerifyingKey, timestamp: u64) -> Self {
        Self {
            builder_vk,
            timestamp,
            observed_at: Instant::now(),
        }
    }
}

pub(super) fn note_active_publisher(
    active_publishers: &mut Vec<ActivePublisher>,
    authorization: Authorization,
) {
    if let Some(publisher) = active_publishers
        .iter_mut()
        .find(|publisher| publisher.builder_vk == authorization.builder_vk)
    {
        if publisher.timestamp < authorization.timestamp {
            *publisher = ActivePublisher::new(authorization.builder_vk, authorization.timestamp);
        }
    } else {
        active_publishers.push(ActivePublisher::new(
            authorization.builder_vk,
            authorization.timestamp,
        ));
    }
}

/// Tracked information about a flashblock payload observed from the network.
#[derive(Clone, Debug)]
pub struct ObservedPayload {
    payload_id: PayloadId,
    timestamp: u64,
    flashblock_index: u64,
    /// Peers from which we've received this flashblock.
    received_peers: HashSet<PeerId>,
    /// Peers who we have sent this flashblock to.
    send_peers: HashSet<PeerId>,
}

/// Protocol state that stores the flashblocks P2P protocol events and coordination data.
///
/// This struct maintains the current state of flashblock publishing, including coordination
/// with other publishers, payload buffering, and ordering information. It serves as the
/// central state management for the flashblocks P2P protocol handler.
#[derive(Debug)]
pub struct FlashblocksP2PState {
    /// Blocks at or before this timestamp cannot publish after a local sequencer discards a slot.
    pub(super) abandoned_through: Option<u64>,
    pub(super) publishing_error: watch::Sender<Option<FlashblocksP2PError>>,
    /// Invalidates unfinished start notifications when publishing intent changes.
    pub(super) pending_start: CancellationToken,
    /// Invalidates stop notifications when a new local publishing session begins.
    pub(super) pending_stop: CancellationToken,
    /// Prevents an older grant from superseding a start that is still being signed.
    pub(super) pending_start_timestamp: Option<u64>,
    /// Current publishing status indicating whether we're publishing, waiting, or not publishing.
    pub publishing_status: watch::Sender<PublishingStatus>,
    /// Most recent payload ID for the current block being processed.
    pub payload_id: PayloadId,
    /// Timestamp of the most recent flashblocks payload.
    pub payload_timestamp: u64,
    /// Timestamp of the local canonical tip, which can move backwards on reorg.
    pub(super) canonical_timestamp: Option<u64>,
    /// Timestamp at which the most recent flashblock was received in ns since the unix epoch.
    pub flashblock_timestamp: i64,
    /// The index of the next flashblock to emit over the flashblocks stream.
    /// Used to maintain strict ordering of flashblock delivery.
    pub flashblock_index: usize,
    /// Buffer of flashblocks for the current payload, indexed by flashblock sequence number.
    /// Contains `None` for flashblocks not yet received, enabling out-of-order receipt
    /// while maintaining in-order delivery.
    pub flashblocks: Vec<Option<FlashblocksPayloadV1>>,
    /// Flashblocks observed from network peers, tracked until their receive grace windows expire.
    pub observed_payloads: VecDeque<ObservedPayload>,
    /// All currently connected peers and their connection state.
    pub peers: HashMap<PeerId, FlashblocksPeerState>,
}

impl Default for FlashblocksP2PState {
    fn default() -> Self {
        let (publishing_status, _) = watch::channel(PublishingStatus::default());

        Self {
            abandoned_through: None,
            publishing_error: watch::channel(None).0,
            pending_start: CancellationToken::new(),
            pending_stop: CancellationToken::new(),
            pending_start_timestamp: None,
            publishing_status,
            payload_id: PayloadId::default(),
            payload_timestamp: 0,
            canonical_timestamp: None,
            flashblock_timestamp: 0,
            flashblock_index: 0,
            flashblocks: Vec::new(),
            observed_payloads: VecDeque::new(),
            peers: HashMap::new(),
        }
    }
}

impl FlashblocksP2PState {
    /// Returns the connection state of a peer.
    pub(crate) fn connection_state(&self, peer_id: &PeerId) -> Option<&FlashblocksPeerState> {
        self.peers.get(peer_id)
    }

    pub(crate) fn connection_state_mut(
        &mut self,
        peer_id: &PeerId,
    ) -> Option<&mut FlashblocksPeerState> {
        self.peers.get_mut(peer_id)
    }

    /// Marks receiving a flashblock from a peer and returns whether this is the first time we've observed this peer receive this flashblock.
    ///
    /// Called when a flashblock is received from any peer.
    pub(crate) fn note_peer_received_flashblock(
        &mut self,
        authorization: &Authorization,
        flashblock: &FlashblocksPayloadV1,
        peer_id: PeerId,
    ) -> bool {
        if let Some(observed_payload) = self.observed_payloads.iter_mut().find(|observed_payload| {
            observed_payload.payload_id == flashblock.payload_id
                && observed_payload.flashblock_index == flashblock.index
        }) {
            return observed_payload.received_peers.insert(peer_id);
        }

        if self.observed_payloads.len() >= RECEIVE_FLASHBLOCK_GRACE_WINDOW {
            let evicted = self.observed_payloads.pop_front().unwrap();
            for (peer_id, connection) in &mut self.peers {
                if connection.receive_status_timestamp + 2 <= evicted.timestamp
                    && !evicted.received_peers.contains(peer_id)
                    && !evicted.send_peers.contains(peer_id)
                    && let ReceiveStatus::Receiving { score } = &mut connection.receive_status
                {
                    tracing::trace!(
                        target: "flashblocks::p2p",
                        %peer_id,
                        payload_id = %evicted.payload_id,
                        flashblock_index = evicted.flashblock_index,
                        "scoring peer for missed flashblock",
                    );
                    score.record(MISSED_FLASHBLOCK_PENALTY_NS);
                    connection.metrics.increment_missed_flashblocks();
                }
            }
        }

        self.observed_payloads.push_back(ObservedPayload {
            payload_id: flashblock.payload_id,
            timestamp: authorization.timestamp,
            flashblock_index: flashblock.index,
            received_peers: HashSet::from([peer_id]),
            send_peers: HashSet::new(),
        });

        true
    }

    /// Returns whether we've seen a given flashblock from a given peer.
    pub(crate) fn peer_received_flashblock(
        &self,
        peer_id: PeerId,
        payload_id: PayloadId,
        index: u64,
    ) -> bool {
        self.observed_payloads
            .iter()
            .find(|observed_payload| {
                observed_payload.payload_id == payload_id
                    && observed_payload.flashblock_index == index
            })
            .is_some_and(|observed_payload| observed_payload.received_peers.contains(&peer_id))
    }

    /// Sends an already serialized message to all connected peers.
    pub(crate) fn send_to_all_peers(&self, bytes: BytesMut) {
        let bytes = bytes.freeze();
        for (peer_id, conn) in &self.peers {
            if !conn.try_send_control(bytes.clone()) {
                conn.reset_connection(*peer_id, "publisher control could not be queued");
            }
        }
    }

    /// Sends a serialized flashblock to peers in the current send set that have not
    /// already delivered that flashblock to us.
    fn send_flashblock_to_send_set(
        &mut self,
        payload_id: PayloadId,
        flashblock_index: u64,
        base_epoch: Option<u64>,
        bytes: &Bytes,
    ) {
        let mut observed = self.observed_payloads.iter_mut().find(|observed| {
            observed.payload_id == payload_id && observed.flashblock_index == flashblock_index
        });
        for (peer_id, conn) in &mut self.peers {
            if conn.reset.is_cancelled()
                || !conn.send_enabled
                || observed
                    .as_ref()
                    .is_some_and(|observed| observed.received_peers.contains(peer_id))
            {
                continue;
            }
            if conn.try_send_frame(bytes) {
                if let Some(observed) = observed.as_mut() {
                    observed.send_peers.insert(*peer_id);
                }
                if let Some(epoch) = base_epoch {
                    // This peer can suppress the echo without advancing its receive epoch.
                    conn.note_forwarded_base(payload_id, epoch);
                }
                conn.metrics.record_outbound_bandwidth_bytes(bytes.len());
            } else {
                metrics::counter!("worldchain.flashblocks.p2p.outbound_frame_dropped").increment(1);
            }
        }
    }

    /// Sends a control message directly to a specific peer.
    fn send_direct(&self, peer_id: PeerId, msg: FlashblocksP2PMsg) -> bool {
        self.peers
            .get(&peer_id)
            .is_some_and(|conn| conn.try_send_control(msg.encode().freeze()))
    }

    /// Returns `true` if the peer has exceeded the control-message rate limit.
    fn check_control_rate_limit(&mut self, peer_id: &PeerId) -> bool {
        let Some(peer_state) = self.peers.get_mut(peer_id) else {
            return true;
        };
        let now = Instant::now();
        if now.duration_since(peer_state.control_msg_window_start) > CONTROL_MSG_WINDOW {
            peer_state.control_msg_count = 0;
            peer_state.control_msg_window_start = now;
        }
        peer_state.control_msg_count += 1;
        peer_state.control_msg_count > MAX_CONTROL_MSGS_PER_WINDOW
    }

    fn num_receive_peers(&self) -> usize {
        self.peers
            .values()
            .filter(|peer_state| {
                !peer_state.reset.is_cancelled()
                    && matches!(peer_state.receive_status, ReceiveStatus::Receiving { .. })
            })
            .count()
    }

    fn receive_retry_cooldown_secs(ctx: &FlashblocksP2PCtx) -> u64 {
        ctx.fanout_args
            .rotation_interval
            .max(CONTROL_MSG_WINDOW.as_secs())
    }

    fn can_request_peer(peer: &FlashblocksPeerState, now: u64, cooldown: u64) -> bool {
        !peer.reset.is_cancelled()
            && peer.receive_status == ReceiveStatus::NotReceiving
            && (peer.receive_status_timestamp == 0
                || now.saturating_sub(peer.receive_status_timestamp) >= cooldown)
    }

    fn clear_receive_state(peer_state: &mut FlashblocksPeerState, receive_status_timestamp: u64) {
        peer_state.receive_status = ReceiveStatus::NotReceiving;
        peer_state.receive_status_timestamp = receive_status_timestamp;
    }

    fn available_receive_candidates(&self, ctx: &FlashblocksP2PCtx) -> Vec<(PeerId, bool)> {
        let now = Utc::now().timestamp() as u64;
        let retry_cooldown = Self::receive_retry_cooldown_secs(ctx);
        self.peers
            .iter()
            .filter_map(|(peer_id, peer_state)| {
                if Self::can_request_peer(peer_state, now, retry_cooldown) {
                    Some((*peer_id, peer_state.trusted))
                } else {
                    None
                }
            })
            .collect()
    }

    fn begin_requesting_peer(&mut self, peer_id: PeerId) {
        let queued = self.send_direct(peer_id, FlashblocksP2PMsg::RequestFlashblocks);
        let Some(peer_state) = self.connection_state_mut(&peer_id) else {
            return;
        };
        let now = Utc::now().timestamp() as u64;
        if queued {
            peer_state.set_receive_control(ReceiveStatus::Requesting, now);
        } else {
            peer_state.receive_status_timestamp = now;
        }
        tracing::trace!(
            target: "flashblocks::p2p",
            %peer_id,
            queued,
            "attempted RequestFlashblocks",
        );
    }

    fn num_receive_or_requesting_peers(&self) -> usize {
        self.peers
            .values()
            .filter(|peer_state| {
                !peer_state.reset.is_cancelled()
                    && matches!(
                        peer_state.receive_status,
                        ReceiveStatus::Receiving { .. } | ReceiveStatus::Requesting
                    )
            })
            .count()
    }

    pub fn maybe_request_receive_peers(&mut self, ctx: &FlashblocksP2PCtx) {
        let now = Utc::now().timestamp() as u64;
        let retry_cooldown = Self::receive_retry_cooldown_secs(ctx);
        // First, request any force-receive peers that are connected but not yet
        // receiving/requesting, regardless of the max_receive_peers limit.
        for force_peer in &ctx.fanout_args.force_receive_peers {
            if let Some(peer_state) = self.peers.get(force_peer)
                && Self::can_request_peer(peer_state, now, retry_cooldown)
            {
                self.begin_requesting_peer(*force_peer);
            }
        }

        // Then fill remaining slots with regular candidates.
        while self.num_receive_or_requesting_peers() < ctx.fanout_args.max_receive_peers {
            let candidates = self.available_receive_candidates(ctx);
            if candidates.is_empty() {
                return;
            }
            let rand = rand::rng().random_range(0..candidates.len());
            self.begin_requesting_peer(candidates[rand].0);
        }
    }

    fn expire_stale_receive_requests(&mut self, ctx: &FlashblocksP2PCtx) {
        let now = Utc::now().timestamp() as u64;
        let retry_cooldown = Self::receive_retry_cooldown_secs(ctx);

        for (peer_id, peer_state) in &mut self.peers {
            match peer_state.receive_status {
                ReceiveStatus::Cancelling => {
                    if !Self::try_cancel_receive(peer_state, now)
                        && peer_state.receive_control_since.elapsed()
                            >= Duration::from_secs(retry_cooldown)
                    {
                        peer_state
                            .reset_connection(*peer_id, "receive cancellation could not be queued");
                    }
                }
                ReceiveStatus::Draining
                    if peer_state.receive_control_since.elapsed()
                        >= Duration::from_secs(retry_cooldown) =>
                {
                    Self::clear_receive_state(peer_state, now.saturating_sub(retry_cooldown));
                }
                ReceiveStatus::TimedOut
                    if peer_state.receive_control_since.elapsed()
                        >= Duration::from_secs(retry_cooldown) =>
                {
                    peer_state.reset_connection(*peer_id, "subscription response did not arrive");
                }
                _ => {}
            }
            if matches!(peer_state.receive_status, ReceiveStatus::Requesting)
                && peer_state.receive_control_since.elapsed()
                    >= Duration::from_secs(RECEIVE_REQUEST_TIMEOUT_SECS)
            {
                tracing::trace!(
                    target: "flashblocks::p2p",
                    %peer_id,
                    "receive request timed out, releasing receive slot",
                );
                peer_state.set_receive_control(ReceiveStatus::TimedOut, now);
            }
        }

        self.maybe_request_receive_peers(ctx);
    }

    fn try_cancel_receive(peer_state: &mut FlashblocksPeerState, now: u64) -> bool {
        if !peer_state.try_send_control(FlashblocksP2PMsg::CancelFlashblocks.encode().freeze()) {
            return false;
        }
        peer_state.set_receive_control(ReceiveStatus::Draining, now);
        true
    }

    fn worst_receive_peer(&self, ctx: &FlashblocksP2PCtx) -> Option<PeerId> {
        self.peers
            .iter()
            .filter_map(|(peer_id, peer_state)| {
                if peer_state.reset.is_cancelled()
                    || ctx.fanout_args.force_receive_peers.contains(peer_id)
                {
                    return None;
                }
                let ReceiveStatus::Receiving { score } = &peer_state.receive_status else {
                    return None;
                };
                Some((
                    *peer_id,
                    peer_state.missing_base_epoch.is_some(),
                    score.value(),
                ))
            })
            .max_by_key(|(_, missing_base, score)| (*missing_base, score.is_none(), *score))
            .map(|(peer_id, _, _)| peer_id)
    }

    fn maybe_start_rotation(&mut self, ctx: &FlashblocksP2PCtx) {
        if self.num_receive_peers() < ctx.fanout_args.max_receive_peers {
            return;
        }

        let Some(evict) = self.worst_receive_peer(ctx) else {
            return;
        };

        let candidates = self.available_receive_candidates(ctx);
        if candidates.is_empty() {
            return;
        }

        let rand = rand::rng().random_range(0..candidates.len());
        let candidate = candidates[rand].0;

        tracing::trace!(
            target: "flashblocks::p2p",
            evicted_peer = %evict,
            new_peer = %candidate,
            "rotating receive peer",
        );

        let evict_timestamp = Utc::now().timestamp() as u64;
        if let Some(evict_state) = self.connection_state_mut(&evict) {
            evict_state.draining_previous_receive = true;
            evict_state.set_receive_control(ReceiveStatus::Cancelling, evict_timestamp);
            Self::try_cancel_receive(evict_state, evict_timestamp);
        }

        self.begin_requesting_peer(candidate);
    }

    /// Returns `Err` if the peer should receive a reputation penalty.
    fn handle_request(
        &mut self,
        ctx: &FlashblocksP2PCtx,
        peer_id: PeerId,
    ) -> Result<Option<Arc<CancellationToken>>, ()> {
        if self.check_control_rate_limit(&peer_id) {
            tracing::trace!(
                target: "flashblocks::p2p",
                %peer_id,
                "rejecting RequestFlashblocks: rate limit exceeded",
            );
            return Err(());
        }

        let Some(peer_state) = self.connection_state(&peer_id) else {
            return Ok(None);
        };

        if peer_state.send_enabled || peer_state.send_request_pending {
            tracing::trace!(
                target: "flashblocks::p2p",
                %peer_id,
                "rejecting RequestFlashblocks: already sending to peer",
            );
            return Err(());
        }

        if self.has_send_capacity(ctx) {
            self.respond_to_send_request(peer_id, true);
            return Ok(None);
        }

        // Only current network membership may grant an exemption at capacity.
        let Some(peer_state) = self.connection_state_mut(&peer_id) else {
            return Ok(None);
        };
        peer_state.send_request_pending = true;
        Ok(Some(peer_state.restart_trust_lookup()))
    }

    fn has_send_capacity(&self, ctx: &FlashblocksP2PCtx) -> bool {
        self.peers
            .values()
            .filter(|s| s.send_enabled && !s.reset.is_cancelled())
            .count()
            < ctx.fanout_args.max_send_peers
    }

    fn respond_to_send_request(&mut self, peer_id: PeerId, accepted: bool) {
        let Some(peer_state) = self.connection_state_mut(&peer_id) else {
            return;
        };
        if peer_state.reset.is_cancelled() {
            return;
        }
        let response = if accepted {
            FlashblocksP2PMsg::AcceptFlashblocks
        } else {
            FlashblocksP2PMsg::RejectFlashblocks
        };
        let queued = peer_state.try_send_control(response.encode().freeze());
        tracing::trace!(
            target: "flashblocks::p2p",
            %peer_id,
            trusted = peer_state.trusted,
            accepted,
            queued,
            "responded to RequestFlashblocks",
        );
        peer_state.send_enabled = accepted && queued;
        if !queued {
            peer_state.reset_connection(peer_id, "subscription response could not be queued");
        }
    }

    fn finish_peer_trust_lookup(
        &mut self,
        ctx: &FlashblocksP2PCtx,
        peer_id: PeerId,
        lookup: &Arc<CancellationToken>,
        trusted: bool,
    ) {
        let Some(peer_state) = self.connection_state_mut(&peer_id) else {
            return;
        };
        if lookup.is_cancelled()
            || peer_state
                .trust_lookup
                .as_ref()
                .is_none_or(|active| !Arc::ptr_eq(active, lookup))
        {
            return;
        }
        peer_state.set_trusted(peer_id, trusted);
        peer_state.trust_lookup = None;
        if std::mem::take(&mut peer_state.send_request_pending) {
            self.respond_to_send_request(peer_id, trusted || self.has_send_capacity(ctx));
        }
    }

    /// Returns `Err` if the peer should receive a reputation penalty.
    fn handle_accept(&mut self, ctx: &FlashblocksP2PCtx, peer_id: PeerId) -> Result<(), ()> {
        if self.check_control_rate_limit(&peer_id) {
            return Err(());
        }

        let Some(peer_state) = self.connection_state_mut(&peer_id) else {
            return Ok(());
        };

        match peer_state.receive_status {
            ReceiveStatus::Requesting => {
                tracing::trace!(
                    target: "flashblocks::p2p",
                    %peer_id,
                    "peer accepted our receive request, now receiving flashblocks",
                );
                peer_state.draining_previous_receive = false;
                peer_state.set_receive_control(
                    ReceiveStatus::Receiving {
                        score: Score::new(ctx.fanout_args.score_samples),
                    },
                    peer_state.receive_status_timestamp,
                );
                Ok(())
            }
            ReceiveStatus::TimedOut => {
                let now = Utc::now().timestamp() as u64;
                peer_state.draining_previous_receive = true;
                peer_state.set_receive_control(ReceiveStatus::Cancelling, now);
                Self::try_cancel_receive(peer_state, now);
                Ok(())
            }
            // Unsolicited accept — we never asked this peer.
            _ => {
                tracing::trace!(
                    target: "flashblocks::p2p",
                    %peer_id,
                    status = ?peer_state.receive_status,
                    "received unsolicited AcceptFlashblocks",
                );
                Err(())
            }
        }
    }

    /// Returns `Err` if the peer should receive a reputation penalty.
    fn handle_reject(&mut self, ctx: &FlashblocksP2PCtx, peer_id: PeerId) -> Result<(), ()> {
        if self.check_control_rate_limit(&peer_id) {
            return Err(());
        }

        let Some(peer_state) = self.connection_state_mut(&peer_id) else {
            return Ok(());
        };

        match peer_state.receive_status {
            ReceiveStatus::Requesting | ReceiveStatus::TimedOut => {
                tracing::trace!(
                    target: "flashblocks::p2p",
                    %peer_id,
                    "peer rejected our receive request, will try another peer",
                );
                Self::clear_receive_state(peer_state, Utc::now().timestamp() as u64);
                self.maybe_request_receive_peers(ctx);
                Ok(())
            }
            // Unsolicited reject — we never asked this peer.
            _ => {
                tracing::trace!(
                    target: "flashblocks::p2p",
                    %peer_id,
                    status = ?peer_state.receive_status,
                    "received unsolicited RejectFlashblocks",
                );
                Err(())
            }
        }
    }

    /// Returns `Err` if the peer should receive a reputation penalty.
    fn handle_cancel(&mut self, peer_id: PeerId) -> Result<(), ()> {
        if self.check_control_rate_limit(&peer_id) {
            return Err(());
        }

        let Some(peer_state) = self.connection_state_mut(&peer_id) else {
            return Ok(());
        };

        if std::mem::take(&mut peer_state.send_request_pending) {
            if let Some(lookup) = peer_state.trust_lookup.take() {
                lookup.cancel();
            }
            return Ok(());
        }
        if !peer_state.send_enabled {
            tracing::trace!(
                target: "flashblocks::p2p",
                %peer_id,
                "received CancelFlashblocks from peer we are not sending to",
            );
            return Err(());
        }

        tracing::trace!(
            target: "flashblocks::p2p",
            %peer_id,
            "peer cancelled flashblocks, removing from send set",
        );
        peer_state.send_enabled = false;
        Ok(())
    }
}

/// Context struct containing shared resources for the flashblocks P2P protocol.
///
/// This struct holds the network handle, cryptographic keys, and communication channels
/// used across all connections in the flashblocks P2P protocol. It provides the shared
/// infrastructure needed for message verification, signing, and broadcasting.
#[derive(Clone, Debug)]
pub struct FlashblocksP2PCtx {
    /// Opt-in capture of original signed envelopes for public verification.
    pub evidence: Option<crate::evidence::FlashblockEvidenceStore>,
    /// Authorizer's verifying key used to verify authorization signatures from rollup-boost.
    pub authorizer_vk: VerifyingKey,
    /// Flashblocks configuration including signing keys and fanout args.
    pub fanout_args: FanoutArgs,
    /// Aggregate metrics for the flashblocks P2P protocol.
    pub metrics: FlashblocksP2PMetrics,
    /// Broadcast sender for verified and strictly ordered flashblock payloads.
    /// Used by RPC overlays and other consumers of flashblock data.
    pub flashblock_tx: broadcast::Sender<FlashblocksPayloadV1>,
    /// Optional persistent recorder for accepted ordered flashblocks.
    pub recorder: Option<FlashblocksRecorder>,
}

/// Handle for the flashblocks P2P protocol.
///
/// Encapsulates the shared context and mutable state of the flashblocks
/// P2P protocol.
#[derive(Clone, Debug)]
pub enum Publisher {
    Local(SigningKey),
    Remote(world_chain_signer::PublicationSigner),
}

#[derive(Clone, Debug)]
pub struct FlashblocksHandle {
    /// Shared context containing network handle, keys, and communication channels.
    pub ctx: FlashblocksP2PCtx,
    /// Builder signing key used to sign outgoing authorized P2P messages.
    pub(crate) publisher: Option<Publisher>,
    pub(crate) publication_fence: Option<LocalPublicationFence>,
    /// One active control and one cancellable handover while old I/O drains.
    pub(super) control_admission: Arc<tokio::sync::Semaphore>,
    pub(super) pending_authorizations: Arc<Mutex<Vec<std::sync::Weak<Authorization>>>>,
    /// Thread-safe mutable state of the flashblocks protocol.
    /// Protected by a mutex to allow concurrent access from multiple connections.
    pub state: Arc<Mutex<FlashblocksP2PState>>,
}

/// Supplies the currently admitted local publishing epoch.
pub trait PublicationAuthority: std::fmt::Debug + Send + Sync {
    fn publication_epoch(&self) -> Option<u64>;
}

/// Binds in-process grants to the epoch that issued them without changing signed P2P bytes.
#[derive(Clone, Debug)]
pub struct LocalPublicationFence {
    authority: Arc<dyn PublicationAuthority>,
    grant: Arc<Mutex<Option<(PayloadId, u64, u64)>>>,
}

impl LocalPublicationFence {
    pub fn new(authority: Arc<dyn PublicationAuthority>) -> Self {
        Self {
            authority,
            grant: Arc::new(Mutex::new(None)),
        }
    }

    pub fn bind_grant(&self, id: PayloadId, timestamp: u64) -> bool {
        let Some(epoch) = self.authority.publication_epoch() else {
            return false;
        };
        *self.grant.lock() = Some((id, timestamp, epoch));
        true
    }

    fn permits(&self, authorization: Authorization) -> bool {
        let Some(epoch) = self.authority.publication_epoch() else {
            return false;
        };
        *self.grant.lock() == Some((authorization.payload_id, authorization.timestamp, epoch))
    }
}

impl FlashblocksHandle {
    pub fn new(authorizer_vk: VerifyingKey, builder_sk: Option<SigningKey>) -> Self {
        Self::with_fanout_args(authorizer_vk, builder_sk, FanoutArgs::default())
    }

    pub fn with_fanout_args(
        authorizer_vk: VerifyingKey,
        builder_sk: Option<SigningKey>,
        fanout_args: FanoutArgs,
    ) -> Self {
        Self::with_fanout_args_and_recorder(authorizer_vk, builder_sk, fanout_args, None)
    }

    pub fn with_fanout_args_and_recorder(
        authorizer_vk: VerifyingKey,
        builder_sk: Option<SigningKey>,
        fanout_args: FanoutArgs,
        recorder_config: Option<FlashblocksRecorderConfig>,
    ) -> Self {
        Self::with_publisher(
            authorizer_vk,
            builder_sk.map(Publisher::Local),
            fanout_args,
            recorder_config,
        )
    }

    pub fn with_publisher(
        authorizer_vk: VerifyingKey,
        publisher: Option<Publisher>,
        fanout_args: FanoutArgs,
        recorder_config: Option<FlashblocksRecorderConfig>,
    ) -> Self {
        let flashblock_tx = broadcast::Sender::new(BROADCAST_BUFFER_CAPACITY);
        let state = Arc::new(Mutex::new(FlashblocksP2PState::default()));
        let metrics = FlashblocksP2PMetrics::default();
        let recorder = recorder_config.map(FlashblocksRecorder::spawn);
        let ctx = FlashblocksP2PCtx {
            evidence: None,
            authorizer_vk,
            fanout_args,
            metrics,
            flashblock_tx,
            recorder,
        };
        let handle = Self {
            ctx,
            publisher,
            publication_fence: None,
            control_admission: Arc::new(tokio::sync::Semaphore::new(2)),
            pending_authorizations: Arc::default(),
            state,
        };
        let moved_handle = handle.clone();

        tokio::spawn(async move {
            let mut rotation_interval = tokio::time::interval(Duration::from_secs(
                moved_handle.ctx.fanout_args.rotation_interval,
            ));
            rotation_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            rotation_interval.tick().await;

            loop {
                rotation_interval.tick().await;
                let mut state = moved_handle.state.lock();
                state.expire_stale_receive_requests(&moved_handle.ctx);
                state.maybe_start_rotation(&moved_handle.ctx);
            }
        });

        handle
    }

    pub fn with_local_publication_fence(mut self, fence: Option<LocalPublicationFence>) -> Self {
        self.publication_fence = fence;
        self
    }

    pub fn check_local_publication(
        &self,
        authorization: Authorization,
    ) -> Result<(), FlashblocksP2PError> {
        if self
            .publication_fence
            .as_ref()
            .is_some_and(|fence| !fence.permits(authorization))
        {
            return Err(FlashblocksP2PError::NotClearedToPublish);
        }
        Ok(())
    }

    pub(crate) fn on_peer_connected<N: FlashblocksP2PNetworkHandle>(
        &self,
        network: N,
        peer_id: PeerId,
        outbound_tx: mpsc::Sender<OutboundMessage>,
    ) -> Arc<CancellationToken> {
        let mut conn_state = FlashblocksPeerState::new(peer_id);
        let reset = conn_state.reset.clone();
        // Ignore self-connections (can occur when discovery hairpins through the NLB).
        if peer_id == network.local_node_record().id {
            reset.cancel();
            return reset;
        }

        let lookup = conn_state.restart_trust_lookup();
        {
            let mut state = self.state.lock();
            conn_state.outbound_tx = Some(outbound_tx);
            let network = network.clone();
            conn_state.disconnect = Some(PeerDisconnect(Arc::new(move |peer| {
                network.disconnect_peer(peer);
            })));
            let replaced = state.peers.insert(peer_id, conn_state);

            tracing::trace!(
                target: "flashblocks::p2p",
                %peer_id,
                total_peers = state.peers.len(),
                "flashblocks peer connected",
            );

            if let Some(replaced) = replaced {
                replaced.reset.cancel();
            } else {
                self.ctx.metrics.increment_connected_peers();
            }

            state.maybe_request_receive_peers(&self.ctx);
        }

        self.refresh_peer_trust(network, peer_id, lookup);
        reset
    }

    fn refresh_peer_trust<N: FlashblocksP2PNetworkHandle>(
        &self,
        network: N,
        peer_id: PeerId,
        lookup_token: Arc<CancellationToken>,
    ) {
        let handle = self.clone();
        tokio::spawn(async move {
            const MAX_RETRIES: u32 = 5;
            const RETRY_DELAY: Duration = Duration::from_millis(100);

            let lookup = async {
                for attempt in 1..=MAX_RETRIES {
                    if attempt > 1 {
                        tokio::time::sleep(RETRY_DELAY).await;
                    }
                    match network.get_peer_by_id(peer_id).await {
                        Ok(Some(peer_info)) => {
                            return peer_info.kind.is_trusted() || peer_info.kind.is_static();
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::trace!(target: "flashblocks::p2p", %peer_id, %error, attempt, "peer classification lookup failed");
                        }
                    }
                }
                false
            };
            let trusted = tokio::select! {
                biased;
                () = lookup_token.cancelled() => return,
                result = tokio::time::timeout(PEER_TRUST_LOOKUP_TIMEOUT, lookup) => {
                    result.unwrap_or(false)
                }
            };
            handle.state.lock().finish_peer_trust_lookup(
                &handle.ctx,
                peer_id,
                &lookup_token,
                trusted,
            );
        });
    }

    pub(crate) fn on_peer_disconnected(
        &self,
        peer_id: PeerId,
        connection: &Arc<CancellationToken>,
    ) {
        let mut state = self.state.lock();
        if state
            .peers
            .get(&peer_id)
            .is_none_or(|peer| !Arc::ptr_eq(&peer.reset, connection))
        {
            return;
        }
        let removed = state.peers.remove(&peer_id);

        if let Some(conn_state) = &removed {
            conn_state.reset.cancel();
            tracing::trace!(
                target: "flashblocks::p2p",
                %peer_id,
                was_sending = conn_state.send_enabled,
                receive_status = ?conn_state.receive_status,
                remaining_peers = state.peers.len(),
                "flashblocks peer disconnected",
            );
            self.ctx.metrics.decrement_connected_peers();
        }

        state.maybe_request_receive_peers(&self.ctx);
    }

    /// Returns `Err` if the peer should receive a reputation penalty.
    pub(crate) fn handle_request_message<N: FlashblocksP2PNetworkHandle>(
        &self,
        network: N,
        peer_id: PeerId,
        connection: &Arc<CancellationToken>,
    ) -> Result<(), ()> {
        let refresh = {
            let mut state = self.state.lock();
            if connection.is_cancelled()
                || state
                    .connection_state(&peer_id)
                    .is_none_or(|peer| !Arc::ptr_eq(&peer.reset, connection))
            {
                return Ok(());
            }
            state.handle_request(&self.ctx, peer_id)?
        };
        if let Some(lookup) = refresh {
            self.refresh_peer_trust(network, peer_id, lookup);
        }
        Ok(())
    }

    /// Returns `Err` if the peer should receive a reputation penalty.
    pub(crate) fn handle_accept_message(&self, peer_id: PeerId) -> Result<(), ()> {
        let mut state = self.state.lock();
        state.handle_accept(&self.ctx, peer_id)
    }

    /// Returns `Err` if the peer should receive a reputation penalty.
    pub(crate) fn handle_reject_message(&self, peer_id: PeerId) -> Result<(), ()> {
        let mut state = self.state.lock();
        state.handle_reject(&self.ctx, peer_id)
    }

    /// Returns `Err` if the peer should receive a reputation penalty.
    pub(crate) fn handle_cancel_message(&self, peer_id: PeerId) -> Result<(), ()> {
        let mut state = self.state.lock();
        state.handle_cancel(peer_id)
    }

    /// Returns a [`WorldChainEventsStream`] merging flashblocks from the P2P
    /// broadcast channel with canonical chain notifications from `provider`.
    ///
    /// The caller's `hook` is invoked on each yielded event before it is
    /// delivered to the consumer.
    pub fn event_stream<T, P, N, F>(&self, provider: P, hook: F) -> WorldChainEventsStream<T>
    where
        T: Send + Sync + 'static,
        P: CanonStateSubscriptions<Primitives = N>
            + HeaderProvider
            + BlockNumReader
            + Clone
            + Send
            + Sync
            + 'static,
        N: NodePrimitives,
        F: FnMut(&WorldChainEvent<T>) -> Option<WorldChainEvent<T>> + Send + 'static,
    {
        // Seed the canon stream with the provider's current best block so
        // BufferedFlashblocks has a valid canon_tip from the first poll.
        // Without this, flashblocks arriving before the first
        // canonical_state_stream notification are buffered indefinitely.
        let initial_tip = provider
            .sealed_header(provider.best_block_number().unwrap_or(0))
            .ok()
            .flatten()
            .map(|h| {
                self.state.lock().canonical_timestamp = Some(h.timestamp());
                ChainEvent::Canon(alloy_eips::BlockNumHash {
                    number: h.number(),
                    hash: h.hash(),
                })
            });

        let state = self.state.clone();
        let canon = futures::stream::iter(initial_tip)
            .chain(provider.canonical_state_stream().map(move |notification| {
                let tip = notification.tip();
                state.lock().canonical_timestamp = Some(tip.timestamp());
                ChainEvent::Canon(tip.num_hash())
            }))
            .boxed();

        world_chain_events_stream(
            BroadcastStream::new(self.ctx.flashblock_tx.subscribe())
                .filter_map(|x| {
                    futures::future::ready(match x {
                        Ok(fb) => Some(fb),
                        Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(
                            n,
                        )) => {
                            tracing::warn!(missed = n, "flashblocks broadcast receiver lagged");
                            None
                        }
                    })
                })
                .map(|fb| ChainEvent::Pending(Arc::new(fb)))
                .boxed(),
            canon,
            self.ctx.metrics.clone(),
            hook,
        )
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn flashblocks_tx(&self) -> broadcast::Sender<FlashblocksPayloadV1> {
        self.ctx.flashblock_tx.clone()
    }
}

/// Main protocol handler for the flashblocks P2P protocol.
///
/// # Important
///
/// You must call `NetworkBuilder::add_rlpx_sub_protocol` to register the rlpx sub protocol
/// _before_ starting the network to avoid a race condition where trusted peers are connected
/// before the protocol is live.
///
/// This handler manages incoming and outgoing connections, coordinates flashblock publishing,
/// and maintains the protocol state across all peer connections. It implements the core
/// logic for multi-builder coordination and failover scenarios in HA sequencer setups.
#[derive(Clone, Debug)]
pub struct FlashblocksP2PProtocol<N> {
    /// Network handle used to update peer reputation and manage connections.
    pub network: N,
    /// Shared context containing network handle, keys, and communication channels.
    pub handle: FlashblocksHandle,
}

impl<N: FlashblocksP2PNetworkHandle> FlashblocksP2PProtocol<N> {
    /// Creates a new flashblocks P2P protocol handler.
    ///
    /// Initializes the handler with the necessary cryptographic keys, network handle,
    /// and communication channels. The handler starts in a non-publishing state.
    ///
    /// # Arguments
    /// * `network` - Network handle for peer management and reputation updates
    /// * `handle` - Shared handle containing the protocol context and mutable state
    pub fn new(network: N, handle: FlashblocksHandle) -> Self {
        Self {
            network: network.clone(),
            handle,
        }
    }
}

impl<N> FlashblocksP2PProtocol<N> {
    /// Returns the P2P capability for the flashblocks v2 protocol.
    ///
    /// This capability is used during devp2p handshake to advertise support
    /// for the flashblocks protocol with protocol name "flblk" and version 2.
    pub fn capability() -> Capability {
        Capability::new_static("flblk", 2)
    }
}

impl FlashblocksHandle {
    /// Configure capture before handing clones to network and execution consumers.
    pub fn with_evidence_store(mut self, store: crate::evidence::FlashblockEvidenceStore) -> Self {
        self.ctx.evidence = Some(store);
        self
    }

    /// Retrieves the next flashblock from the protocol state based on the provided cursor.
    ///
    /// Will return the flashblock at the cursor if it exists.
    /// Will return the first flashblock if the cursor points to a different payload or is None.
    /// Returns None if the flashblock at the cursor or the first flashblock does not exist.
    fn next_flashblock_from_state(
        state: &FlashblocksP2PState,
        cursor: Option<&(PayloadId, usize)>,
    ) -> Option<FlashblocksPayloadV1> {
        match cursor {
            Some((payload_id, next_index)) if *payload_id == state.payload_id => state
                .flashblocks
                .get(*next_index)
                .and_then(|flashblock| flashblock.clone()),
            _ => state
                .flashblocks
                .first()
                .and_then(|flashblock| flashblock.clone()),
        }
    }

    /// Returns the builder signing key if configured.
    pub fn builder_sk(&self) -> Result<&SigningKey, FlashblocksP2PError> {
        match &self.publisher {
            Some(Publisher::Local(key)) => Ok(key),
            _ => Err(FlashblocksP2PError::MissingBuilderSk),
        }
    }

    pub fn publisher_key(&self) -> Result<VerifyingKey, FlashblocksP2PError> {
        match &self.publisher {
            Some(Publisher::Local(key)) => Ok(key.verifying_key()),
            Some(Publisher::Remote(signer)) => Ok(signer.public_key()),
            None => Err(FlashblocksP2PError::MissingBuilderSk),
        }
    }

    pub fn can_publish(&self) -> bool {
        self.publisher.is_some()
    }
    pub fn is_remote_publisher(&self) -> bool {
        matches!(self.publisher, Some(Publisher::Remote(_)))
    }

    pub async fn await_authorized_clearance(
        &self,
        wanted: Authorization,
    ) -> Result<(), FlashblocksP2PError> {
        let (mut status, mut errors) = {
            let state = self.state.lock();
            (
                state.publishing_status.subscribe(),
                state.publishing_error.subscribe(),
            )
        };
        loop {
            if let Some(error) = errors.borrow().clone() {
                return Err(error);
            }
            if let PublishingStatus::Publishing { authorization } = *status.borrow() {
                return if authorization == wanted {
                    Ok(())
                } else {
                    Err(FlashblocksP2PError::StaleControlMessage)
                };
            }
            tokio::select! {
                result=status.changed()=>result.map_err(|_|FlashblocksP2PError::StaleControlMessage)?,
                result=errors.changed()=>result.map_err(|_|FlashblocksP2PError::StaleControlMessage)?,
            }
        }
    }

    /// Publishes a newly created flashblock from the payload builder to the P2P network.
    ///
    /// This method validates that the builder has authorization to publish and that
    /// the authorization matches the current publishing session. The flashblock is
    /// then processed, cached, and forwarded to peers in the current send set.
    ///
    /// # Arguments
    /// * `authorized_payload` - The signed flashblock payload with authorization
    ///
    /// # Returns
    /// * `Ok(())` if the flashblock was successfully published
    /// * `Err` if the builder lacks authorization or the authorization is outdated
    ///
    /// # Note
    /// You must call `start_publishing` before calling this method to establish
    /// authorization for the current block.
    pub fn publish_new(
        &self,
        authorized_payload: AuthorizedPayload<FlashblocksPayloadV1>,
    ) -> Result<(), FlashblocksP2PError> {
        self.publish_new_with_commit(authorized_payload, || Ok(()))
    }

    /// Commit local preconfirmation state only while this exact session is still cleared.
    pub fn publish_new_with_commit<E: From<FlashblocksP2PError>>(
        &self,
        authorized_payload: AuthorizedPayload<FlashblocksPayloadV1>,
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        self.publish_guarded(authorized_payload, None, |_, _| {
            commit()?;
            Ok(None)
        })
    }

    pub fn publish_new_with_lease<E: From<FlashblocksP2PError>>(
        &self,
        authorized_payload: AuthorizedPayload<FlashblocksPayloadV1>,
        lease: &super::PublishingLease,
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        self.publish_guarded(authorized_payload, Some(lease), |_, _| {
            commit()?;
            Ok(None)
        })
    }

    /// Returns the highest accepted Flashblock index and hash for this payload.
    pub fn received_prefix_head(&self, id: PayloadId, timestamp: u64) -> Option<(u64, B256)> {
        Self::received_head(&self.state.lock(), id, timestamp)
    }

    fn received_head(
        state: &FlashblocksP2PState,
        id: PayloadId,
        timestamp: u64,
    ) -> Option<(u64, B256)> {
        if state.payload_id != id || state.payload_timestamp != timestamp {
            return None;
        }
        state
            .flashblocks
            .iter()
            .rev()
            .flatten()
            .next()
            .map(|frame| (frame.index, frame.diff.block_hash))
    }

    /// Publish only when the executed predecessor is still the latest accepted wire frame.
    pub fn publish_after_received_prefix(
        &self,
        authorized_payload: AuthorizedPayload<FlashblocksPayloadV1>,
        lease: Option<&super::PublishingLease>,
        previous: Option<B256>,
    ) -> Result<(), FlashblocksP2PError> {
        let timestamp = authorized_payload.authorized.authorization.timestamp;
        let id = authorized_payload.msg().payload_id;
        let index = authorized_payload.msg().index;
        self.publish_guarded(authorized_payload, lease, |state, authorized| {
            if state.payload_timestamp > timestamp
                || (state.payload_timestamp == timestamp && state.payload_id != id)
                || index > MAX_FLASHBLOCK_INDEX as u64
            {
                return Err(FlashblocksP2PError::StaleControlMessage);
            }
            let prefix_matches = match (previous, Self::received_head(state, id, timestamp)) {
                (Some(previous), Some((last, hash))) => {
                    previous == hash && last.checked_add(1) == Some(index)
                }
                (None, None) => index == 0,
                _ => false,
            };
            if !prefix_matches {
                return Err(FlashblocksP2PError::StaleControlMessage);
            }

            let bytes = FlashblocksP2PMsg::Authorized(authorized.authorized.clone()).encode();
            if bytes.len() > MAX_FRAME {
                return Err(FlashblocksP2PError::FrameTooLarge);
            }
            if lease.is_some_and(|lease| tokio::time::Instant::now() >= lease.deadline) {
                return Err(FlashblocksP2PError::Signing(
                    world_chain_signer::Error::Deadline,
                ));
            }
            Ok(Some(bytes))
        })
    }

    fn publish_guarded<E: From<FlashblocksP2PError>>(
        &self,
        authorized_payload: AuthorizedPayload<FlashblocksPayloadV1>,
        scope: Option<&super::PublishingLease>,
        prepare: impl FnOnce(
            &FlashblocksP2PState,
            &AuthorizedPayload<FlashblocksPayloadV1>,
        ) -> Result<Option<BytesMut>, E>,
    ) -> Result<(), E> {
        let mut state = self.state.lock();
        let PublishingStatus::Publishing { authorization } = *state.publishing_status.borrow()
        else {
            return Err(FlashblocksP2PError::NotClearedToPublish.into());
        };

        if state
            .abandoned_through
            .is_some_and(|timestamp| authorization.timestamp <= timestamp)
        {
            return Err(FlashblocksP2PError::NotClearedToPublish.into());
        }
        if authorization != authorized_payload.authorized.authorization {
            return Err(FlashblocksP2PError::ExpiredAuthorization.into());
        }
        if authorized_payload.msg().payload_id != authorization.payload_id {
            return Err(FlashblocksP2PError::ExpiredAuthorization.into());
        }
        if self.is_remote_publisher()
            && (state.payload_timestamp > authorization.timestamp
                || (state.payload_timestamp == authorization.timestamp
                    && state.payload_id != authorization.payload_id))
        {
            return Err(FlashblocksP2PError::StaleControlMessage.into());
        }
        if self.is_remote_publisher() && scope.is_none() {
            return Err(FlashblocksP2PError::MissingPublishingLease.into());
        }
        if scope
            .is_some_and(|lease| lease.scope.is_cancelled() || lease.scope != state.pending_start)
        {
            return Err(FlashblocksP2PError::StaleControlMessage.into());
        }
        if scope.is_some_and(|lease| tokio::time::Instant::now() >= lease.deadline) {
            return Err(FlashblocksP2PError::Signing(world_chain_signer::Error::Deadline).into());
        }
        self.check_local_publication(authorization)?;
        let wire = prepare(&state, &authorized_payload)?;
        self.check_local_publication(authorization)?;
        self.ctx.publish_frame(&mut state, authorized_payload, wire);
        Ok(())
    }

    /// Sends an already serialized protocol message to all currently connected peers.
    pub fn send_serialized_to_all_peers(&self, bytes: BytesMut) {
        self.state.lock().send_to_all_peers(bytes);
    }

    /// Returns the current publishing status of this node.
    ///
    /// The status indicates whether the node is actively publishing flashblocks,
    /// waiting for another publisher to stop, or not publishing at all.
    ///
    /// # Returns
    /// The current `PublishingStatus` enum value
    pub fn publishing_status(&self) -> PublishingStatus {
        self.state.lock().publishing_status.borrow().clone()
    }

    /// Awaits clearance to publish flashblocks.
    ///
    /// # Note
    /// This is never guaranteed to return.
    pub async fn await_clearance(&self) {
        let mut status = self.state.lock().publishing_status.subscribe();

        // Safe to unwrap becuase self holds a sender.
        status
            .wait_for(|status| matches!(status, PublishingStatus::Publishing { .. }))
            .await
            .unwrap();
    }

    /// Returns a stream of ordered flashblocks starting from the beginning of the current payload.
    ///
    /// # Behavior
    /// The stream will continue to yield flashblocks for consecutive payloads.
    pub fn flashblock_stream(&self) -> impl Stream<Item = FlashblocksPayloadV1> + Send + 'static {
        // Seed the stream with already-buffered contiguous flashblocks, then rely on the broadcast
        // channel for future ones so ordering stays strict even if inserts arrive out of order.
        let flashblocks = self
            .state
            .lock()
            .flashblocks
            .clone()
            .into_iter()
            .map_while(|x| x);

        let receiver = self.ctx.flashblock_tx.subscribe();

        let current = stream::iter(flashblocks);
        let future = tokio_stream::StreamExt::map_while(BroadcastStream::new(receiver), |x| x.ok());
        current.chain(future)
    }

    /// Returns a stream of ordered flashblocks starting from the beginning of the current payload.
    ///
    /// # Behavior
    ///
    /// The stream will continue to yield flashblocks for consecutive payloads.
    ///
    /// Items not consumed from the stream by the time the next payload starts will be skipped.
    pub fn live_flashblock_stream(
        &self,
    ) -> impl Stream<Item = FlashblocksPayloadV1> + Send + Unpin + 'static {
        let state = self.state.clone();
        let receiver = self.ctx.flashblock_tx.subscribe();

        Box::pin(stream::unfold(
            (state, receiver, None::<(PayloadId, usize)>),
            |(state, mut receiver, mut cursor)| async move {
                loop {
                    if let Some(flashblock) = {
                        let state = state.lock();
                        Self::next_flashblock_from_state(&state, cursor.as_ref())
                    } {
                        cursor = Some((flashblock.payload_id, flashblock.index as usize + 1));
                        return Some((flashblock, (state, receiver, cursor)));
                    }

                    match receiver.recv().await {
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                target: "flashblocks::p2p",
                                skipped,
                                "flashblock stream lagged; resyncing from protocol state"
                            );
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    }
                }
            },
        ))
    }
}

impl FlashblocksP2PCtx {
    /// Processes and publishes a verified flashblock payload to the P2P network and local stream.
    ///
    /// This method handles the core logic of flashblock processing, including validation,
    /// caching, and broadcasting. It ensures flashblocks are delivered in order while
    /// allowing out-of-order receipt from the network.
    ///
    /// # Arguments
    /// * `state` - Mutable reference to the protocol state for updating flashblock cache
    /// * `authorized_payload` - The authorized flashblock payload to process and publish
    ///
    /// # Behavior
    /// - Validates payload consistency with authorization
    /// - Updates global state for new payloads with newer timestamps
    /// - Caches flashblocks and maintains ordering for sequential delivery
    /// - Forwards flashblocks to peers in the current send set and publishes ordered
    ///   flashblocks to the local stream
    pub fn publish(
        &self,
        state: &mut FlashblocksP2PState,
        authorized_payload: AuthorizedPayload<FlashblocksPayloadV1>,
    ) {
        self.publish_frame(state, authorized_payload, None);
    }

    pub(crate) fn publish_frame(
        &self,
        state: &mut FlashblocksP2PState,
        authorized_payload: AuthorizedPayload<FlashblocksPayloadV1>,
        original_wire: Option<BytesMut>,
    ) {
        let payload = authorized_payload.msg();
        let authorization = authorized_payload.authorized.authorization;

        // Do some basic validation
        if authorization.payload_id != payload.payload_id {
            // Since the builders are trusted, the only reason this should happen is a bug.
            tracing::error!(
                target: "flashblocks::p2p",
                authorization_payload_id = %authorization.payload_id,
                flashblock_payload_id = %payload.payload_id,
                "Authorization payload id does not match flashblocks payload id"
            );
            return;
        }

        // Check if this is a globally new payload
        if authorization.timestamp > state.payload_timestamp {
            state.payload_id = authorization.payload_id;
            state.payload_timestamp = authorization.timestamp;
            state.flashblock_index = 0;
            state.flashblocks.fill(None);
        }

        // Skip flashblocks from old payloads — late-arriving flashblocks from
        // a previous block must not fill slots in the current block's cache.
        if payload.payload_id != state.payload_id {
            return;
        }

        // Resize our array if needed
        if payload.index as usize > MAX_FLASHBLOCK_INDEX {
            tracing::error!(
                target: "flashblocks::p2p",
                index = payload.index,
                max_index = MAX_FLASHBLOCK_INDEX,
                "Received flashblocks payload with index exceeding maximum"
            );
            return;
        }
        let len = state.flashblocks.len();
        state
            .flashblocks
            .resize_with(len.max(payload.index as usize + 1), || None);
        let flashblock_index = payload.index as usize;

        // If we've already seen this index, skip it
        // Otherwise, add it to the list
        if state.flashblocks[flashblock_index].is_none() {
            let bytes = original_wire.unwrap_or_else(|| {
                FlashblocksP2PMsg::Authorized(authorized_payload.authorized.clone()).encode()
            });
            if bytes.len() > MAX_FRAME {
                tracing::error!(target: "flashblocks::p2p", size = bytes.len(), max_size = MAX_FRAME,
                    "FlashblocksP2PMsg too large");
                return;
            }
            // We haven't seen this index yet
            // Add the flashblock to our cache

            state.flashblocks[flashblock_index] = Some(payload.clone());
            tracing::trace!(
                target: "flashblocks::p2p",
                payload_id = %payload.payload_id,
                flashblock_index = payload.index,
                "queueing flashblock",
            );

            let bytes = bytes.freeze();
            let len = bytes.len();
            if let Some(store) = &self.evidence {
                store.capture(payload.into(), alloy_primitives::Bytes::from(bytes.clone()));
            }
            if len > MAX_FRAME / 2 {
                tracing::warn!(
                    target: "flashblocks::p2p",
                    size = bytes.len(),
                    max_size = MAX_FRAME,
                    "FlashblocksP2PMsg almost too large",
                );
            }

            self.metrics.record_flashblock_size_bytes(len);
            self.metrics
                .record_flashblock_gas_used(payload.diff.gas_used);
            self.metrics
                .record_flashblock_tx_count(payload.diff.transactions.len());

            let base_epoch =
                (payload.index == 0 && payload.base.is_some()).then_some(authorization.timestamp);
            state.send_flashblock_to_send_set(
                payload.payload_id,
                payload.index,
                base_epoch,
                &bytes,
            );

            let now = Utc::now()
                .timestamp_nanos_opt()
                .expect("time went backwards");

            // Broadcast any flashblocks in the cache that are in order
            while let Some(Some(flashblock_event)) =
                state.flashblocks.get(state.flashblock_index).cloned()
            {
                if let Some(store) = &self.evidence {
                    store.mark_ordered((&flashblock_event).into());
                }
                if let Some(recorder) = &self.recorder {
                    // Record from the ordered stream so the recorder database mirrors what
                    // downstream flashblocks consumers observe.
                    recorder.record(&flashblock_event);
                }

                // Publish the flashblock
                tracing::debug!(
                    target: "flashblocks::p2p",
                    payload_id = %flashblock_event.payload_id,
                    flashblock_index = %state.flashblock_index,
                    "publishing flashblock"
                );
                self.flashblock_tx.send(flashblock_event).ok();

                // Don't measure the interval at the block boundary
                if state.flashblock_index != 0 {
                    let interval = now - state.flashblock_timestamp;
                    self.metrics
                        .record_flashblock_interval_seconds(interval as f64 / 1_000_000_000.0);
                }

                // Update the index and timestamp
                state.flashblock_timestamp = now;
                state.flashblock_index += 1;
            }
        }
    }
}

impl<N: FlashblocksP2PNetworkHandle> ProtocolHandler for FlashblocksP2PProtocol<N> {
    type ConnectionHandler = Self;

    fn on_incoming(&self, _socket_addr: SocketAddr) -> Option<Self::ConnectionHandler> {
        Some(self.clone())
    }

    fn on_outgoing(
        &self,
        _socket_addr: SocketAddr,
        _peer_id: PeerId,
    ) -> Option<Self::ConnectionHandler> {
        Some(self.clone())
    }
}

impl<N: FlashblocksP2PNetworkHandle> ConnectionHandler for FlashblocksP2PProtocol<N> {
    type Connection = FlashblocksConnection<N>;

    fn protocol(&self) -> Protocol {
        Protocol::new(Self::capability(), 5)
    }

    fn on_unsupported_by_peer(
        self,
        _supported: &SharedCapabilities,
        _direction: Direction,
        _peer_id: PeerId,
    ) -> OnNotSupported {
        OnNotSupported::KeepAlive
    }

    fn into_connection(
        self,
        direction: Direction,
        peer_id: PeerId,
        conn: ProtocolConnection,
    ) -> Self::Connection {
        let capability = Self::capability();

        tracing::trace!(
            target: "flashblocks::p2p",
            %peer_id,
            %direction,
            capability = %capability.name,
            version = %capability.version,
            "new flashblocks connection"
        );

        FlashblocksConnection::new(self, conn, peer_id)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use enr::{Enr, secp256k1::SecretKey};
    use reth_eth_wire::{Capabilities, EthVersion, Status, StatusMessage, UnifiedStatus};
    use reth_network::{
        PeerInfo, PeersInfo,
        types::{PeerKind, Reputation, ReputationChangeKind},
    };
    use reth_network_api::{NetworkError, noop::NoopNetwork};
    use reth_network_peers::NodeRecord;
    use std::{
        collections::VecDeque,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use world_chain_primitives::p2p::Authorized;

    #[derive(Clone, Debug, Default)]
    pub(in crate::protocol) struct MockNetwork {
        noop: NoopNetwork,
        peer_lookup_responses: Arc<Mutex<VecDeque<Option<PeerInfo>>>>,
        lookup_calls: Arc<AtomicUsize>,
        lookup_delay: Duration,
        disconnected_peers: Arc<Mutex<Vec<PeerId>>>,
        pub(in crate::protocol) reputation_changes: Arc<Mutex<Vec<(PeerId, ReputationChangeKind)>>>,
    }

    impl MockNetwork {
        fn with_peer_lookup_responses(peer_lookup_responses: Vec<Option<PeerInfo>>) -> Self {
            Self {
                peer_lookup_responses: Arc::new(Mutex::new(peer_lookup_responses.into())),
                ..Default::default()
            }
        }

        fn lookup_calls(&self) -> usize {
            self.lookup_calls.load(Ordering::SeqCst)
        }

        fn disconnected_peers(&self) -> Vec<PeerId> {
            self.disconnected_peers.lock().clone()
        }
    }

    impl PeersInfo for MockNetwork {
        fn num_connected_peers(&self) -> usize {
            self.noop.num_connected_peers()
        }

        fn local_node_record(&self) -> NodeRecord {
            self.noop.local_node_record()
        }

        fn local_enr(&self) -> Enr<SecretKey> {
            self.noop.local_enr()
        }
    }

    impl Peers for MockNetwork {
        fn add_trusted_peer_id(&self, _peer: PeerId) {}

        fn add_peer_kind(
            &self,
            _peer: PeerId,
            _kind: Option<PeerKind>,
            _tcp_addr: SocketAddr,
            _udp_addr: Option<SocketAddr>,
        ) {
        }

        async fn get_peers_by_kind(&self, _kind: PeerKind) -> Result<Vec<PeerInfo>, NetworkError> {
            Ok(vec![])
        }

        async fn get_all_peers(&self) -> Result<Vec<PeerInfo>, NetworkError> {
            Ok(vec![])
        }

        async fn get_peer_by_id(&self, _peer_id: PeerId) -> Result<Option<PeerInfo>, NetworkError> {
            self.lookup_calls.fetch_add(1, Ordering::SeqCst);
            if !self.lookup_delay.is_zero() {
                tokio::time::sleep(self.lookup_delay).await;
            }
            Ok(self.peer_lookup_responses.lock().pop_front().flatten())
        }

        async fn get_peers_by_id(
            &self,
            _peer_ids: Vec<PeerId>,
        ) -> Result<Vec<PeerInfo>, NetworkError> {
            Ok(vec![])
        }

        fn remove_peer(&self, _peer: PeerId, _kind: PeerKind) {}

        fn disconnect_peer(&self, peer: PeerId) {
            self.disconnected_peers.lock().push(peer);
        }

        fn disconnect_peer_with_reason(
            &self,
            peer: PeerId,
            _reason: reth_eth_wire::DisconnectReason,
        ) {
            self.disconnect_peer(peer);
        }

        fn ban_peer(&self, _peer: PeerId) {}

        fn unban_peer(&self, _peer: PeerId) {}

        fn connect_peer_kind(
            &self,
            _peer: PeerId,
            _kind: PeerKind,
            _tcp_addr: SocketAddr,
            _udp_addr: Option<SocketAddr>,
        ) {
        }

        fn reputation_change(&self, peer_id: PeerId, kind: ReputationChangeKind) {
            self.reputation_changes.lock().push((peer_id, kind));
        }

        async fn reputation_by_id(
            &self,
            _peer_id: PeerId,
        ) -> Result<Option<Reputation>, NetworkError> {
            Ok(None)
        }
    }

    fn test_fanout_args() -> FanoutArgs {
        FanoutArgs::default()
    }

    fn test_ctx(fanout_args: FanoutArgs) -> FlashblocksP2PCtx {
        let authorizer = SigningKey::from_bytes(&[7; 32]);

        FlashblocksP2PCtx {
            evidence: None,
            authorizer_vk: authorizer.verifying_key(),
            fanout_args,
            metrics: FlashblocksP2PMetrics::default(),
            flashblock_tx: broadcast::Sender::new(16),
            recorder: None,
        }
    }

    fn test_peer_state(trusted: bool) -> FlashblocksPeerState {
        let peer_id = PeerId::random();
        let mut state = FlashblocksPeerState::new(peer_id);
        state.set_trusted(peer_id, trusted);
        state
    }

    /// Creates a peer state with a per-peer outbound channel for message assertions.
    fn test_peer_state_with_channel(
        trusted: bool,
    ) -> (FlashblocksPeerState, mpsc::Receiver<OutboundMessage>) {
        let (tx, rx) = mpsc::channel(100);
        let peer_id = PeerId::random();
        let mut state = FlashblocksPeerState::new(peer_id);
        state.set_trusted(peer_id, trusted);
        state.outbound_tx = Some(tx);
        (state, rx)
    }

    /// Receives and decodes a direct control message from a per-peer channel.
    fn recv_direct(rx: &mut mpsc::Receiver<OutboundMessage>) -> FlashblocksP2PMsg {
        let bytes = rx.try_recv().expect("expected a direct message");
        FlashblocksP2PMsg::decode(&mut bytes.as_ref()).expect("valid message")
    }

    fn peer_state(fanout: &FlashblocksP2PState, peer_id: PeerId) -> &FlashblocksPeerState {
        fanout.connection_state(&peer_id).expect("peer exists")
    }

    fn apply_observation(
        fanout: &mut FlashblocksP2PState,
        authorization: &Authorization,
        flashblock: &FlashblocksPayloadV1,
        peer_id: PeerId,
    ) {
        fanout.note_peer_received_flashblock(authorization, flashblock, peer_id);
    }

    fn test_peer_info(peer_id: PeerId, trusted: bool) -> PeerInfo {
        PeerInfo {
            capabilities: Arc::new(Capabilities::new(vec![])),
            remote_id: peer_id,
            client_version: Arc::<str>::from("mock"),
            enode: "enode://mock".to_owned(),
            enr: None,
            remote_addr: SocketAddr::from((IpAddr::V4(Ipv4Addr::LOCALHOST), 30303)),
            local_addr: None,
            direction: Direction::Incoming,
            eth_version: EthVersion::Eth67,
            status: Arc::new(UnifiedStatus::from_message(StatusMessage::Legacy(Status {
                version: EthVersion::Eth67,
                ..Status::default()
            }))),
            session_established: Instant::now(),
            kind: if trusted {
                PeerKind::Trusted
            } else {
                PeerKind::Basic
            },
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn on_peer_connected_resolves_trusted() {
        let authorizer = SigningKey::from_bytes(&[7; 32]);
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 1;
        let handle = FlashblocksHandle::with_fanout_args(
            authorizer.verifying_key(),
            Some(SigningKey::from_bytes(&[8; 32])),
            fanout_args,
        );
        let peer_id = PeerId::random();
        let network =
            MockNetwork::with_peer_lookup_responses(vec![Some(test_peer_info(peer_id, true))]);
        let (outbound_tx, mut outbound_rx) = mpsc::channel(100);

        handle.on_peer_connected(network.clone(), peer_id, outbound_tx);

        // Peer is immediately inserted as untrusted and requested.
        assert_eq!(
            recv_direct(&mut outbound_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );

        // Wait for the background trust lookup to complete.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if handle
                .state
                .lock()
                .connection_state(&peer_id)
                .expect("peer exists")
                .trusted
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting for peer trust to resolve");
            }
        }

        assert_eq!(network.lookup_calls(), 1);
        assert!(network.disconnected_peers().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn on_peer_connected_defaults_to_untrusted_when_peer_not_found() {
        let authorizer = SigningKey::from_bytes(&[7; 32]);
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 1;
        let handle = FlashblocksHandle::with_fanout_args(
            authorizer.verifying_key(),
            Some(SigningKey::from_bytes(&[8; 32])),
            fanout_args,
        );
        let peer_id = PeerId::random();
        let network = MockNetwork::default(); // returns None
        let (outbound_tx, mut outbound_rx) = mpsc::channel(100);

        handle.on_peer_connected(network.clone(), peer_id, outbound_tx);

        // Peer is immediately inserted and requested.
        assert_eq!(
            recv_direct(&mut outbound_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );

        // Wait for the spawned task to complete.
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(network.lookup_calls(), 1);
        assert!(network.disconnected_peers().is_empty());
        assert!(
            !handle
                .state
                .lock()
                .connection_state(&peer_id)
                .expect("peer exists")
                .trusted
        );
    }

    #[tokio::test]
    async fn full_send_set_respects_live_trust_changes_without_reconnecting() {
        let peer = PeerId::random();
        let mut args = test_fanout_args();
        args.max_receive_peers = 0;
        args.max_send_peers = 1;
        let authorizer = SigningKey::from_bytes(&[7; 32]);
        let handle = FlashblocksHandle::with_fanout_args(authorizer.verifying_key(), None, args);
        let mut active = test_peer_state(false);
        active.send_enabled = true;
        handle.state.lock().peers.insert(PeerId::random(), active);

        let network = MockNetwork::with_peer_lookup_responses(vec![
            Some(test_peer_info(peer, false)),
            Some(test_peer_info(peer, true)),
            Some(test_peer_info(peer, false)),
        ]);
        let (tx, mut rx) = mpsc::channel(10);
        let connection = handle.on_peer_connected(network.clone(), peer, tx);
        tokio::time::timeout(Duration::from_secs(1), async {
            while peer_state(&handle.state.lock(), peer)
                .trust_lookup
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        for expected in [
            FlashblocksP2PMsg::AcceptFlashblocks,
            FlashblocksP2PMsg::RejectFlashblocks,
        ] {
            assert!(
                handle
                    .handle_request_message(network.clone(), peer, &connection)
                    .is_ok()
            );
            let message = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                FlashblocksP2PMsg::decode(&mut message.as_ref()).unwrap(),
                expected
            );
            if expected == FlashblocksP2PMsg::AcceptFlashblocks {
                handle.handle_cancel_message(peer).unwrap();
            }
        }
        assert!(!connection.is_cancelled());
        assert!(!peer_state(&handle.state.lock(), peer).trusted);
        assert!(network.disconnected_peers().is_empty());
        assert_eq!(network.lookup_calls(), 3);
    }

    #[tokio::test]
    async fn stalled_trust_lookup_falls_back_before_the_receive_deadline() {
        let peer = PeerId::random();
        let mut args = test_fanout_args();
        args.max_receive_peers = 0;
        args.max_send_peers = 0;
        let authorizer = SigningKey::from_bytes(&[7; 32]);
        let handle = FlashblocksHandle::with_fanout_args(authorizer.verifying_key(), None, args);
        let network = MockNetwork {
            lookup_delay: Duration::from_secs(RECEIVE_REQUEST_TIMEOUT_SECS + 1),
            ..MockNetwork::with_peer_lookup_responses(vec![Some(test_peer_info(peer, true))])
        };
        let (tx, mut rx) = mpsc::channel(10);
        let connection = handle.on_peer_connected(network.clone(), peer, tx);
        assert!(
            handle
                .handle_request_message(network.clone(), peer, &connection)
                .is_ok()
        );
        let message =
            tokio::time::timeout(Duration::from_secs(RECEIVE_REQUEST_TIMEOUT_SECS), rx.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            FlashblocksP2PMsg::decode(&mut message.as_ref()).unwrap(),
            FlashblocksP2PMsg::RejectFlashblocks
        );
        assert!(!connection.is_cancelled());
        assert_eq!(network.lookup_calls(), 1);
        let state = handle.state.lock();
        let peer = peer_state(&state, peer);
        assert!(peer.trust_lookup.is_none() && !peer.send_request_pending && !peer.send_enabled);
    }

    #[tokio::test]
    async fn relay_restart_restores_trusted_feed_at_capacity() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../primitives/testdata/flashblock-evidence-v1.json"
        ))
        .unwrap();
        let evidence: world_chain_primitives::evidence::FlashblockEvidence =
            serde_json::from_value(fixture["evidence"].clone()).unwrap();
        let public_follower = PeerId::random();
        let trusted_follower = PeerId::random();
        let extra_follower = PeerId::random();
        let authorizer = SigningKey::from_bytes(&[7; 32]);
        let mut args = test_fanout_args();
        args.max_receive_peers = 0;
        args.max_send_peers = 1;
        let mut first_connection = None;

        for _ in 0..2 {
            let relay =
                FlashblocksHandle::with_fanout_args(authorizer.verifying_key(), None, args.clone());
            let mut subscriptions = Vec::new();
            for (peer, trusted) in [
                (public_follower, false),
                (trusted_follower, true),
                (extra_follower, false),
            ] {
                let network = MockNetwork {
                    lookup_delay: Duration::from_millis(25),
                    ..MockNetwork::with_peer_lookup_responses(vec![Some(test_peer_info(
                        peer, trusted,
                    ))])
                };
                let (tx, mut rx) = mpsc::channel(10);
                let connection = relay.on_peer_connected(network.clone(), peer, tx);
                if peer == trusted_follower {
                    if let Some(first) = &first_connection {
                        assert!(
                            relay
                                .handle_request_message(network.clone(), peer, first)
                                .is_ok()
                        );
                        assert!(rx.try_recv().is_err());
                    } else {
                        first_connection = Some(connection.clone());
                    }
                }
                relay
                    .handle_request_message(network.clone(), peer, &connection)
                    .unwrap();
                let response = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let expected = if peer == extra_follower {
                    FlashblocksP2PMsg::RejectFlashblocks
                } else {
                    FlashblocksP2PMsg::AcceptFlashblocks
                };
                assert_eq!(
                    FlashblocksP2PMsg::decode(&mut response.as_ref()).unwrap(),
                    expected
                );
                subscriptions.push((peer, connection, rx));
            }

            let mut frame = &evidence.wire[1..];
            let parts = Authorized::parse(&mut frame).unwrap();
            parts.verify(relay.ctx.authorizer_vk).unwrap();
            relay.ctx.publish_frame(
                &mut relay.state.lock(),
                parts.into_authorized().unwrap().into_unchecked(),
                Some(BytesMut::from(evidence.wire.as_ref())),
            );
            for (peer, connection, mut rx) in subscriptions {
                if peer == extra_follower {
                    assert!(rx.try_recv().is_err());
                } else {
                    let frame = rx.try_recv().unwrap();
                    assert_eq!(frame.as_ref(), evidence.wire.as_ref());
                }
                relay.on_peer_disconnected(peer, &connection);
            }
        }
    }

    #[test]
    fn publish_sends_flashblocks_only_to_send_enabled_peers() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();
        let authorizer = SigningKey::from_bytes(&[7; 32]);
        let builder = SigningKey::from_bytes(&[9; 32]);
        let payload_id = PayloadId::new([1; 8]);
        let authorization = Authorization::new(payload_id, 1, &authorizer, builder.verifying_key());
        let flashblock = FlashblocksPayloadV1 {
            payload_id,
            index: 0,
            ..Default::default()
        };
        let authorized_payload =
            AuthorizedPayload::new(&builder, authorization, flashblock.clone());
        let expected = FlashblocksP2PMsg::Authorized(authorized_payload.authorized.clone());

        let source_peer = PeerId::random();
        let send_peer = PeerId::random();
        let non_send_peer = PeerId::random();

        let (mut source_state, mut source_rx) = test_peer_state_with_channel(false);
        source_state.send_enabled = true;
        let (mut send_state, mut send_rx) = test_peer_state_with_channel(false);
        send_state.send_enabled = true;
        let (non_send_state, mut non_send_rx) = test_peer_state_with_channel(false);

        fanout.peers.insert(source_peer, source_state);
        fanout.peers.insert(send_peer, send_state);
        fanout.peers.insert(non_send_peer, non_send_state);
        apply_observation(&mut fanout, &authorization, &flashblock, source_peer);

        ctx.publish(&mut fanout, authorized_payload);

        assert_eq!(recv_direct(&mut send_rx), expected);
        assert!(source_rx.try_recv().is_err());
        assert!(non_send_rx.try_recv().is_err());
    }

    #[test]
    fn received_evidence_preserves_original_signed_metadata_and_forwarding() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../primitives/testdata/flashblock-evidence-v1.json"
        ))
        .expect("public verification vector");
        let evidence: world_chain_primitives::evidence::FlashblockEvidence =
            serde_json::from_value(fixture["evidence"].clone()).expect("evidence");
        let mut ctx = test_ctx(test_fanout_args());
        let store = crate::evidence::FlashblockEvidenceStore::default();
        ctx.evidence = Some(store.clone());
        let mut frame = &evidence.wire[1..];
        let parts = Authorized::parse(&mut frame).expect("wire frame");
        parts
            .verify(ctx.authorizer_vk)
            .expect("original signatures");
        let authorized = parts.into_authorized().expect("signed body");
        assert!(
            authorized.verify(ctx.authorizer_vk).is_err(),
            "normalizing the metadata would corrupt this signature"
        );
        let peer = PeerId::random();
        let (mut connection, mut rx) = test_peer_state_with_channel(false);
        connection.send_enabled = true;
        let mut state = FlashblocksP2PState::default();
        state.peers.insert(peer, connection);
        ctx.publish_frame(
            &mut state,
            authorized.into_unchecked(),
            Some(BytesMut::from(evidence.wire.as_ref())),
        );
        let retained = store.get(evidence.id).expect("ordered capture");
        assert_eq!(retained, evidence.wire);
        assert_eq!(
            rx.try_recv().expect("forwarded frame").as_ref(),
            retained.as_ref()
        );
    }

    #[test]
    fn force_receive_peers_are_requested_first() {
        let force_peer = PeerId::random();
        let regular_peer = PeerId::random();
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 1;
        fanout_args.force_receive_peers = vec![force_peer];
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let (force_state, mut force_rx) = test_peer_state_with_channel(true);
        let regular_state = test_peer_state(false);
        fanout.peers.insert(force_peer, force_state);
        fanout.peers.insert(regular_peer, regular_state);

        fanout.maybe_request_receive_peers(&ctx);

        assert_eq!(
            peer_state(&fanout, force_peer).receive_status,
            ReceiveStatus::Requesting
        );
        assert_eq!(
            peer_state(&fanout, regular_peer).receive_status,
            ReceiveStatus::NotReceiving
        );
        assert_eq!(
            recv_direct(&mut force_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }

    #[test]
    fn trusted_request_bypasses_non_trusted_limit() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_send_peers = 1;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let victim = PeerId::random();
        let trusted_requester = PeerId::random();
        let (mut victim_state, mut victim_rx) = test_peer_state_with_channel(false);
        let (requester_state, mut requester_rx) = test_peer_state_with_channel(true);
        victim_state.send_enabled = true;
        fanout.peers.insert(victim, victim_state);
        fanout.peers.insert(trusted_requester, requester_state);

        let connection = fanout
            .handle_request(&ctx, trusted_requester)
            .unwrap()
            .unwrap();
        assert!(requester_rx.try_recv().is_err());
        fanout.finish_peer_trust_lookup(&ctx, trusted_requester, &connection, true);

        assert!(peer_state(&fanout, victim).send_enabled);
        assert!(peer_state(&fanout, trusted_requester).send_enabled);
        assert!(victim_rx.try_recv().is_err());
        assert_eq!(
            recv_direct(&mut requester_rx),
            FlashblocksP2PMsg::AcceptFlashblocks
        );
    }

    #[test]
    fn full_send_set_admits_only_verified_trusted_peer_after_lookup() {
        let mut args = test_fanout_args();
        args.max_send_peers = 1;
        let ctx = test_ctx(args);
        let mut fanout = FlashblocksP2PState::default();
        let mut active = test_peer_state(false);
        active.send_enabled = true;
        fanout.peers.insert(PeerId::random(), active);

        for (trusted, expected) in [
            (true, FlashblocksP2PMsg::AcceptFlashblocks),
            (false, FlashblocksP2PMsg::RejectFlashblocks),
        ] {
            let peer_id = PeerId::random();
            let (mut peer, mut rx) = test_peer_state_with_channel(false);
            let startup_lookup = peer.restart_trust_lookup();
            fanout.peers.insert(peer_id, peer);

            let lookup = fanout.handle_request(&ctx, peer_id).unwrap().unwrap();
            assert!(startup_lookup.is_cancelled());
            assert!(fanout.handle_request(&ctx, peer_id).is_err());
            assert!(rx.try_recv().is_err());
            fanout.finish_peer_trust_lookup(&ctx, peer_id, &startup_lookup, true);
            fanout.finish_peer_trust_lookup(&ctx, peer_id, &Arc::default(), true);
            assert!(rx.try_recv().is_err());
            fanout.finish_peer_trust_lookup(&ctx, peer_id, &lookup, trusted);
            assert_eq!(recv_direct(&mut rx), expected);
            let state = peer_state(&fanout, peer_id);
            assert_eq!(state.send_enabled, trusted);
            assert!(!state.send_request_pending);
        }
    }

    #[test]
    fn cancelled_trust_lookup_cannot_admit_a_later_request() {
        let mut args = test_fanout_args();
        args.max_send_peers = 0;
        let ctx = test_ctx(args);
        let mut fanout = FlashblocksP2PState::default();
        let peer = PeerId::random();
        let (state, mut rx) = test_peer_state_with_channel(false);
        fanout.peers.insert(peer, state);

        let cancelled = fanout.handle_request(&ctx, peer).unwrap().unwrap();
        fanout.handle_cancel(peer).unwrap();
        assert!(cancelled.is_cancelled());

        let current = fanout.handle_request(&ctx, peer).unwrap().unwrap();
        fanout.finish_peer_trust_lookup(&ctx, peer, &cancelled, true);
        assert!(rx.try_recv().is_err());
        assert!(!peer_state(&fanout, peer).trusted);
        fanout.finish_peer_trust_lookup(&ctx, peer, &current, false);
        assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::RejectFlashblocks);
        assert!(!peer_state(&fanout, peer).send_enabled);
        assert!(!peer_state(&fanout, peer).reset.is_cancelled());
    }

    #[test]
    fn rotation_retries_cancel_after_queue_pressure() {
        let mut args = test_fanout_args();
        args.max_receive_peers = 1;
        let ctx = test_ctx(args);
        let mut fanout = FlashblocksP2PState::default();
        let current = PeerId::random();
        let replacement = PeerId::random();
        let (tx, mut rx) = mpsc::channel(1);
        let mut old = test_peer_state(false);
        old.outbound_tx = Some(tx);
        old.receive_status = ReceiveStatus::Receiving {
            score: Score::new(4),
        };
        assert!(old.try_send_control(FlashblocksP2PMsg::AcceptFlashblocks.encode().freeze()));
        let (new, mut new_rx) = test_peer_state_with_channel(false);
        fanout.peers.insert(current, old);
        fanout.peers.insert(replacement, new);

        fanout.maybe_start_rotation(&ctx);
        assert_eq!(
            peer_state(&fanout, current).receive_status,
            ReceiveStatus::Cancelling
        );
        assert_eq!(
            recv_direct(&mut new_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
        assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::AcceptFlashblocks);
        fanout.expire_stale_receive_requests(&ctx);
        assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::CancelFlashblocks);
        assert_eq!(
            peer_state(&fanout, current).receive_status,
            ReceiveStatus::Draining
        );
        assert!(!peer_state(&fanout, current).reset.is_cancelled());

        let old = fanout.peers.get_mut(&current).unwrap();
        old.receive_control_since -= CONTROL_MSG_WINDOW;
        fanout.expire_stale_receive_requests(&ctx);
        assert!(peer_state(&fanout, current).draining_previous_receive);
        fanout.begin_requesting_peer(current);
        assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::RequestFlashblocks);
        assert!(peer_state(&fanout, current).draining_previous_receive);
        fanout.handle_accept(&ctx, current).unwrap();
        assert!(!peer_state(&fanout, current).draining_previous_receive);
    }

    #[test]
    fn saturated_subscription_response_resets_connection_without_enabling_send() {
        for max_send_peers in [0, 1] {
            let mut args = test_fanout_args();
            args.max_send_peers = max_send_peers;
            let ctx = test_ctx(args);
            let mut fanout = FlashblocksP2PState::default();
            let peer = PeerId::random();
            let (tx, mut rx) = mpsc::channel(1);
            let mut state = test_peer_state(false);
            state.outbound_tx = Some(tx);
            let network = MockNetwork::default();
            let observed = network.clone();
            state.disconnect = Some(PeerDisconnect(Arc::new(move |peer| {
                network.disconnect_peer(peer)
            })));
            assert!(state.try_send_control(FlashblocksP2PMsg::CancelFlashblocks.encode().freeze()));
            fanout.peers.insert(peer, state);

            if let Some(connection) = fanout.handle_request(&ctx, peer).unwrap() {
                fanout.finish_peer_trust_lookup(&ctx, peer, &connection, false);
            }
            assert!(peer_state(&fanout, peer).reset.is_cancelled());
            assert_eq!(observed.disconnected_peers(), vec![peer]);
            assert!(!peer_state(&fanout, peer).send_enabled);
            assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::CancelFlashblocks);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn relay_shares_wire_bytes_and_bounds_only_the_slow_peer() {
        let mut fanout = FlashblocksP2PState::default();
        let a = PeerId::random();
        let b = PeerId::random();
        let (mut slow, mut slow_rx) = test_peer_state_with_channel(false);
        let (mut healthy, mut healthy_rx) = test_peer_state_with_channel(false);
        slow.send_enabled = true;
        healthy.send_enabled = true;
        fanout.peers.insert(a, slow);
        fanout.peers.insert(b, healthy);
        let frame = Bytes::from(vec![0x42; MAX_FRAME]);
        for index in 0..3 {
            fanout.send_flashblock_to_send_set(PayloadId::new([1; 8]), index, None, &frame);
            let received = healthy_rx.try_recv().unwrap();
            assert_eq!(received.as_ref().as_ptr(), frame.as_ptr());
        }
        let first = slow_rx.try_recv().unwrap();
        let second = slow_rx.try_recv().unwrap();
        assert_eq!(first.as_ref().as_ptr(), frame.as_ptr());
        assert_eq!(second.as_ref().as_ptr(), frame.as_ptr());
        assert!(slow_rx.try_recv().is_err());
        drop((first, second));
        fanout.send_flashblock_to_send_set(PayloadId::new([1; 8]), 3, None, &frame);
        assert!(slow_rx.try_recv().is_ok());
    }

    #[test]
    fn rotation_replaces_peer_before_requesting_candidate() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 1;
        fanout_args.score_samples = 4;
        let score_samples = fanout_args.score_samples;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let current_peer = PeerId::random();
        let candidate_peer = PeerId::random();
        let (mut current_state, mut current_rx) = test_peer_state_with_channel(false);
        let (candidate_state, mut candidate_rx) = test_peer_state_with_channel(false);
        let mut score = Score::new(score_samples);
        score.record(42);
        current_state.receive_status = ReceiveStatus::Receiving { score };
        fanout.peers.insert(current_peer, current_state);
        fanout.peers.insert(candidate_peer, candidate_state);

        fanout.maybe_start_rotation(&ctx);

        assert_eq!(
            peer_state(&fanout, current_peer).receive_status,
            ReceiveStatus::Draining
        );
        assert_eq!(
            peer_state(&fanout, candidate_peer).receive_status,
            ReceiveStatus::Requesting
        );

        assert_eq!(
            recv_direct(&mut current_rx),
            FlashblocksP2PMsg::CancelFlashblocks
        );
        assert_eq!(
            recv_direct(&mut candidate_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );

        assert!(fanout.handle_accept(&ctx, candidate_peer).is_ok());

        assert!(matches!(
            peer_state(&fanout, candidate_peer).receive_status,
            ReceiveStatus::Receiving { .. }
        ));
    }

    #[test]
    fn rotation_evicts_highest_latency_peer() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 2;
        fanout_args.score_samples = 4;
        let score_samples = fanout_args.score_samples;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let fast_peer = PeerId::random();
        let slow_peer = PeerId::random();
        let candidate_peer = PeerId::random();

        let (mut fast_state, mut fast_rx) = test_peer_state_with_channel(false);
        let (mut slow_state, mut slow_rx) = test_peer_state_with_channel(false);
        let (candidate_state, mut candidate_rx) = test_peer_state_with_channel(false);

        let mut fast_score = Score::new(score_samples);
        fast_score.record(10);
        fast_state.receive_status = ReceiveStatus::Receiving { score: fast_score };

        let mut slow_score = Score::new(score_samples);
        slow_score.record(100);
        slow_state.receive_status = ReceiveStatus::Receiving { score: slow_score };

        fanout.peers.insert(fast_peer, fast_state);
        fanout.peers.insert(slow_peer, slow_state);
        fanout.peers.insert(candidate_peer, candidate_state);

        fanout.maybe_start_rotation(&ctx);

        assert!(matches!(
            peer_state(&fanout, fast_peer).receive_status,
            ReceiveStatus::Receiving { .. }
        ));
        assert_eq!(
            peer_state(&fanout, slow_peer).receive_status,
            ReceiveStatus::Draining
        );
        assert_eq!(
            peer_state(&fanout, candidate_peer).receive_status,
            ReceiveStatus::Requesting
        );

        assert!(fast_rx.try_recv().is_err());
        assert_eq!(
            recv_direct(&mut slow_rx),
            FlashblocksP2PMsg::CancelFlashblocks
        );
        assert_eq!(
            recv_direct(&mut candidate_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }

    #[test]
    fn multiple_pending_requests_clear_independently() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 2;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let first_peer = PeerId::random();
        let second_peer = PeerId::random();
        let (first_state, mut first_rx) = test_peer_state_with_channel(false);
        let (second_state, mut second_rx) = test_peer_state_with_channel(false);
        fanout.peers.insert(first_peer, first_state);
        fanout.peers.insert(second_peer, second_state);

        fanout.maybe_request_receive_peers(&ctx);

        assert_eq!(
            peer_state(&fanout, first_peer).receive_status,
            ReceiveStatus::Requesting
        );
        assert_eq!(
            peer_state(&fanout, second_peer).receive_status,
            ReceiveStatus::Requesting
        );

        assert_eq!(
            recv_direct(&mut first_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
        assert_eq!(
            recv_direct(&mut second_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );

        assert!(fanout.handle_accept(&ctx, first_peer).is_ok());
        assert!(fanout.handle_accept(&ctx, second_peer).is_ok());

        assert!(matches!(
            peer_state(&fanout, first_peer).receive_status,
            ReceiveStatus::Receiving { .. }
        ));
        assert!(matches!(
            peer_state(&fanout, second_peer).receive_status,
            ReceiveStatus::Receiving { .. }
        ));
    }

    #[test]
    fn rejected_peer_is_not_immediately_retried() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 1;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let (candidate_state, mut peer_rx) = test_peer_state_with_channel(false);
        fanout.peers.insert(peer, candidate_state);

        fanout.maybe_request_receive_peers(&ctx);
        assert_eq!(
            recv_direct(&mut peer_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );

        assert!(fanout.handle_reject(&ctx, peer).is_ok());

        assert_eq!(
            peer_state(&fanout, peer).receive_status,
            ReceiveStatus::NotReceiving
        );
        assert!(peer_rx.try_recv().is_err());

        fanout.maybe_request_receive_peers(&ctx);
        assert!(peer_rx.try_recv().is_err());

        fanout
            .connection_state_mut(&peer)
            .expect("peer exists")
            .receive_status_timestamp =
            Utc::now().timestamp() as u64 - FlashblocksP2PState::receive_retry_cooldown_secs(&ctx);

        fanout.maybe_request_receive_peers(&ctx);
        assert_eq!(
            recv_direct(&mut peer_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }

    #[test]
    fn timed_out_request_releases_slot_and_cancels_late_accept() {
        let stale_peer = PeerId::random();
        let replacement_peer = PeerId::random();
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 1;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        // Manually put stale_peer in Requesting state (simulating a prior request).
        let (mut stale_state, mut stale_rx) = test_peer_state_with_channel(false);
        stale_state.receive_status = ReceiveStatus::Requesting;
        stale_state.receive_control_since -= Duration::from_secs(RECEIVE_REQUEST_TIMEOUT_SECS);
        let (replacement_state, mut replacement_rx) = test_peer_state_with_channel(false);
        fanout.peers.insert(stale_peer, stale_state);
        fanout.peers.insert(replacement_peer, replacement_state);

        fanout.expire_stale_receive_requests(&ctx);

        assert_eq!(
            peer_state(&fanout, stale_peer).receive_status,
            ReceiveStatus::TimedOut
        );
        assert_eq!(
            peer_state(&fanout, replacement_peer).receive_status,
            ReceiveStatus::Requesting
        );
        assert_eq!(
            recv_direct(&mut replacement_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
        assert!(stale_rx.try_recv().is_err());
        assert!(fanout.handle_accept(&ctx, stale_peer).is_ok());
        assert_eq!(
            recv_direct(&mut stale_rx),
            FlashblocksP2PMsg::CancelFlashblocks
        );
        assert_eq!(
            peer_state(&fanout, stale_peer).receive_status,
            ReceiveStatus::Draining
        );
        assert!(fanout.handle_accept(&ctx, stale_peer).is_err());
        assert!(fanout.handle_accept(&ctx, replacement_peer).is_ok());
        assert_eq!(fanout.num_receive_peers(), 1);
    }

    #[test]
    fn timed_out_response_does_not_retry_until_resolved() {
        let peer = PeerId::random();
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();
        let (mut state, mut rx) = test_peer_state_with_channel(false);
        state.receive_status = ReceiveStatus::TimedOut;
        fanout.peers.insert(peer, state);

        fanout.maybe_request_receive_peers(&ctx);
        assert!(rx.try_recv().is_err());

        assert!(fanout.handle_reject(&ctx, peer).is_ok());
        assert_eq!(
            peer_state(&fanout, peer).receive_status,
            ReceiveStatus::NotReceiving
        );
        assert!(fanout.handle_reject(&ctx, peer).is_err());
    }

    #[test]
    fn unanswered_request_resets_the_session_before_retrying_the_peer() {
        let peer = PeerId::random();
        let mut args = test_fanout_args();
        args.max_receive_peers = 1;
        args.force_receive_peers.push(peer);
        let ctx = test_ctx(args);
        let mut fanout = FlashblocksP2PState::default();
        let (mut original, mut original_rx) = test_peer_state_with_channel(false);
        let network = MockNetwork::default();
        let disconnect = network.clone();
        original.disconnect = Some(PeerDisconnect(Arc::new(move |id| {
            disconnect.disconnect_peer(id)
        })));
        fanout.peers.insert(peer, original);

        fanout.maybe_request_receive_peers(&ctx);
        assert_eq!(
            recv_direct(&mut original_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
        fanout.peers.get_mut(&peer).unwrap().receive_control_since -=
            Duration::from_secs(RECEIVE_REQUEST_TIMEOUT_SECS);
        fanout.expire_stale_receive_requests(&ctx);
        assert_eq!(
            peer_state(&fanout, peer).receive_status,
            ReceiveStatus::TimedOut
        );
        assert!(original_rx.try_recv().is_err());
        assert!(network.disconnected_peers().is_empty());

        fanout.peers.get_mut(&peer).unwrap().receive_control_since -=
            Duration::from_secs(FlashblocksP2PState::receive_retry_cooldown_secs(&ctx));
        fanout.expire_stale_receive_requests(&ctx);
        fanout.expire_stale_receive_requests(&ctx);
        assert!(peer_state(&fanout, peer).reset.is_cancelled());
        assert_eq!(network.disconnected_peers(), vec![peer]);
        assert!(original_rx.try_recv().is_err());

        let (replacement, mut replacement_rx) = test_peer_state_with_channel(false);
        fanout.peers.insert(peer, replacement);
        fanout.maybe_request_receive_peers(&ctx);
        assert_eq!(
            recv_direct(&mut replacement_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }

    #[test]
    fn late_accept_retries_cancel_when_outbound_queue_is_full() {
        let peer = PeerId::random();
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(OutboundMessage::control(
            FlashblocksP2PMsg::RequestFlashblocks.encode().freeze(),
        ))
        .expect("queue request");
        let mut state = test_peer_state(false);
        state.outbound_tx = Some(tx);
        state.receive_status = ReceiveStatus::TimedOut;
        fanout.peers.insert(peer, state);

        assert!(fanout.handle_accept(&ctx, peer).is_ok());
        assert_eq!(
            peer_state(&fanout, peer).receive_status,
            ReceiveStatus::Cancelling
        );
        assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::RequestFlashblocks);
        fanout.expire_stale_receive_requests(&ctx);
        assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::CancelFlashblocks);
        assert_eq!(
            peer_state(&fanout, peer).receive_status,
            ReceiveStatus::Draining
        );
    }

    #[test]
    fn rotation_prefers_an_incomplete_feed_over_a_slower_complete_feed() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();
        let incomplete = PeerId::random();
        let complete = PeerId::random();
        for (peer, latency) in [(incomplete, 1), (complete, 100)] {
            let mut state = test_peer_state(false);
            let mut score = Score::new(4);
            score.record(latency);
            state.set_receive_control(ReceiveStatus::Receiving { score }, 0);
            state.note_receive_epoch(PayloadId::new([1; 8]), 10, false);
            fanout.peers.insert(peer, state);
        }

        fanout.peers.get_mut(&complete).unwrap().note_receive_epoch(
            PayloadId::new([1; 8]),
            10,
            true,
        );
        for state in fanout.peers.values_mut() {
            state.note_receive_epoch(PayloadId::new([1; 8]), 12, false);
        }
        assert_eq!(fanout.worst_receive_peer(&ctx), Some(incomplete));
        fanout
            .peers
            .get_mut(&incomplete)
            .unwrap()
            .note_receive_epoch(PayloadId::new([1; 8]), 10, true);
        assert_eq!(fanout.worst_receive_peer(&ctx), Some(complete));
    }

    #[test]
    fn bidirectional_feed_is_credited_for_a_base_we_forwarded() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();
        let receiving = PeerId::random();
        let bidirectional = PeerId::random();
        let (mut both, mut outbound) = test_peer_state_with_channel(false);
        both.send_enabled = true;
        for (peer, mut state, latency) in [
            (receiving, test_peer_state(false), 1),
            (bidirectional, both, 100),
        ] {
            let mut score = Score::new(4);
            score.record(latency);
            state.set_receive_control(ReceiveStatus::Receiving { score }, 0);
            state.note_receive_epoch(PayloadId::new([1; 8]), 10, false);
            fanout.peers.insert(peer, state);
        }

        let frame = Bytes::from_static(&[0x42]);
        fanout.send_flashblock_to_send_set(PayloadId::new([1; 8]), 0, Some(10), &frame);
        assert_eq!(outbound.try_recv().unwrap().as_ref(), frame.as_ref());
        for state in fanout.peers.values_mut() {
            state.note_receive_epoch(PayloadId::new([1; 8]), 12, false);
        }
        assert_eq!(fanout.worst_receive_peer(&ctx), Some(receiving));
    }

    #[test]
    fn locally_forwarded_base_has_credit_without_an_observation() {
        let mut fanout = FlashblocksP2PState::default();
        let peer = PeerId::random();
        let (mut state, mut outbound) = test_peer_state_with_channel(false);
        state.send_enabled = true;
        fanout.peers.insert(peer, state);

        let id = PayloadId::new([1; 8]);
        fanout.send_flashblock_to_send_set(id, 0, Some(12), &Bytes::from_static(&[0x42]));
        assert!(outbound.try_recv().is_ok());
        assert!(fanout.observed_payloads.is_empty());

        let state = fanout.peers.get_mut(&peer).unwrap();
        let receiving = ReceiveStatus::Receiving {
            score: Score::new(4),
        };
        state.set_receive_control(receiving.clone(), 0);
        state.note_receive_epoch(id, 12, false);
        state.note_receive_epoch(id, 14, false);
        assert_eq!(state.missing_base_epoch, None);

        state.set_receive_control(receiving, 0);
        let different_payload = PayloadId::new([2; 8]);
        state.note_receive_epoch(different_payload, 12, false);
        state.note_receive_epoch(id, 14, false);
        assert_eq!(state.missing_base_epoch, Some((12, different_payload)));
    }

    #[test]
    fn forwarding_a_newer_base_does_not_finish_the_peers_current_epoch() {
        let mut fanout = FlashblocksP2PState::default();
        let peer = PeerId::random();
        let (mut state, mut outbound) = test_peer_state_with_channel(false);
        state.send_enabled = true;
        state.set_receive_control(
            ReceiveStatus::Receiving {
                score: Score::new(4),
            },
            0,
        );
        state.note_receive_epoch(PayloadId::new([1; 8]), 10, false);
        fanout.peers.insert(peer, state);

        let id = PayloadId::new([1; 8]);
        fanout.observed_payloads.push_back(ObservedPayload {
            payload_id: id,
            timestamp: 12,
            flashblock_index: 0,
            received_peers: HashSet::new(),
            send_peers: HashSet::new(),
        });
        fanout.send_flashblock_to_send_set(id, 0, Some(12), &Bytes::from_static(&[0x42]));
        assert!(outbound.try_recv().is_ok());
        assert!(fanout.observed_payloads[0].send_peers.contains(&peer));
        fanout.observed_payloads.pop_front().unwrap();
        assert_eq!(peer_state(&fanout, peer).missing_base_epoch, None);

        let state = fanout.peers.get_mut(&peer).unwrap();
        state.note_receive_epoch(id, 10, true);
        state.note_receive_epoch(id, 12, false);
        state.note_receive_epoch(id, 14, false);
        assert_eq!(state.missing_base_epoch, None);
    }

    #[test]
    fn renewed_receive_subscription_drops_completeness_from_the_previous_one() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();
        let peer = PeerId::random();
        let mut state = test_peer_state(false);
        state.set_receive_control(
            ReceiveStatus::Receiving {
                score: Score::new(4),
            },
            0,
        );
        state.note_receive_epoch(PayloadId::new([1; 8]), 10, false);
        state.note_receive_epoch(PayloadId::new([1; 8]), 12, false);
        assert_eq!(state.missing_base_epoch, Some((10, PayloadId::new([1; 8]))));
        state.set_receive_control(ReceiveStatus::Requesting, 15);
        fanout.peers.insert(peer, state);

        assert!(fanout.handle_accept(&ctx, peer).is_ok());
        let state = fanout.peers.get_mut(&peer).unwrap();
        assert_eq!(state.missing_base_epoch, None);
        state.note_receive_epoch(PayloadId::new([1; 8]), 18, true);
        assert_eq!(state.missing_base_epoch, None);
    }

    #[test]
    fn silent_receive_peer_can_be_rotated_out_without_samples() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 1;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let silent_peer = PeerId::random();
        let replacement_peer = PeerId::random();

        let (mut silent_state, mut silent_rx) = test_peer_state_with_channel(false);
        let (replacement_state, mut replacement_rx) = test_peer_state_with_channel(true);

        silent_state.receive_status = ReceiveStatus::Receiving {
            score: Score::new(4),
        };

        fanout.peers.insert(silent_peer, silent_state);
        fanout.peers.insert(replacement_peer, replacement_state);

        fanout.maybe_start_rotation(&ctx);

        assert_eq!(
            peer_state(&fanout, silent_peer).receive_status,
            ReceiveStatus::Draining
        );
        assert_eq!(
            peer_state(&fanout, replacement_peer).receive_status,
            ReceiveStatus::Requesting
        );

        assert_eq!(
            recv_direct(&mut silent_rx),
            FlashblocksP2PMsg::CancelFlashblocks
        );
        assert_eq!(
            recv_direct(&mut replacement_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }

    #[test]
    fn peer_score_penalizes_missed_flashblocks() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 2;
        fanout_args.score_samples = 4;
        let score_samples = fanout_args.score_samples;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let steady_peer = PeerId::random();
        let lagging_peer = PeerId::random();
        let mut steady_state = test_peer_state(false);
        let mut lagging_state = test_peer_state(false);
        let authorizer = SigningKey::from_bytes(&[7; 32]);
        let builder = SigningKey::from_bytes(&[9; 32]);

        let mut steady_score = Score::new(score_samples);
        steady_score.record(10);
        steady_state.receive_status = ReceiveStatus::Receiving {
            score: steady_score,
        };
        let mut lagging_score = Score::new(score_samples);
        lagging_score.record(100);
        lagging_state.receive_status = ReceiveStatus::Receiving {
            score: lagging_score,
        };

        fanout.peers.insert(steady_peer, steady_state);
        fanout.peers.insert(lagging_peer, lagging_state);

        // Use timestamps starting well after receive_status_timestamp (0) so the grace
        // check `receive_status_timestamp + 2 <= evicted.timestamp` is satisfied.
        let ts_offset = 10_u64;
        for index in 0..=RECEIVE_FLASHBLOCK_GRACE_WINDOW {
            let authorization = Authorization::new(
                PayloadId::default(),
                ts_offset + index as u64,
                &authorizer,
                builder.verifying_key(),
            );
            let flashblock = FlashblocksPayloadV1 {
                payload_id: PayloadId::default(),
                index: index as u64,
                ..Default::default()
            };
            apply_observation(&mut fanout, &authorization, &flashblock, steady_peer);
        }

        assert_eq!(fanout.worst_receive_peer(&ctx), Some(lagging_peer));
        let ReceiveStatus::Receiving {
            score: steady_score,
        } = &peer_state(&fanout, steady_peer).receive_status
        else {
            panic!("expected Receiving");
        };
        assert_eq!(steady_score.value(), Some(10));
        let ReceiveStatus::Receiving {
            score: lagging_score,
        } = &peer_state(&fanout, lagging_peer).receive_status
        else {
            panic!("expected Receiving");
        };
        assert_eq!(
            lagging_score.value(),
            Some((100 * (score_samples - 1) + MISSED_FLASHBLOCK_PENALTY_NS) / score_samples)
        );
    }

    #[test]
    fn pending_candidate_is_rotated_out_after_missing_blocks() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 2;
        fanout_args.score_samples = 4;
        let score_samples = fanout_args.score_samples;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let steady_peer = PeerId::random();
        let rotating_peer = PeerId::random();
        let candidate_peer = PeerId::random();
        let replacement_peer = PeerId::random();

        let mut steady_state = test_peer_state(false);
        let mut rotating_state = test_peer_state(false);
        let (candidate_state, mut candidate_rx) = test_peer_state_with_channel(true);
        let (replacement_state, mut replacement_rx) = test_peer_state_with_channel(true);

        let mut steady_score = Score::new(score_samples);
        steady_score.record(10);
        steady_state.receive_status = ReceiveStatus::Receiving {
            score: steady_score,
        };
        let mut rotating_score = Score::new(score_samples);
        rotating_score.record(100);
        rotating_state.receive_status = ReceiveStatus::Receiving {
            score: rotating_score,
        };

        fanout.peers.insert(steady_peer, steady_state);
        fanout.peers.insert(rotating_peer, rotating_state);
        fanout.peers.insert(candidate_peer, candidate_state);

        fanout.maybe_start_rotation(&ctx);

        // Accept the candidate so it transitions to Receiving.
        assert_eq!(
            recv_direct(&mut candidate_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
        assert!(fanout.handle_accept(&ctx, candidate_peer).is_ok());

        let authorizer = SigningKey::from_bytes(&[7; 32]);
        let builder = SigningKey::from_bytes(&[9; 32]);
        // Use timestamps well after the candidate's receive_status_timestamp so the
        // grace check `receive_status_timestamp + 2 <= evicted.timestamp` is satisfied.
        let ts_base = Utc::now().timestamp() as u64 + 10;
        for index in 0..=RECEIVE_FLASHBLOCK_GRACE_WINDOW {
            let authorization = Authorization::new(
                PayloadId::default(),
                ts_base + index as u64,
                &authorizer,
                builder.verifying_key(),
            );
            let flashblock = FlashblocksPayloadV1 {
                payload_id: PayloadId::default(),
                index: index as u64,
                ..Default::default()
            };
            apply_observation(&mut fanout, &authorization, &flashblock, steady_peer);
        }

        assert_eq!(fanout.worst_receive_peer(&ctx), Some(candidate_peer));

        fanout.peers.insert(replacement_peer, replacement_state);
        fanout.maybe_start_rotation(&ctx);

        assert_eq!(
            peer_state(&fanout, candidate_peer).receive_status,
            ReceiveStatus::Draining
        );
        assert_eq!(
            peer_state(&fanout, replacement_peer).receive_status,
            ReceiveStatus::Requesting
        );
        assert_eq!(
            recv_direct(&mut candidate_rx),
            FlashblocksP2PMsg::CancelFlashblocks
        );
        assert_eq!(
            recv_direct(&mut replacement_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }

    #[test]
    fn unsolicited_accept_is_penalized() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let state = test_peer_state(false);
        fanout.peers.insert(peer, state);

        // Accept without a prior request should be penalized.
        assert!(fanout.handle_accept(&ctx, peer).is_err());
    }

    #[test]
    fn unsolicited_reject_is_penalized() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let state = test_peer_state(false);
        fanout.peers.insert(peer, state);

        // Reject without a prior request should be penalized.
        assert!(fanout.handle_reject(&ctx, peer).is_err());
    }

    #[test]
    fn cancel_without_relationship_is_penalized() {
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let state = test_peer_state(false);
        fanout.peers.insert(peer, state);

        // Cancel with no send/receive relationship should be penalized.
        assert!(fanout.handle_cancel(peer).is_err());
    }

    #[test]
    fn cancel_only_clears_send_direction() {
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let mut state = test_peer_state(false);
        state.send_enabled = true;
        state.receive_status = ReceiveStatus::Receiving {
            score: Score::new(4),
        };
        fanout.peers.insert(peer, state);

        assert!(fanout.handle_cancel(peer).is_ok());
        assert!(!peer_state(&fanout, peer).send_enabled);
        assert!(matches!(
            peer_state(&fanout, peer).receive_status,
            ReceiveStatus::Receiving { .. }
        ));
    }

    #[test]
    fn cancel_from_sender_is_penalized() {
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let mut state = test_peer_state(false);
        state.receive_status = ReceiveStatus::Receiving {
            score: Score::new(4),
        };
        fanout.peers.insert(peer, state);

        assert!(fanout.handle_cancel(peer).is_err());
    }

    #[test]
    fn duplicate_request_when_already_sending_is_penalized() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let mut state = test_peer_state(false);
        state.send_enabled = true;
        fanout.peers.insert(peer, state);

        assert!(fanout.handle_request(&ctx, peer).is_err());
    }

    #[test]
    fn receive_retry_cooldown_does_not_penalize_inbound_request() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let (mut state, mut rx) = test_peer_state_with_channel(false);
        state.receive_status_timestamp = Utc::now().timestamp() as u64;
        fanout.peers.insert(peer, state);

        assert!(fanout.handle_request(&ctx, peer).is_ok());
        assert!(peer_state(&fanout, peer).send_enabled);
        assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::AcceptFlashblocks);
    }

    #[test]
    fn repeated_rejected_requests_are_rate_limited() {
        let mut fanout_args = test_fanout_args();
        fanout_args.max_send_peers = 0;
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let (state, mut rx) = test_peer_state_with_channel(false);
        fanout.peers.insert(peer, state);

        for _ in 0..MAX_CONTROL_MSGS_PER_WINDOW {
            let connection = fanout.handle_request(&ctx, peer).unwrap().unwrap();
            fanout.finish_peer_trust_lookup(&ctx, peer, &connection, false);
            assert_eq!(recv_direct(&mut rx), FlashblocksP2PMsg::RejectFlashblocks);
        }
        assert!(fanout.handle_request(&ctx, peer).is_err());
    }

    #[test]
    fn pinned_receive_peer_observes_cooldown_after_rejection() {
        let pinned = PeerId::random();
        let fallback = PeerId::random();
        let mut args = test_fanout_args();
        args.rotation_interval = 1;
        args.max_receive_peers = 2;
        args.force_receive_peers = vec![pinned];
        let ctx = test_ctx(args);
        let (pinned_state, mut pinned_rx) = test_peer_state_with_channel(false);
        let (fallback_state, mut fallback_rx) = test_peer_state_with_channel(false);
        let mut fanout = FlashblocksP2PState::default();
        fanout.peers.insert(pinned, pinned_state);
        fanout.peers.insert(fallback, fallback_state);

        fanout.maybe_request_receive_peers(&ctx);
        assert_eq!(
            recv_direct(&mut pinned_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
        assert_eq!(
            recv_direct(&mut fallback_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
        assert!(fanout.handle_reject(&ctx, pinned).is_ok());
        assert!(
            pinned_rx.try_recv().is_err(),
            "reject must not cause an immediate retry"
        );

        let pinned_state = fanout.connection_state_mut(&pinned).expect("pinned peer");
        pinned_state.receive_status_timestamp -= 2;
        fanout.maybe_request_receive_peers(&ctx);
        assert!(
            pinned_rx.try_recv().is_err(),
            "short rotation must not shorten retry backoff"
        );

        let pinned_state = fanout.connection_state_mut(&pinned).expect("pinned peer");
        pinned_state.receive_status_timestamp -= CONTROL_MSG_WINDOW.as_secs();
        fanout.maybe_request_receive_peers(&ctx);
        assert_eq!(
            recv_direct(&mut pinned_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }

    #[test]
    fn control_message_rate_limit_triggers_penalty() {
        let ctx = test_ctx(test_fanout_args());
        let mut fanout = FlashblocksP2PState::default();

        let peer = PeerId::random();
        let mut state = test_peer_state(false);
        state.send_enabled = true;
        fanout.peers.insert(peer, state);

        // Spam requests to exceed the rate limit.
        for _ in 0..MAX_CONTROL_MSGS_PER_WINDOW {
            // These return Err because send_enabled is already set (duplicate request),
            // but the rate limit hasn't been hit yet.
            assert!(fanout.handle_request(&ctx, peer).is_err());
        }
        // The next one should hit the rate limit.
        assert!(fanout.handle_request(&ctx, peer).is_err());
    }

    #[test]
    fn force_receive_peers_not_evicted_by_rotation() {
        let force_peer = PeerId::random();
        let regular_peer = PeerId::random();
        let candidate_peer = PeerId::random();
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 2;
        fanout_args.score_samples = 4;
        fanout_args.force_receive_peers = vec![force_peer];
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        // Give force_peer a worse score than regular_peer
        let mut force_score = Score::new(4);
        force_score.record(1000);
        let mut force_state = test_peer_state(false);
        force_state.receive_status = ReceiveStatus::Receiving { score: force_score };

        let mut regular_score = Score::new(4);
        regular_score.record(10);
        let mut regular_state = test_peer_state(false);
        regular_state.receive_status = ReceiveStatus::Receiving {
            score: regular_score,
        };

        let (candidate_state, mut candidate_rx) = test_peer_state_with_channel(false);

        fanout.peers.insert(force_peer, force_state);
        fanout.peers.insert(regular_peer, regular_state);
        fanout.peers.insert(candidate_peer, candidate_state);

        fanout.maybe_start_rotation(&ctx);

        // Force peer should NOT be evicted despite having the worst score.
        // Regular peer should be evicted instead.
        assert!(matches!(
            peer_state(&fanout, force_peer).receive_status,
            ReceiveStatus::Receiving { .. }
        ));
        assert_eq!(
            peer_state(&fanout, regular_peer).receive_status,
            ReceiveStatus::Cancelling
        );
        assert_eq!(
            peer_state(&fanout, candidate_peer).receive_status,
            ReceiveStatus::Requesting
        );
        assert_eq!(
            recv_direct(&mut candidate_rx),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }

    #[test]
    fn force_receive_peers_requested_beyond_max_receive_peers() {
        let force_peer_1 = PeerId::random();
        let force_peer_2 = PeerId::random();
        let mut fanout_args = test_fanout_args();
        fanout_args.max_receive_peers = 1;
        fanout_args.force_receive_peers = vec![force_peer_1, force_peer_2];
        let ctx = test_ctx(fanout_args);
        let mut fanout = FlashblocksP2PState::default();

        let (state_1, mut rx_1) = test_peer_state_with_channel(false);
        let (state_2, mut rx_2) = test_peer_state_with_channel(false);
        fanout.peers.insert(force_peer_1, state_1);
        fanout.peers.insert(force_peer_2, state_2);

        fanout.maybe_request_receive_peers(&ctx);

        // Both force peers should be requested even though max_receive_peers is 1
        assert_eq!(
            peer_state(&fanout, force_peer_1).receive_status,
            ReceiveStatus::Requesting
        );
        assert_eq!(
            peer_state(&fanout, force_peer_2).receive_status,
            ReceiveStatus::Requesting
        );
        assert_eq!(
            recv_direct(&mut rx_1),
            FlashblocksP2PMsg::RequestFlashblocks
        );
        assert_eq!(
            recv_direct(&mut rx_2),
            FlashblocksP2PMsg::RequestFlashblocks
        );
    }
}
