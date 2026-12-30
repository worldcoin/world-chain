//! Reconcile a local roster file with a single, Raft-authorized expansion.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use alloy_primitives::B256;
use alloy_provider::{Provider, RootProvider};
use eyre::eyre::{Result, WrapErr, ensure, eyre};
use op_alloy_network::Optimism;
use openraft::Raft;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, OwnedRwLockReadGuard, RwLock, watch},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{
    Applied, COMMIT_DEADLINE, Command, Position, Quorum, Types,
    network::{Network, Peer},
    store::Store,
};

const MAX_CONFIG_BYTES: u64 = 16 * 1024;
const SAVED_ROSTER: &str = "live-admission-roster";
const POLL: Duration = Duration::from_secs(1);
const PEER_SAMPLE_AGE: Duration = Duration::from_secs(4);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Roster {
    revision: u64,
    voters: BTreeSet<u64>,
    peers: BTreeMap<u64, Peer>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Accepted {
    roster: Roster,
    proposal: Proposal,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Proposal {
    revision: u64,
    digest: B256,
    voters: BTreeSet<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) struct Checkpoint {
    number: u64,
    hash: B256,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Report {
    proposal: Option<Proposal>,
    reachable: BTreeSet<u64>,
    applied: Option<Position>,
    checkpoint_matches: bool,
}

struct PeerSample {
    proposal: Proposal,
    observed: Instant,
    reachable: BTreeSet<u64>,
}

#[derive(Clone)]
pub(super) struct Admission(Arc<Inner>);

struct Inner {
    base: PathBuf,
    file: PathBuf,
    bootstrap: BTreeSet<u64>,
    network: Network,
    accepted: watch::Sender<Option<Accepted>>,
    sample: watch::Sender<Option<PeerSample>>,
    status: watch::Sender<Value>,
    execution: OnceLock<RootProvider<Optimism>>,
    boundary: Notify,
    signing_work: Arc<RwLock<()>>,
}

impl Admission {
    pub fn new(base: &Path, file: &Path, bootstrap: BTreeSet<u64>, network: Network) -> Self {
        Self(Arc::new(Inner {
            base: base.to_owned(),
            file: base.join(file),
            bootstrap,
            network,
            accepted: watch::channel(None).0,
            sample: watch::channel(None).0,
            status: watch::channel(json!({"phase":"waitingForConfig"})).0,
            execution: OnceLock::new(),
            boundary: Notify::new(),
            signing_work: Arc::new(RwLock::new(())),
        }))
    }

    pub fn attach_execution(&self, execution: RootProvider<Optimism>) -> Result<()> {
        self.0
            .execution
            .set(execution)
            .map_err(|_| eyre!("admission execution already attached"))
    }

    pub fn status(&self) -> Value {
        self.0.status.borrow().clone()
    }

    pub async fn signing_work(&self) -> OwnedRwLockReadGuard<()> {
        self.0.signing_work.clone().read_owned().await
    }

    pub fn work_boundary(&self) {
        if let Ok(_settled_signing) = self.0.signing_work.try_write() {
            self.0.boundary.notify_waiters();
        }
    }

    pub async fn restore(&self, store: &Store) -> Result<()> {
        if let Some(saved) = store.read_meta::<Accepted>(SAVED_ROSTER).await? {
            let peers =
                Network::load_peers(&self.0.network.peers(), &saved.roster.peers, &self.0.base)?;
            ensure!(
                self.validate(&saved.roster, &peers)? == saved.proposal,
                "persisted admission identities changed"
            );
            self.0.network.install_peers(peers);
            self.0.accepted.send_replace(Some(saved));
        }
        Ok(())
    }

    fn validate(
        &self,
        roster: &Roster,
        peers: &BTreeMap<u64, super::network::TrustedPeer>,
    ) -> Result<Proposal> {
        ensure!(roster.revision != 0, "admission revision must be positive");
        ensure!(
            roster.voters.len() == 3 && self.0.bootstrap.is_subset(&roster.voters),
            "admission must expand the bootstrap voter to three voters"
        );
        let digest = Network::roster_identity(peers, &roster.voters)?;
        Ok(Proposal {
            revision: roster.revision,
            digest,
            voters: roster.voters.clone(),
        })
    }

    async fn reload(
        &self,
        store: &Store,
        authorized: Option<&Proposal>,
    ) -> Result<Option<Proposal>> {
        let saved = self.0.accepted.borrow().clone();
        let file = self.0.file.clone();
        let mut roster = tokio::task::spawn_blocking(move || -> Result<Option<Roster>> {
            let input = match File::open(file) {
                Ok(input) => input,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error).wrap_err("read desired admission file"),
            };
            let mut bytes = Vec::new();
            input.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
            ensure!(
                u64::try_from(bytes.len())? <= MAX_CONFIG_BYTES,
                "admission file exceeds its byte limit"
            );
            Ok(Some(
                serde_json::from_slice(&bytes).wrap_err("parse desired admission file")?,
            ))
        })
        .await??;
        let Some(mut roster) = roster.take() else {
            return Ok(None);
        };
        ensure!(
            roster.peers.keys().all(|id| roster.voters.contains(id)),
            "admission peer is outside the desired voter set"
        );
        let peers = Network::load_peers(&self.0.network.peers(), &roster.peers, &self.0.base)?;
        let proposal = self.validate(&roster, &peers)?;
        ensure!(
            authorized.is_none_or(|committed| proposal == *committed),
            "admission file does not match the authorized membership"
        );
        if let Some(saved) = saved {
            if authorized.is_none() {
                ensure!(
                    proposal.revision >= saved.proposal.revision,
                    "stale admission revision"
                );
                if proposal.revision == saved.proposal.revision {
                    ensure!(proposal == saved.proposal, "conflicting admission revision");
                    return Ok(Some(proposal));
                }
            }
            for (id, peer) in saved.roster.peers {
                roster.peers.entry(id).or_insert(peer);
            }
        }
        let saved = Accepted {
            roster,
            proposal: proposal.clone(),
        };
        store.write_meta(SAVED_ROSTER, saved.clone()).await?;
        self.0.network.install_peers(peers);
        self.0.accepted.send_replace(Some(saved));
        Ok(Some(proposal))
    }

    async fn canonical(&self, checkpoint: Checkpoint) -> bool {
        let Some(execution) = self.0.execution.get() else {
            return false;
        };
        matches!(timeout(Duration::from_millis(400), execution.get_block_by_number(checkpoint.number.into())).await,
            Ok(Ok(Some(block))) if block.header.hash == checkpoint.hash)
    }

    pub async fn report(
        &self,
        id: u64,
        checkpoint: Option<Checkpoint>,
        raft: &Raft<Types>,
    ) -> Result<Report> {
        let (proposal, reachable) = match &*self.0.sample.borrow() {
            Some(sample) if sample.observed.elapsed() <= PEER_SAMPLE_AGE => {
                ensure!(
                    sample.proposal.voters.contains(&id),
                    "admission requester is outside the desired roster"
                );
                (Some(sample.proposal.clone()), sample.reachable.clone())
            }
            _ => (None, BTreeSet::new()),
        };
        let applied = raft.metrics().borrow().last_applied;
        let checkpoint_matches = match checkpoint {
            Some(checkpoint) if proposal.is_some() => self.canonical(checkpoint).await,
            _ => false,
        };
        Ok(Report {
            proposal,
            reachable,
            applied,
            checkpoint_matches,
        })
    }

    pub async fn run(&self, quorum: &Quorum, shutdown: CancellationToken) -> Result<()> {
        let mut timer = interval(POLL);
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return Ok(()),
                _ = timer.tick() => {}
            }
            let result = tokio::select! {
                biased;
                () = shutdown.cancelled() => return Ok(()),
                result = self.reconcile(quorum) => result,
            };
            if let Err(error) = result {
                self.0
                    .status
                    .send_replace(json!({"phase":"waiting", "reason":error.to_string()}));
                metrics::counter!("worldchain.ha.admission_wait").increment(1);
            }
        }
    }

    async fn reconcile(&self, quorum: &Quorum) -> Result<()> {
        let metrics = quorum.raft.metrics();
        let (membership, applied) = {
            let metrics = metrics.borrow();
            (metrics.membership_config.clone(), metrics.last_applied)
        };
        let config = membership.membership().get_joint_config();
        if config.len() == 1
            && config[0].len() == 3
            && applied.as_ref() >= membership.log_id().as_ref()
        {
            self.0
                .status
                .send_replace(json!({"phase":"expanded", "voters":config[0]}));
            return Ok(());
        }
        let committed = quorum.store.authorized_expansion().await?;
        let proposal = match committed {
            Some(committed) => {
                let trusted = self.0.accepted.borrow().as_ref().is_some_and(|saved| {
                    saved.proposal.digest == committed.digest
                        && saved.proposal.voters == committed.voters
                });
                if !trusted {
                    ensure!(
                        self.reload(&quorum.store, Some(&committed))
                            .await?
                            .is_some(),
                        "waiting for the authorized roster to be installed locally"
                    );
                }
                committed
            }
            None => match self.reload(&quorum.store, None).await {
                Ok(Some(proposal)) => proposal,
                Ok(None) => {
                    self.0.sample.send_replace(None);
                    self.0
                        .status
                        .send_replace(json!({"phase":"waitingForConfig"}));
                    return Ok(());
                }
                Err(error) => {
                    self.0.sample.send_replace(None);
                    return Err(error);
                }
            },
        };
        if config.len() == 2 {
            ensure!(
                config.as_slice() == [self.0.bootstrap.clone(), proposal.voters.clone()],
                "joint configuration does not match the authorized admission"
            );
            let Some(epoch) = quorum.epoch() else {
                self.0.status.send_replace(json!({
                    "phase":"waitingForJointQuorum", "revision":proposal.revision,
                }));
                return Ok(());
            };
            return self.commit_membership(quorum, epoch, proposal).await;
        }
        let state = match quorum.epoch() {
            Some(_) => Some(quorum.store.state().await?),
            None => None,
        };
        ensure!(
            proposal.voters.contains(&quorum.id),
            "local voter is outside the desired roster"
        );
        let checkpoint = match state.as_ref().and_then(|state| state.fleet.payloads.back()) {
            Some(tip) => Some(Checkpoint {
                number: tip.number,
                hash: tip.hash,
            }),
            None if state.is_some() => {
                let execution = self
                    .0
                    .execution
                    .get()
                    .ok_or_else(|| eyre!("waiting for the execution client"))?;
                let block = timeout(
                    Duration::from_millis(400),
                    execution.get_block_by_number(alloy_eips::BlockNumberOrTag::Safe),
                )
                .await??;
                block.map(|block| Checkpoint {
                    number: block.number(),
                    hash: block.header.hash,
                })
            }
            None => None,
        };
        self.0.sample.send_if_modified(|sample| {
            if sample
                .as_ref()
                .is_some_and(|sample| sample.proposal == proposal)
            {
                return false;
            }
            *sample = Some(PeerSample {
                proposal: proposal.clone(),
                observed: Instant::now(),
                reachable: BTreeSet::new(),
            });
            true
        });
        let mut probes = JoinSet::new();
        for id in proposal
            .voters
            .iter()
            .copied()
            .filter(|id| *id != quorum.id)
        {
            let network = self.0.network.clone();
            probes.spawn(async move { (id, network.probe(id, checkpoint).await) });
        }
        let mut results = Vec::new();
        while let Some(result) = probes.join_next().await {
            results.push(result.wrap_err("admission probe task")?);
        }
        let reachable = results
            .iter()
            .filter_map(|(id, result)| {
                result
                    .as_ref()
                    .ok()
                    .filter(|report| report.proposal.as_ref() == Some(&proposal))
                    .map(|_| *id)
            })
            .collect();
        self.0.sample.send_replace(Some(PeerSample {
            proposal: proposal.clone(),
            observed: Instant::now(),
            reachable,
        }));
        let (Some(epoch), Some(state)) = (quorum.epoch(), state) else {
            self.0.status.send_replace(json!({"phase":"waitingForLeader", "revision":proposal.revision, "voters":proposal.voters}));
            return Ok(());
        };
        ensure!(
            config.as_slice() == [self.0.bootstrap.clone()],
            "waiting for the authorized membership to finish committing"
        );
        ensure!(
            quorum.epoch() == Some(epoch),
            "leadership changed during admission"
        );
        let mut waiting = BTreeMap::new();
        let mut ready = BTreeSet::new();
        for (id, result) in results {
            let report = match result {
                Ok(report) if report.proposal.as_ref() == Some(&proposal) => report,
                Ok(_) => {
                    waiting.insert(id, "revision mismatch");
                    continue;
                }
                Err(_) => {
                    waiting.insert(id, "peer unreachable or authentication failed");
                    continue;
                }
            };
            if membership.membership().get_node(&id).is_none() {
                let node = self
                    .0
                    .network
                    .basic_node(id)
                    .ok_or_else(|| eyre!("missing learner address"))?;
                timeout(COMMIT_DEADLINE, quorum.raft.add_learner(id, node, false))
                    .await
                    .wrap_err("register admission learner")??;
                waiting.insert(id, "learner registered");
            } else if !proposal
                .voters
                .iter()
                .filter(|&&other| other != id)
                .all(|other| report.reachable.contains(other))
            {
                waiting.insert(id, "peer connectivity is incomplete");
            } else if !matches!((report.applied, state.last_applied), (Some(applied), Some(required)) if applied.index >= required.index)
            {
                waiting.insert(id, "learner has not applied the Raft checkpoint");
            } else if !report.checkpoint_matches {
                waiting.insert(id, "canonical execution checkpoint does not match");
            } else {
                ready.insert(id);
            }
        }
        let phase = if waiting.is_empty() {
            "waitingForWorkBoundary"
        } else {
            "catchingUpLearners"
        };
        self.0.status.send_replace(json!({"phase":phase,"revision":proposal.revision,"ready":ready,"waiting":waiting,"checkpoint":checkpoint}));
        if ready.len() != 2 {
            return Ok(());
        }
        timeout(Duration::from_secs(4), self.0.boundary.notified())
            .await
            .wrap_err("waiting for a settled sequencing and batcher boundary")?;
        if state.fleet.expansion.is_none() {
            let response = {
                let _settled = self
                    .0
                    .signing_work
                    .try_write()
                    .wrap_err("signing or batch work resumed at the admission boundary")?;
                let lease = quorum
                    .lease()
                    .filter(|lease| lease.fence.index == epoch)
                    .ok_or_else(|| eyre!("leadership changed at the admission boundary"))?;
                quorum
                    .raft
                    .client_write_ff(Command::AuthorizeExpansion {
                        fence: lease.fence,
                        proposal: proposal.clone(),
                    })
                    .await?
            };
            let result = timeout(COMMIT_DEADLINE, response)
                .await
                .wrap_err("commit authorized roster")???;
            ensure!(
                result.data == Applied::Accepted,
                "quorum rejected the authorized roster: {:?}",
                result.data
            );
        }
        self.commit_membership(quorum, epoch, proposal).await
    }

    async fn commit_membership(
        &self,
        quorum: &Quorum,
        epoch: u64,
        proposal: Proposal,
    ) -> Result<()> {
        let _operation = quorum
            .membership_change
            .try_lock()
            .wrap_err("another membership change is in progress")?;
        ensure!(
            quorum.epoch() == Some(epoch),
            "leadership changed before changing membership"
        );
        self.0
            .status
            .send_replace(json!({"phase":"committingMembership","revision":proposal.revision}));
        timeout(
            Duration::from_secs(8),
            quorum.raft.change_membership(proposal.voters, false),
        )
        .await
        .wrap_err("commit expanded membership")??;
        Ok(())
    }
}
