use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Cursor,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use alloy_provider::RootProvider;
use eyre::eyre::{Result, WrapErr, ensure, eyre};
use op_alloy_network::Optimism;
use openraft::{BasicNode, LogId, Raft, raft::ClientWriteResponse};
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::{
    net::TcpListener,
    sync::{Mutex, watch},
    time::{Instant, MissedTickBehavior, interval, timeout},
};
use tokio_util::sync::CancellationToken;

mod admission;
mod kona;
mod network;
mod recovery;
mod store;
#[cfg(test)]
pub(crate) mod tests;

pub(super) use network::Config;

use self::{
    admission::{Admission, Proposal},
    network::Network,
    recovery::{RecoveredFence, RecoveryCheckpoint, RecoveryProof, ResetProof, UnsafeReset},
    store::Store,
};

const MAX_PAYLOAD_BYTES: usize = 24 * 1024 * 1024;
const MAX_PAYLOAD_HISTORY_BYTES: usize = 48 * 1024 * 1024;
const MAX_PAYLOAD_HISTORY: usize = 64;
const MAX_BATCH_CHECKPOINT_BYTES: usize = 48 * 1024 * 1024;
const QUORUM_POLL: Duration = Duration::from_millis(150);
const LEASE_WINDOW: Duration = Duration::from_millis(900);
const TAKEOVER_DRAIN: Duration = Duration::from_millis(1000);
const QUORUM_DEADLINE: Duration = Duration::from_millis(650);
const COMMIT_DEADLINE: Duration = Duration::from_secs(3);
const RECOVERY_POLL: Duration = Duration::from_secs(1);
const ELECTION_TIMEOUT_MAX_MS: u64 = 1050;
// OpenRaft can wait for a leader lease, an election timeout, and two extra intervals for a stale log.
const RECOVERY_HANDOFF: Duration =
    Duration::from_millis(4 * ELECTION_TIMEOUT_MAX_MS).saturating_add(QUORUM_POLL);

openraft::declare_raft_types!(
    pub(super) Types:
        D = Command,
        R = Applied,
        Node = BasicNode,
);

pub(super) type Position = LogId<u64>;

#[derive(Clone)]
pub(super) struct Quorum {
    id: u64,
    raft: Raft<Types>,
    store: Store,
    lease: watch::Receiver<Option<Lease>>,
    network: Network,
    admission: Option<Admission>,
    membership_change: Arc<Mutex<()>>,
    execution: watch::Sender<ExecutionState>,
    execution_provider: Arc<OnceLock<RootProvider<Optimism>>>,
}

pub(super) struct Runtime {
    network: Network,
    listener: TcpListener,
    lease: watch::Sender<Option<Lease>>,
    quorum: Quorum,
}

#[derive(Debug, Clone, Copy)]
struct Lease {
    fence: Position,
    deadline: Instant,
    leadership: EligibleLeadership,
}

#[derive(Clone, Copy)]
struct PendingFence {
    position: Position,
    available_at: Instant,
    leadership: EligibleLeadership,
    recovery: Option<RecoveredFence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EligibleLeadership {
    term: u64,
    execution_generation: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ExecutionState {
    generation: u64,
    reported_head: Option<B256>,
    verified_head: Option<B256>,
    recovery_eligible: bool,
    election_backoff: bool,
    unsafe_reset: Option<UnsafeReset>,
    reset_commit_term: Option<u64>,
    awaiting_engine_reset: bool,
    // Replay reports require a fresh fencing check while this is set.
    recheck_after: Option<Instant>,
}

impl Quorum {
    pub fn attach_execution(&self, execution: RootProvider<Optimism>) -> Result<()> {
        if let Some(admission) = &self.admission {
            admission.attach_execution(execution.clone())?;
        }
        self.execution_provider
            .set(execution)
            .map_err(|_| eyre!("local Engine already attached to the fleet"))?;
        Ok(())
    }

    pub async fn signing_work(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        match &self.admission {
            Some(admission) => Some(admission.signing_work().await),
            None => None,
        }
    }

    pub fn epoch(&self) -> Option<u64> {
        self.lease().map(|lease| lease.fence.index)
    }

    pub async fn load_batch_checkpoint(
        &self,
        epoch: u64,
    ) -> Result<Option<(Position, Box<RawValue>)>> {
        ensure!(self.epoch() == Some(epoch), "batcher lease unavailable");
        timeout(QUORUM_DEADLINE, self.raft.ensure_linearizable())
            .await
            .wrap_err("confirm authority for batch checkpoint recovery")??;
        let state = self.store.state().await?.fleet;
        ensure!(
            self.epoch() == Some(epoch),
            "batcher lease changed during recovery"
        );
        Ok(state
            .batch
            .map(|checkpoint| (checkpoint.position, checkpoint.journal)))
    }

    pub async fn save_batch_checkpoint(
        &self,
        epoch: u64,
        previous: Option<Position>,
        journal: Box<RawValue>,
    ) -> Result<Position> {
        let lease = self
            .lease()
            .filter(|lease| lease.fence.index == epoch)
            .ok_or_else(|| eyre!("batcher lease changed before persistence"))?;
        self.write(Command::Checkpoint {
            fence: lease.fence,
            previous,
            journal,
        })
        .await
    }

    pub fn fleet_id(config: &Config, genesis_l1: B256, genesis_l2: B256, rollup: B256) -> B256 {
        // The bootstrap roster is immutable. Membership changes live in the Raft log.
        let mut bytes = b"world-chain-embedded-ha-v1".to_vec();
        bytes.extend_from_slice(genesis_l1.as_slice());
        bytes.extend_from_slice(genesis_l2.as_slice());
        for id in &config.voters {
            bytes.extend_from_slice(&id.to_be_bytes());
        }
        if config.voters.len() == 1 {
            bytes.extend_from_slice(rollup.as_slice());
        }
        alloy_primitives::keccak256(bytes)
    }

    async fn replace_voter(&self, old: u64, new: u64) -> Result<Vec<u64>> {
        let _operation = self
            .membership_change
            .try_lock()
            .wrap_err("another membership change is in progress")?;
        let epoch = self
            .epoch()
            .ok_or_else(|| eyre!("membership changes require the active leader"))?;
        ensure!(
            old != new && old != self.id,
            "replace a different voter while the leader remains available"
        );
        let peer = self
            .network
            .basic_node(new)
            .ok_or_else(|| eyre!("replacement peer identity is not configured"))?;
        timeout(QUORUM_DEADLINE, self.raft.ensure_linearizable())
            .await
            .wrap_err("read committed membership")??;
        let state = self.store.state().await?;
        let configurations = state.membership.membership().get_joint_config();
        let voters = configurations
            .first()
            .ok_or_else(|| eyre!("committed membership is empty"))?;
        if configurations.len() == 1 && !voters.contains(&old) && voters.contains(&new) {
            return Ok(voters.iter().copied().collect());
        }
        ensure!(
            voters.len() == 3 && voters.contains(&old) && !voters.contains(&new),
            "expected an existing voter and a new identity"
        );
        let replacement: BTreeSet<_> = voters
            .iter()
            .copied()
            .filter(|id| *id != old)
            .chain([new])
            .collect();
        if configurations.len() == 1 {
            timeout(
                Duration::from_secs(12),
                self.raft.add_learner(new, peer, true),
            )
            .await
            .wrap_err("wait for replacement voter to catch up")??;
        } else {
            ensure!(
                configurations.last() == Some(&replacement),
                "finish the existing joint membership change first"
            );
        }
        ensure!(
            self.epoch() == Some(epoch),
            "leadership changed during member replacement"
        );
        timeout(
            Duration::from_secs(8),
            self.raft.change_membership(replacement.clone(), false),
        )
        .await
        .wrap_err("commit replacement voter")??;
        Ok(replacement.into_iter().collect())
    }

    pub async fn prepare(config: Config, base: &Path, fleet: B256) -> Result<(Self, Runtime)> {
        Self::prepare_with_listener(config, base, fleet, None).await
    }

    async fn prepare_with_listener(
        config: Config,
        base: &Path,
        fleet: B256,
        listener: Option<TcpListener>,
    ) -> Result<(Self, Runtime)> {
        let network = Network::from_config(&config, base, fleet)?;
        let store = Store::open(
            &base.join(&config.state_directory),
            format!("world-chain-ha-v1:{}:{}", network.fleet_id(), config.id),
        )
        .await?;
        let admission = config
            .admission_file
            .as_ref()
            .map(|file| -> Result<_> {
                ensure!(
                    config.voters.len() == 1,
                    "live admission requires one bootstrap voter"
                );
                Ok(Admission::new(
                    base,
                    file,
                    config.voters.clone(),
                    network.clone(),
                ))
            })
            .transpose()?;
        if let Some(admission) = &admission {
            admission.restore(&store).await?;
        }
        let listener = match listener {
            Some(listener) => listener,
            None => TcpListener::bind(config.listen)
                .await
                .wrap_err("bind quorum listener")?,
        };
        let raft_config = openraft::Config {
            cluster_name: format!("world-chain-{fleet}"),
            heartbeat_interval: 150,
            election_timeout_min: 650,
            election_timeout_max: ELECTION_TIMEOUT_MAX_MS,
            install_snapshot_timeout: 3000,
            max_payload_entries: 1,
            replication_lag_threshold: 160,
            snapshot_policy: openraft::SnapshotPolicy::LogsSinceLast(64),
            max_in_snapshot_log_to_keep: 32,
            purge_batch_size: 16,
            enable_elect: false,
            enable_heartbeat: false,
            ..Default::default()
        }
        .validate()
        .wrap_err("validate Raft configuration")?;
        let raft = Raft::new(
            config.id,
            Arc::new(raft_config),
            network.clone(),
            store.clone(),
            store.clone(),
        )
        .await
        .wrap_err("start embedded Raft")?;
        let peers: BTreeMap<_, _> = config
            .peers
            .iter()
            .map(|(&id, peer)| (id, BasicNode::new(peer.address.to_string())))
            .collect();
        if config.voters.contains(&config.id) && !raft.is_initialized().await? {
            let members: BTreeMap<_, _> = peers
                .iter()
                .filter(|(id, _)| config.voters.contains(id))
                .map(|(&id, peer)| (id, peer.clone()))
                .collect();
            if let Err(error) = raft.initialize(members).await
                && !raft.is_initialized().await?
            {
                raft.shutdown().await?;
                return Err(eyre!("bootstrap embedded Raft: {error}"));
            }
        }
        let (lease_tx, lease) = watch::channel(None);
        let (execution, _) = watch::channel(ExecutionState::default());
        let quorum = Self {
            id: config.id,
            raft,
            store,
            lease,
            network: network.clone(),
            admission,
            membership_change: Arc::new(Mutex::new(())),
            execution,
            execution_provider: Arc::new(OnceLock::new()),
        };
        Ok((
            quorum.clone(),
            Runtime {
                network,
                listener,
                lease: lease_tx,
                quorum,
            },
        ))
    }

    fn local_term(&self) -> Option<u64> {
        let metrics = self.raft.metrics();
        let state = metrics.borrow();
        (state.current_leader == Some(self.id) && state.state == openraft::ServerState::Leader)
            .then_some(state.current_term)
    }

    fn set_execution_head(&self, head: Option<B256>) {
        self.update_execution(|state| {
            state.reported_head = head;
            if state.recheck_after.is_none() && !state.awaiting_engine_reset {
                state.verified_head = head;
            }
        });
    }

    fn set_recovery_eligible(&self, eligible: bool) {
        self.update_execution(|state| {
            let now = Instant::now();
            state.recovery_eligible = eligible
                && state.verified_head.is_none()
                && state.recheck_after.is_none_or(|retry| now >= retry);
            if state.recovery_eligible {
                state.recheck_after.get_or_insert(now);
            }
        });
    }

    fn record_unsafe_reset(&self, reset: UnsafeReset) {
        let term = self.local_term();
        self.update_execution(|state| {
            // Revoke sequencing immediately and hold Raft leadership while the witness is pending.
            state.reset_commit_term = term;
            state.verified_head = None;
            state.reported_head = None;
            state.recovery_eligible = false;
            state.unsafe_reset = Some(reset);
            state.recheck_after = Some(Instant::now());
        });
    }

    fn defer_recovery(&self, attempted_reset_term: Option<u64>) {
        let holds_term =
            attempted_reset_term.is_some() && self.local_term() == attempted_reset_term;
        let has_peer = self.has_peer_voter();
        self.update_execution(|state| {
            if state.reset_commit_term != attempted_reset_term {
                return;
            }
            state.verified_head = None;
            state.recovery_eligible = false;
            if holds_term && state.unsafe_reset.is_some() {
                state.recheck_after = Some(Instant::now() + RECOVERY_POLL);
                return;
            }
            state.reset_commit_term = None;
            state.awaiting_engine_reset = false;
            let wait = if has_peer {
                RECOVERY_HANDOFF
            } else {
                Duration::ZERO
            };
            state.recheck_after = Some(Instant::now() + wait);
        });
    }

    fn has_peer_voter(&self) -> bool {
        self.raft
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .any(|id| id != self.id)
    }

    fn hold_for_engine_reset(&self, term: Option<u64>) {
        self.update_execution(|state| {
            state.verified_head = None;
            state.reported_head = None;
            state.recovery_eligible = false;
            state.reset_commit_term = term;
            state.awaiting_engine_reset = true;
            state.recheck_after = Some(Instant::now());
        });
    }

    fn update_execution(&self, update: impl FnOnce(&mut ExecutionState)) {
        self.execution.send_if_modified(|state| {
            let previous = *state;
            update(state);
            let ready = state.verified_head.is_some() || state.recovery_eligible;
            let readiness_changed = previous.verified_head.is_some() != state.verified_head.is_some()
                || previous.recovery_eligible != state.recovery_eligible;
            let heartbeats = state.verified_head.is_some() || state.reset_commit_term.is_some();
            if heartbeats != (previous.verified_head.is_some() || previous.reset_commit_term.is_some()) {
                self.raft.runtime_config().heartbeat(heartbeats);
            }
            if previous.reset_commit_term.is_some() != state.reset_commit_term.is_some() {
                let holding = state.reset_commit_term.is_some();
                metrics::gauge!("worldchain.ha.reset_holds_leadership").set(if holding { 1 } else { 0 });
            }
            if readiness_changed {
                state.generation = state.generation.wrapping_add(1);
                reth_tracing::tracing::info!(target: "world_chain::ha", node = self.id,
                    ready, recovery_only = state.recovery_eligible, "Changed fleet election readiness");
            }
            if readiness_changed || previous.election_backoff != state.election_backoff
                || previous.reset_commit_term != state.reset_commit_term
            {
            self.raft.runtime_config().elect(ready && state.reset_commit_term.is_none() && !state.election_backoff);
            }
            *state != previous
        });
    }

    fn execution_ready(&self) -> bool {
        self.execution.borrow().verified_head.is_some()
    }

    fn eligible_leadership(&self) -> Option<EligibleLeadership> {
        let state = *self.execution.borrow();
        state.verified_head?;
        Some(EligibleLeadership {
            term: self.local_term()?,
            execution_generation: state.generation,
        })
    }

    fn lease(&self) -> Option<Lease> {
        self.lease.borrow().filter(|lease| {
            Instant::now() < lease.deadline && self.eligible_leadership() == Some(lease.leadership)
        })
    }

    async fn write_entry(&self, command: Command) -> Result<ClientWriteResponse<Types>> {
        Ok(timeout(COMMIT_DEADLINE, self.raft.client_write(command))
            .await
            .wrap_err("embedded quorum commit timed out")??)
    }

    async fn write(&self, command: Command) -> Result<Position> {
        let result = self.write_entry(command).await?;
        ensure!(
            result.data == Applied::Accepted,
            "embedded quorum rejected command: {:?}",
            result.data
        );
        Ok(result.log_id)
    }

    async fn seal(&self, payload: SealedPayload) -> Result<()> {
        let lease = self
            .lease()
            .ok_or_else(|| eyre!("sequencing lease unavailable"))?;
        let result = self
            .write_entry(Command::Seal {
                fence: lease.fence,
                payload,
            })
            .await?;
        if result.data == Applied::ConflictingPayload
            && self
                .lease()
                .is_some_and(|current| current.fence == lease.fence)
        {
            self.defer_recovery(None);
        }
        ensure!(
            result.data == Applied::Accepted,
            "embedded quorum rejected seal: {:?}",
            result.data
        );
        ensure!(
            self.lease()
                .is_some_and(|current| current.fence == lease.fence),
            "leadership changed after committing sealed payload"
        );
        Ok(())
    }

    #[cfg(test)]
    async fn checkpoint(
        &self,
        previous: Option<Position>,
        journal: Box<RawValue>,
    ) -> Result<Position> {
        let lease = self
            .lease()
            .ok_or_else(|| eyre!("batcher lease unavailable"))?;
        self.write(Command::Checkpoint {
            fence: lease.fence,
            previous,
            journal,
        })
        .await
    }
}

impl Runtime {
    pub async fn run(self, shutdown: CancellationToken) -> Result<()> {
        let raft = self.quorum.raft.clone();
        let admission = async {
            if let Some(admission) = &self.quorum.admission {
                admission.run(&self.quorum, shutdown.clone()).await
            } else {
                shutdown.cancelled().await;
                Ok(())
            }
        };
        let result = tokio::select! {
            result = self.network.serve(self.listener, raft.clone(), self.quorum.admission.clone(), shutdown.clone()) => result,
            result = maintain_lease(&self.quorum, &self.lease, shutdown.clone()) => result,
            result = stagger_election_retries(&self.quorum, shutdown.clone()) => result,
            result = admission => result,
        };
        self.lease.send_replace(None);
        timeout(COMMIT_DEADLINE, raft.shutdown())
            .await
            .wrap_err("shut down embedded Raft")??;
        result
    }
}

async fn stagger_election_retries(quorum: &Quorum, shutdown: CancellationToken) -> Result<()> {
    let metrics = quorum.raft.metrics();
    let mut timer = interval(QUORUM_POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut candidate_term = None;
    let mut retry_at = None;
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return Ok(()),
            _ = timer.tick() => {}
        }
        let term = {
            let state = metrics.borrow();
            (state.state == openraft::ServerState::Candidate).then_some(state.current_term)
        };
        let now = Instant::now();
        if term != candidate_term {
            candidate_term = term;
            // OpenRaft 0.9 samples its timeout once. Resample retries after a split vote.
            // Voting and the current campaign remain active during the delay.
            retry_at = term.map(|_| {
                metrics::counter!("worldchain.ha.election_retry_backoffs").increment(1);
                let delay =
                    rand::rng().random_range(ELECTION_TIMEOUT_MAX_MS..3 * ELECTION_TIMEOUT_MAX_MS);
                now + Duration::from_millis(delay)
            });
        }
        quorum.update_execution(|state| {
            state.election_backoff = retry_at.is_some_and(|retry| now < retry);
        });
    }
}

async fn maintain_lease(
    quorum: &Quorum,
    lease: &watch::Sender<Option<Lease>>,
    shutdown: CancellationToken,
) -> Result<()> {
    let mut timer = interval(QUORUM_POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut fence: Option<PendingFence> = None;
    let mut recovery_at = Instant::now();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return Ok(()),
            _ = timer.tick() => {}
        }
        let leadership = quorum.eligible_leadership();
        let expired = lease
            .borrow()
            .is_some_and(|lease| Instant::now() >= lease.deadline);
        if fence.is_some_and(|fence| Some(fence.leadership) != leadership) || expired {
            fence = None;
            lease.send_replace(None);
            metrics::gauge!("worldchain.ha.lease").set(0);
        }
        let Some(leadership) = leadership else {
            if !quorum.execution_ready()
                && (quorum.execution.borrow().reset_commit_term.is_some()
                    || Instant::now() >= recovery_at)
            {
                recovery_at = Instant::now() + RECOVERY_POLL;
                tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    () = quorum.try_recover_unsafe() => {},
                }
            }
            continue;
        };
        let term = leadership.term;
        let PendingFence {
            position,
            available_at,
            recovery,
            ..
        } = match fence {
            Some(fence) => fence,
            None => {
                let Some(execution_head) = quorum.execution.borrow().verified_head else {
                    continue;
                };
                let result = tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    result = quorum.acquire_fence(execution_head) => result,
                };
                let (position, recovery) = match result {
                    Ok((result, _)) if result.data == Applied::EngineResetRequired => {
                        quorum.hold_for_engine_reset(Some(term));
                        continue;
                    }
                    Ok((result, _))
                        if matches!(
                            result.data,
                            Applied::ExecutionBehind | Applied::RecoveryRequired
                        ) =>
                    {
                        quorum.defer_recovery(None);
                        metrics::counter!("worldchain.ha.fence_execution_behind").increment(1);
                        continue;
                    }
                    Ok((result, recovery))
                        if result.data == Applied::Accepted
                            && result.log_id.leader_id.term == term =>
                    {
                        (result.log_id, recovery)
                    }
                    Ok(_) | Err(_) => {
                        metrics::counter!("worldchain.ha.fence_commit_failed").increment(1);
                        continue;
                    }
                };
                // Every previous leader's last successful quorum read began before this commit.
                let new_fence = PendingFence {
                    position,
                    available_at: Instant::now() + TAKEOVER_DRAIN,
                    leadership,
                    recovery,
                };
                fence = Some(new_fence);
                new_fence
            }
        };
        if Instant::now() < available_at {
            continue;
        }
        if let Some(expected) = recovery {
            let proposal = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                result = timeout(QUORUM_DEADLINE, quorum.proposed_recovery_fence(expected.execution_head.hash)) => result,
            };
            if !matches!(proposal, Ok(Ok(Some(current))) if current == expected) {
                fence = None;
                quorum.defer_recovery(None);
                metrics::counter!("worldchain.ha.recovery_fence_invalidated").increment(1);
                continue;
            }
        }

        // Start the bound before the quorum round so delayed responses cannot extend authority.
        let deadline = Instant::now() + LEASE_WINDOW;
        let confirmed = tokio::select! {
            () = shutdown.cancelled() => return Ok(()),
            result = timeout(QUORUM_DEADLINE, quorum.raft.ensure_linearizable()) => matches!(result, Ok(Ok(_))),
        };
        if confirmed
            && quorum.eligible_leadership() == Some(leadership)
            && Instant::now() < deadline
        {
            fence = Some(PendingFence {
                position,
                available_at,
                leadership,
                recovery: None,
            });
            if quorum.lease().is_none() {
                reth_tracing::tracing::info!(target: "world_chain::ha", node = quorum.id, term, "Acquired sequencing lease");
            }
            lease.send_replace(Some(Lease {
                fence: position,
                deadline,
                leadership,
            }));
            metrics::gauge!("worldchain.ha.lease").set(1);
        } else {
            if lease.send_replace(None).is_some() {
                fence = None;
                reth_tracing::tracing::warn!(target: "world_chain::ha", node = quorum.id, term, "Lost sequencing lease");
            }
            metrics::gauge!("worldchain.ha.lease").set(0);
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) enum Command {
    // Kept for replay of devnet journals created before fences included an execution head.
    Fence,
    FenceAtHead {
        execution_head: B256,
    },
    RebaseUnsafe(RecoveryProof),
    ResetUnsafe(ResetProof),
    BeginEngineReset {
        fence: Position,
    },
    CompleteEngineReset {
        revision: u64,
        safe: BlockNumHash,
    },
    FenceRecovered(RecoveredFence),
    Seal {
        fence: Position,
        payload: SealedPayload,
    },
    Checkpoint {
        fence: Position,
        previous: Option<Position>,
        journal: Box<RawValue>,
    },
    AuthorizeExpansion {
        fence: Position,
        proposal: Proposal,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) enum Applied {
    Accepted,
    ExecutionBehind,
    RecoveryRequired,
    EngineResetRequired,
    StaleFence,
    ConflictingPayload,
    StaleCheckpoint,
    TooLarge,
    ConflictingExpansion,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct SealedPayload {
    pub number: u64,
    pub hash: B256,
    pub parent: B256,
    pub envelope: Box<RawValue>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct BatchCheckpoint {
    position: Position,
    journal: Box<RawValue>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
struct FleetState {
    fence: Option<Position>,
    payloads: VecDeque<SealedPayload>,
    batch: Option<BatchCheckpoint>,
    #[serde(default)]
    expansion: Option<Proposal>,
    #[serde(default)]
    recovery: Option<RecoveryCheckpoint>,
    #[serde(default)]
    reset_pending: Option<Position>,
}

impl FleetState {
    fn apply(&mut self, position: Position, command: Command) -> Applied {
        match command {
            Command::BeginEngineReset { fence } => {
                if self.reset_pending.is_some() {
                    return Applied::Accepted;
                }
                if !self.matches_fence(fence, position) {
                    return Applied::StaleFence;
                }
                self.fence = None;
                self.reset_pending = Some(position);
                Applied::Accepted
            }
            Command::CompleteEngineReset { revision, safe } => {
                let expected = self.reset_pending.or_else(|| {
                    self.recovery
                        .filter(|base| !base.allow_unsafe_parent && self.payloads.is_empty())
                        .map(|base| base.revision)
                });
                if expected.is_none_or(|expected| expected.index != revision)
                    || safe.hash == B256::ZERO
                {
                    return Applied::ExecutionBehind;
                }
                if self.reset_pending.is_none()
                    && self.recovery.is_some_and(|base| base.safe == safe)
                {
                    return Applied::Accepted;
                }
                self.rebase_unsafe(position, safe, false)
            }
            Command::Fence => {
                if self.reset_pending.is_some() {
                    return Applied::EngineResetRequired;
                }
                if self.recovery.is_some() {
                    return Applied::ExecutionBehind;
                }
                self.fence = Some(position);
                Applied::Accepted
            }
            Command::FenceAtHead { execution_head } => {
                if self.reset_pending.is_some() {
                    return Applied::EngineResetRequired;
                }
                if let Some(tip) = self.payloads.back() {
                    if tip.hash != execution_head {
                        return Applied::ExecutionBehind;
                    }
                } else if self.recovery.is_some() {
                    return Applied::RecoveryRequired;
                }
                self.fence = Some(position);
                Applied::Accepted
            }
            Command::RebaseUnsafe(proof) => {
                if self.reset_pending.is_some() {
                    return Applied::EngineResetRequired;
                }
                if self.fence.or(self.recovery.map(|base| base.revision)) != Some(proof.revision) {
                    return Applied::ExecutionBehind;
                }
                let current_tip = self
                    .payloads
                    .back()
                    .map(SealedPayload::point)
                    .or(self.recovery.map(|base| base.safe));
                let sealed = self
                    .payloads
                    .iter()
                    .map(SealedPayload::point)
                    .chain(self.recovery.map(|base| base.safe))
                    .find(|point| point.number == proof.canonical.number);
                if !matches!((current_tip, sealed), (Some(tip), Some(sealed)) if proof.replaces(tip, sealed))
                {
                    return Applied::ExecutionBehind;
                }
                let allow_unsafe_parent = !self.payloads.is_empty()
                    || self.recovery.is_none_or(|base| base.allow_unsafe_parent);
                self.rebase_unsafe(position, proof.safe, allow_unsafe_parent)
            }
            Command::ResetUnsafe(proof) => {
                if self.fence != Some(proof.revision)
                    || self.payloads.back().map(SealedPayload::point) != Some(proof.tip)
                    || proof.safe.hash == B256::ZERO
                    || proof.safe.number >= proof.tip.number
                {
                    return Applied::ExecutionBehind;
                }
                self.rebase_unsafe(position, proof.safe, false)
            }
            Command::FenceRecovered(RecoveredFence {
                revision,
                checkpoint,
                execution_head,
                verified_safe,
            }) => {
                let Some(recovery) = &mut self.recovery else {
                    return Applied::ExecutionBehind;
                };
                if self.reset_pending.is_some()
                    || !self.payloads.is_empty()
                    || recovery.revision != revision
                    || recovery.safe != checkpoint
                    || (!recovery.allow_unsafe_parent && verified_safe != Some(execution_head))
                    || execution_head.hash == B256::ZERO
                    || execution_head.number < checkpoint.number
                    || (execution_head.number == checkpoint.number && execution_head != checkpoint)
                {
                    return Applied::ExecutionBehind;
                }
                recovery.first_parent = Some(execution_head);
                self.fence = Some(position);
                Applied::Accepted
            }
            Command::AuthorizeExpansion { fence, proposal } => {
                if !self.matches_fence(fence, position) {
                    return Applied::StaleFence;
                }
                if self
                    .expansion
                    .as_ref()
                    .is_some_and(|existing| *existing != proposal)
                {
                    return Applied::ConflictingExpansion;
                }
                self.expansion = Some(proposal);
                Applied::Accepted
            }
            Command::Seal { fence, payload } => {
                if !self.matches_fence(fence, position) {
                    return Applied::StaleFence;
                }
                if payload.envelope.get().len() > MAX_PAYLOAD_BYTES {
                    return Applied::TooLarge;
                }
                if let Some(tip) = self.payloads.back() {
                    if tip.hash == payload.hash && tip.number == payload.number {
                        return Applied::Accepted;
                    }
                    if tip.hash != payload.parent
                        || tip.number.checked_add(1) != Some(payload.number)
                    {
                        return Applied::ConflictingPayload;
                    }
                } else if let Some(recovery) = self.recovery
                    && !recovery.first_parent.is_some_and(|parent| {
                        parent.hash == payload.parent
                            && parent.number.checked_add(1) == Some(payload.number)
                    })
                {
                    return Applied::ConflictingPayload;
                }
                self.payloads.push_back(payload);
                while self.payloads.len() > MAX_PAYLOAD_HISTORY
                    || self
                        .payloads
                        .iter()
                        .map(|p| p.envelope.get().len())
                        .sum::<usize>()
                        > MAX_PAYLOAD_HISTORY_BYTES
                {
                    self.payloads.pop_front();
                }
                Applied::Accepted
            }
            Command::Checkpoint {
                fence,
                previous,
                journal,
            } => {
                if !self.matches_fence(fence, position) {
                    return Applied::StaleFence;
                }
                if self.batch.as_ref().map(|batch| batch.position) != previous {
                    return Applied::StaleCheckpoint;
                }
                if journal.get().len() > MAX_BATCH_CHECKPOINT_BYTES {
                    return Applied::TooLarge;
                }
                self.batch = Some(BatchCheckpoint { position, journal });
                Applied::Accepted
            }
        }
    }

    fn rebase_unsafe(
        &mut self,
        position: Position,
        safe: BlockNumHash,
        allow_unsafe_parent: bool,
    ) -> Applied {
        self.payloads.clear();
        self.fence = None;
        self.reset_pending = None;
        self.recovery = Some(RecoveryCheckpoint {
            revision: position,
            safe,
            first_parent: None,
            allow_unsafe_parent,
        });
        Applied::Accepted
    }

    fn matches_fence(&self, fence: Position, position: Position) -> bool {
        self.fence == Some(fence) && fence.leader_id == position.leader_id
    }
}

impl SealedPayload {
    fn point(&self) -> BlockNumHash {
        BlockNumHash::new(self.number, self.hash)
    }
}
