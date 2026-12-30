use std::{fs, net::TcpListener as StdTcpListener, path::Path, sync::Mutex as StdMutex};

use alloy_rpc_types_eth::{Block, BlockTransactions};
use jsonrpsee::{RpcModule, types::ErrorObjectOwned};
use kona_node_service::EmbeddedConductor;
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use serde_json::{Value, json, value::to_raw_value};
use tokio::task::JoinHandle;
use world_chain_node::engine_transport::LocalEngine;

use super::*;
use alloy_eips::BlockNumHash;

const GENESIS: B256 = B256::repeat_byte(0x31);

pub(crate) struct Member {
    pub(crate) quorum: Quorum,
    stop: CancellationToken,
    runtime: JoinHandle<Result<()>>,
}

#[derive(Clone)]
pub(crate) struct FleetFixture {
    config: Value,
    listeners: Arc<StdMutex<BTreeMap<u64, StdTcpListener>>>,
}

impl Member {
    pub(crate) fn id(&self) -> u64 {
        self.quorum.id
    }

    pub(crate) async fn start(root: &Path, fixture: &FleetFixture, id: u64) -> Result<Self> {
        Self::start_with_head(root, fixture, id, Some(GENESIS)).await
    }

    async fn start_with_head(
        root: &Path,
        fixture: &FleetFixture,
        id: u64,
        head: Option<B256>,
    ) -> Result<Self> {
        let (quorum, runtime) = Self::prepare(root, fixture, id).await?;
        quorum.set_execution_head(head);
        Ok(Self::run(quorum, runtime))
    }

    async fn prepare(root: &Path, fixture: &FleetFixture, id: u64) -> Result<(Quorum, Runtime)> {
        let mut config = fixture.config.clone();
        config["id"] = id.into();
        config["listen"] = config["peers"][id.to_string()]["address"].clone();
        config["private_key"] = format!("node-{id}.key").into();
        config["state_directory"] = format!("state-{id}").into();
        let reserved = fixture
            .listeners
            .lock()
            .expect("fixture listener lock")
            .remove(&id);
        let listener = reserved.map(TcpListener::from_std).transpose()?;
        Quorum::prepare_with_listener(
            serde_json::from_value(config)?,
            root,
            B256::repeat_byte(3),
            listener,
        )
        .await
    }

    fn run(quorum: Quorum, runtime: Runtime) -> Self {
        let stop = CancellationToken::new();
        let task = tokio::spawn(runtime.run(stop.clone()));
        Self {
            quorum,
            stop,
            runtime: task,
        }
    }

    pub(crate) async fn stop(self) -> Result<()> {
        self.stop.cancel();
        self.runtime.await??;
        Ok(())
    }
}

pub(crate) fn certificates(root: &Path) -> Result<FleetFixture> {
    let mut ca = CertificateParams::new(Vec::new())?;
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let ca_key = KeyPair::generate()?;
    fs::write(root.join("ca.pem"), ca.self_signed(&ca_key)?.pem())?;
    let issuer = Issuer::new(ca, ca_key);
    let mut peers = serde_json::Map::new();
    let mut listeners = BTreeMap::new();
    for id in 1..=4 {
        let listener = StdTcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        listeners.insert(id, listener);
        let name = format!("node-{id}.example");
        let mut leaf = CertificateParams::new(vec![name.clone()])?;
        leaf.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let key = KeyPair::generate()?;
        fs::write(
            root.join(format!("node-{id}.pem")),
            leaf.signed_by(&key, &issuer)?.pem(),
        )?;
        fs::write(root.join(format!("node-{id}.key")), key.serialize_pem())?;
        peers.insert(
            id.to_string(),
            json!({
                "address": addr,
                "server_name": name,
                "certificate": format!("node-{id}.pem"),
            }),
        );
    }
    Ok(FleetFixture {
        config: json!({"peers":peers,"voters":[1,2,3],"ca":"ca.pem"}),
        listeners: Arc::new(StdMutex::new(listeners)),
    })
}

pub(crate) async fn wait_for_leader(members: &[Member]) -> Result<u64> {
    timeout(Duration::from_secs(8), async {
        loop {
            let holders: Vec<_> = members
                .iter()
                .filter(|member| member.quorum.lease().is_some())
                .collect();
            assert!(holders.len() <= 1, "overlapping leases");
            if let Some(member) = holders.first() {
                return member.quorum.id;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .wrap_err_with(|| {
        let states: Vec<_> = members
            .iter()
            .map(|member| {
                let execution = *member.quorum.execution.borrow();
                let lease = *member.quorum.lease.borrow();
                format!(
                    "{} {execution:?} lease={lease:?}",
                    *member.quorum.raft.metrics().borrow()
                )
            })
            .collect();
        format!("wait for fenced Raft leader: {states:?}")
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_roster_rejects_stale_and_conflicting_revisions_without_fencing_writer() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let mut config = certificates(root.path())?;
    config.config["voters"] = json!([1]);
    config.config["admission_file"] = json!("roster.json");
    let peers = config.config["peers"].clone();
    let roster = |revision, third: &str| {
        let third_id = third.parse::<u64>().expect("fixture voter ID");
        json!({
            "revision":revision, "voters":[1,2,third_id],
            "peers": {"1":peers["1"], "2":peers["2"], (third):peers[third]},
        })
    };
    let members = [Member::start(root.path(), &config, 1).await?];
    assert_eq!(wait_for_leader(&members).await?, 1);
    let quorum = &members[0].quorum;
    let original_epoch = quorum.epoch();
    let admission = quorum
        .admission
        .as_ref()
        .ok_or_else(|| eyre!("missing admission"))?;

    for (revision, third, expected) in [
        (2, "3", "waiting for the execution client"),
        (1, "3", "stale admission revision"),
        (2, "4", "conflicting admission revision"),
    ] {
        let next = root.path().join("roster.next");
        fs::write(&next, serde_json::to_vec(&roster(revision, third))?)?;
        fs::rename(next, root.path().join("roster.json"))?;
        timeout(Duration::from_secs(5), async {
            loop {
                if admission.status()["reason"].as_str() == Some(expected) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .wrap_err_with(|| format!("wait for roster status: {expected}"))?;

        assert_eq!(quorum.epoch(), original_epoch);
        assert_eq!(
            quorum
                .store
                .state()
                .await?
                .membership
                .membership()
                .voter_ids()
                .collect::<Vec<_>>(),
            vec![1]
        );
    }

    let [member] = members;
    member.stop().await
}

fn checkpoint_provider(hash: watch::Receiver<B256>) -> Result<RootProvider<Optimism>> {
    let mut rpc = RpcModule::new(hash);
    rpc.register_method("eth_getBlockByNumber", |params, hash, _| {
        let (number, full): (String, bool) = params.parse()?;
        if number != "0x1" || full {
            return Ok::<_, ErrorObjectOwned>(None);
        }
        let mut block = Block::<B256> {
            transactions: BlockTransactions::Hashes(Vec::new()),
            ..Default::default()
        };
        block.header.hash = *hash.borrow();
        block.header.inner.number = 1;
        Ok(Some(block))
    })?;
    Ok(RootProvider::new(LocalEngine::client(
        rpc.into(),
        Duration::from_secs(1),
    )))
}

#[derive(Clone)]
struct CanonicalView {
    safe: BlockNumHash,
    latest: BlockNumHash,
    canonical: Vec<BlockNumHash>,
}

fn recovery_provider(view: watch::Receiver<CanonicalView>) -> Result<RootProvider<Optimism>> {
    recovery_provider_with_fault(view, RecoveryRead::Available)
}

fn recovery_provider_with_fault(
    view: watch::Receiver<CanonicalView>,
    fault: RecoveryRead,
) -> Result<RootProvider<Optimism>> {
    recovery_provider_with_read_control(view, watch::channel(fault).1)
}

fn recovery_provider_with_read_control(
    view: watch::Receiver<CanonicalView>,
    fault: watch::Receiver<RecoveryRead>,
) -> Result<RootProvider<Optimism>> {
    let mut rpc = RpcModule::new((view, fault));
    rpc.register_async_method("eth_getBlockByNumber", |params, context, _| async move {
        let (tag, full): (String, bool) = params.parse()?;
        assert!(!full);
        let (view, fault) = &*context;
        if tag == "safe" {
            let fault = *fault.borrow();
            match fault {
                RecoveryRead::Error => {
                    return Err(ErrorObjectOwned::owned(
                        -32603,
                        "local Engine unavailable",
                        None::<()>,
                    ));
                }
                RecoveryRead::Timeout => std::future::pending::<()>().await,
                RecoveryRead::Available => {}
            }
        }
        let view = view.borrow();
        let block = match tag.as_str() {
            "safe" => Some(view.safe),
            "latest" => Some(view.latest),
            number => {
                let number = u64::from_str_radix(number.trim_start_matches("0x"), 16).unwrap();
                view.canonical
                    .iter()
                    .find(|block| block.number == number)
                    .copied()
            }
        };
        Ok::<_, ErrorObjectOwned>(block.map(|point| {
            let mut block = Block::<B256> {
                transactions: BlockTransactions::Hashes(Vec::new()),
                ..Default::default()
            };
            block.header.hash = point.hash;
            block.header.inner.number = point.number;
            block
        }))
    })?;
    Ok(RootProvider::new(LocalEngine::client(
        rpc.into(),
        Duration::from_secs(1),
    )))
}

#[derive(Clone, Copy)]
enum RecoveryRead {
    Available,
    Error,
    Timeout,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_read_error_allows_a_ready_peer_to_take_over() -> Result<()> {
    ready_peer_takes_over(RecoveryRead::Error, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_read_timeout_allows_a_ready_peer_to_take_over() -> Result<()> {
    ready_peer_takes_over(RecoveryRead::Timeout, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replaying_a_rejected_recovery_head_allows_a_ready_peer_to_take_over() -> Result<()> {
    ready_peer_takes_over(RecoveryRead::Available, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn advancing_safe_head_on_recovery_only_writer_allows_a_ready_peer_to_take_over() -> Result<()>
{
    ready_peer_takes_over(RecoveryRead::Available, false).await
}

async fn ready_peer_takes_over(fault: RecoveryRead, reports_head: bool) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = certificates(directory.path())?;
    let genesis = BlockNumHash::new(0, GENESIS);
    let sealed = BlockNumHash::new(1, B256::repeat_byte(0x71));
    let checkpoint = BlockNumHash::new(1, B256::repeat_byte(0x72));
    let safe = BlockNumHash::new(2, B256::repeat_byte(0x73));
    let head = BlockNumHash::new(3, B256::repeat_byte(0x74));
    let mut members = Vec::new();
    for id in 1..=3 {
        members.push(Member::start(directory.path(), &config, id).await?);
    }
    let old_id = wait_for_leader(&members).await?;
    let writer = &members
        .iter()
        .find(|member| member.id() == old_id)
        .unwrap()
        .quorum;
    let stale = writer.lease().unwrap().fence;
    writer
        .seal(SealedPayload {
            number: sealed.number,
            hash: sealed.hash,
            parent: GENESIS,
            envelope: to_raw_value(&json!({"fixture": "discarded seal"}))?,
        })
        .await?;

    let view = CanonicalView {
        safe,
        latest: head,
        canonical: vec![genesis, checkpoint, safe, head],
    };
    for member in &members {
        let (_, observed) = watch::channel(view.clone());
        let provider = if member.id() == old_id {
            recovery_provider_with_fault(observed, fault)?
        } else {
            recovery_provider(observed)?
        };
        member.quorum.attach_execution(provider)?;
    }
    // Seed the durable checkpoint to exercise takeover after reconciliation has committed.
    let revision = writer
        .write(Command::RebaseUnsafe(RecoveryProof {
            revision: stale,
            tip: sealed,
            canonical: checkpoint,
            safe: checkpoint,
        }))
        .await?;
    for member in &members {
        member.quorum.report_execution_head(None);
    }
    let old_report = reports_head.then_some(match fault {
        RecoveryRead::Available => sealed.hash,
        RecoveryRead::Error | RecoveryRead::Timeout => head.hash,
    });
    let reports = tokio::spawn({
        let writer = writer.clone();
        async move {
            let mut cadence = interval(Duration::from_millis(20));
            loop {
                cadence.tick().await;
                writer.report_execution_head(old_report);
            }
        }
    });
    // The failed writer remains online and alone in trying to lead for at least one probe.
    tokio::time::sleep(QUORUM_DEADLINE + QUORUM_POLL * 2).await;
    for member in &members {
        if member.id() != old_id {
            member.quorum.report_execution_head(Some(head.hash));
        }
    }
    let result = wait_for_leader(&members).await;
    reports.abort();
    let new_id = result?;
    assert_ne!(new_id, old_id);
    assert!(writer.lease().is_none());
    let replacement = &members
        .iter()
        .find(|member| member.id() == new_id)
        .unwrap()
        .quorum;
    assert_eq!(
        replacement
            .store
            .recovery_history()
            .await?
            .recovery
            .unwrap()
            .revision,
        revision,
    );
    let next = SealedPayload {
        number: head.number + 1,
        hash: B256::repeat_byte(0x75),
        parent: head.hash,
        envelope: to_raw_value(&json!({"fixture": "replacement writer"}))?,
    };
    assert_eq!(
        replacement
            .write_entry(Command::Seal {
                fence: stale,
                payload: next.clone()
            })
            .await?
            .data,
        Applied::StaleFence,
    );
    replacement.seal(next).await?;
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[test]
fn delayed_rebase_cannot_replace_the_same_tip_under_a_new_fence() -> Result<()> {
    let first = openraft::CommittedLeaderId::new(1, 1);
    let second = openraft::CommittedLeaderId::new(2, 2);
    let old_fence = Position::new(first, 1);
    let new_fence = Position::new(second, 3);
    let tip = BlockNumHash::new(1, B256::repeat_byte(0x71));
    let derived = BlockNumHash::new(1, B256::repeat_byte(0x72));
    let mut fleet = FleetState::default();
    assert_eq!(
        fleet.apply(
            old_fence,
            Command::FenceAtHead {
                execution_head: GENESIS
            }
        ),
        Applied::Accepted
    );
    assert_eq!(
        fleet.apply(
            Position::new(first, 2),
            Command::Seal {
                fence: old_fence,
                payload: SealedPayload {
                    number: tip.number,
                    hash: tip.hash,
                    parent: GENESIS,
                    envelope: to_raw_value(&json!({"fixture": 1}))?
                },
            }
        ),
        Applied::Accepted
    );
    assert_eq!(
        fleet.apply(
            new_fence,
            Command::FenceAtHead {
                execution_head: tip.hash
            }
        ),
        Applied::Accepted
    );

    let mut proof = RecoveryProof {
        revision: old_fence,
        tip,
        canonical: derived,
        safe: derived,
    };
    assert_eq!(
        fleet.apply(Position::new(second, 4), Command::RebaseUnsafe(proof)),
        Applied::ExecutionBehind
    );
    assert_eq!(fleet.fence, Some(new_fence));
    assert_eq!(fleet.payloads.back().unwrap().point(), tip);
    proof.revision = new_fence;
    let committed = Position::new(second, 5);
    assert_eq!(
        fleet.apply(committed, Command::RebaseUnsafe(proof)),
        Applied::Accepted
    );
    assert!(fleet.fence.is_none());
    assert_eq!(
        fleet.apply(
            Position::new(second, 6),
            Command::FenceAtHead {
                execution_head: derived.hash
            }
        ),
        Applied::RecoveryRequired
    );
    let mut candidate = RecoveredFence {
        revision: old_fence,
        checkpoint: derived,
        execution_head: derived,
        verified_safe: None,
    };
    assert_eq!(
        fleet.apply(Position::new(second, 7), Command::FenceRecovered(candidate)),
        Applied::ExecutionBehind
    );
    candidate.revision = committed;
    let restart = Position::new(second, 8);
    assert_eq!(
        fleet.apply(restart, Command::FenceRecovered(candidate)),
        Applied::Accepted
    );
    assert_eq!(fleet.fence, Some(restart));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn derived_reorg_recovers_sequencing_after_writer_loss() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = certificates(directory.path())?;
    let genesis = BlockNumHash::new(0, GENESIS);
    let old_safe = BlockNumHash::new(1, B256::repeat_byte(0x41));
    let old_tip = BlockNumHash::new(2, B256::repeat_byte(0x42));
    let replacement = BlockNumHash::new(1, B256::repeat_byte(0x51));
    let next = BlockNumHash::new(2, B256::repeat_byte(0x52));
    let payload = |block: BlockNumHash, parent: BlockNumHash| -> Result<SealedPayload> {
        Ok(SealedPayload {
            number: block.number,
            hash: block.hash,
            parent: parent.hash,
            envelope: to_raw_value(&json!({"fixture": block.number}))?,
        })
    };
    let (observed, view) = watch::channel(CanonicalView {
        safe: genesis,
        latest: genesis,
        canonical: vec![genesis],
    });
    let mut members = Vec::new();
    for id in 1..=3 {
        let member = Member::start(directory.path(), &config, id).await?;
        member
            .quorum
            .attach_execution(recovery_provider(view.clone())?)?;
        members.push(member);
    }
    let id = wait_for_leader(&members).await?;
    let index = members.iter().position(|member| member.id() == id).unwrap();
    let writer = &members[index].quorum;
    let stale = writer.lease().unwrap().fence;
    writer.seal(payload(old_safe, genesis)?).await?;
    writer.seal(payload(old_tip, old_safe)?).await?;
    let pending = to_raw_value(&json!({"pendingNonce": 44}))?;
    let journal = writer.checkpoint(None, pending.clone()).await?;
    timeout(Duration::from_secs(4), async {
        loop {
            let mut applied = true;
            for member in &members {
                let state = member.quorum.store.state().await?.fleet;
                applied &= state
                    .batch
                    .is_some_and(|checkpoint| checkpoint.position == journal);
            }
            if applied {
                return Ok::<_, eyre::Report>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;

    observed.send_replace(CanonicalView {
        safe: genesis,
        latest: replacement,
        canonical: vec![genesis, replacement],
    });
    for member in &members {
        member.quorum.report_execution_head(None);
    }
    members.swap_remove(index).stop().await?;
    for member in &members {
        assert!(member.quorum.epoch().is_none());
        assert_eq!(
            member
                .quorum
                .store
                .state()
                .await?
                .fleet
                .payloads
                .back()
                .unwrap()
                .hash,
            old_tip.hash
        );
    }

    observed.send_replace(CanonicalView {
        safe: replacement,
        latest: replacement,
        canonical: vec![genesis, replacement],
    });
    timeout(Duration::from_secs(8), async {
        loop {
            let mut rebased = true;
            for member in &members {
                assert!(member.quorum.epoch().is_none());
                rebased &= member.quorum.store.state().await?.fleet.payloads.is_empty();
            }
            if rebased {
                return Ok::<_, eyre::Report>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .wrap_err("replicate derived safe recovery")??;
    for member in &members {
        member.quorum.report_execution_head(Some(replacement.hash));
    }
    let id = wait_for_leader(&members).await?;
    let writer = &members
        .iter()
        .find(|member| member.id() == id)
        .unwrap()
        .quorum;
    let (position, state) = writer
        .load_batch_checkpoint(writer.epoch().unwrap())
        .await?
        .unwrap();
    assert_eq!(position, journal);
    assert_eq!(state.get(), pending.get());
    assert_eq!(
        writer
            .write_entry(Command::Seal {
                fence: stale,
                payload: payload(next, replacement)?
            })
            .await?
            .data,
        Applied::StaleFence
    );
    assert_eq!(
        writer
            .write_entry(Command::Checkpoint {
                fence: stale,
                previous: Some(journal),
                journal: pending
            })
            .await?
            .data,
        Applied::StaleFence
    );
    writer.seal(payload(next, replacement)?).await?;
    assert_eq!(
        writer
            .store
            .state()
            .await?
            .fleet
            .payloads
            .back()
            .unwrap()
            .hash,
        next.hash
    );
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_safe_reorg_invalidates_a_recovery_fence_during_drain() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut config = certificates(directory.path())?;
    config.config["voters"] = json!([1]);
    let genesis = BlockNumHash::new(0, GENESIS);
    let original = BlockNumHash::new(1, B256::repeat_byte(0x61));
    let alternative = BlockNumHash::new(1, B256::repeat_byte(0x62));
    let newer = BlockNumHash::new(1, B256::repeat_byte(0x63));
    let next = BlockNumHash::new(2, B256::repeat_byte(0x64));
    let payload = |block: BlockNumHash, parent: BlockNumHash| -> Result<SealedPayload> {
        Ok(SealedPayload {
            number: block.number,
            hash: block.hash,
            parent: parent.hash,
            envelope: to_raw_value(&json!({"fixture": block.number}))?,
        })
    };
    let (observed, view) = watch::channel(CanonicalView {
        safe: genesis,
        latest: genesis,
        canonical: vec![genesis],
    });
    let members = [Member::start(directory.path(), &config, 1).await?];
    let writer = &members[0].quorum;
    writer.attach_execution(recovery_provider(view)?)?;
    wait_for_leader(&members).await?;
    writer.seal(payload(original, genesis)?).await?;
    observed.send_replace(CanonicalView {
        safe: genesis,
        latest: alternative,
        canonical: vec![genesis, alternative],
    });
    assert!(writer.seal(payload(next, alternative)?).await.is_err());
    assert!(writer.epoch().is_none());
    writer.try_recover_unsafe().await;
    assert_eq!(
        writer
            .store
            .state()
            .await?
            .fleet
            .payloads
            .back()
            .unwrap()
            .hash,
        original.hash
    );

    observed.send_replace(CanonicalView {
        safe: BlockNumHash::new(2, B256::repeat_byte(0x65)),
        latest: next,
        canonical: vec![genesis, original, next],
    });
    writer.try_recover_unsafe().await;
    assert!(!writer.execution.borrow().recovery_eligible);

    observed.send_replace(CanonicalView {
        safe: alternative,
        latest: alternative,
        canonical: vec![genesis, alternative],
    });
    timeout(Duration::from_secs(8), async {
        while writer
            .store
            .state()
            .await?
            .fleet
            .recovery
            .map(|base| base.safe)
            != Some(alternative)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, eyre::Report>(())
    })
    .await??;
    writer.report_execution_head(Some(alternative.hash));
    timeout(Duration::from_secs(4), async {
        loop {
            let state = writer.store.state().await?.fleet;
            assert!(writer.epoch().is_none());
            if state.recovery.and_then(|base| base.first_parent) == Some(alternative) {
                assert!(state.fence.is_some());
                return Ok::<_, eyre::Report>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    observed.send_replace(CanonicalView {
        safe: newer,
        latest: newer,
        canonical: vec![genesis, newer],
    });
    timeout(Duration::from_secs(8), async {
        while writer
            .store
            .state()
            .await?
            .fleet
            .recovery
            .map(|base| base.safe)
            != Some(newer)
        {
            assert!(writer.epoch().is_none());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, eyre::Report>(())
    })
    .await??;
    writer.report_execution_head(Some(newer.hash));
    wait_for_leader(&members).await?;
    let fence = writer.lease().unwrap().fence;
    assert_eq!(
        writer
            .write_entry(Command::Seal {
                fence,
                payload: payload(next, alternative)?
            })
            .await?
            .data,
        Applied::ConflictingPayload
    );
    writer.seal(payload(next, newer)?).await?;
    let [member] = members;
    member.stop().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_expansion_waits_for_both_checkpoints_and_settled_signing() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut config = certificates(root.path())?;
    config.config["peers"].as_object_mut().unwrap().remove("4");
    config.config["voters"] = json!([1]);
    config.config["admission_file"] = json!("roster.json");

    let leader = Member::start(root.path(), &config, 1).await?;
    wait_for_leader(std::slice::from_ref(&leader)).await?;
    let original_epoch = leader.quorum.epoch();
    let payload = SealedPayload {
        number: 1,
        hash: B256::repeat_byte(0x49),
        parent: GENESIS,
        envelope: to_raw_value(&json!({"fixture":"block"}))?,
    };
    leader.quorum.seal(payload.clone()).await?;
    leader.quorum.set_execution_head(Some(payload.hash));
    let journal = to_raw_value(&json!({"nonce":44,"signed":"0xcafe"}))?;
    let checkpoint = leader.quorum.checkpoint(None, journal.clone()).await?;

    let config_for = |id: u64| {
        let mut config = config.clone();
        config.config["peers"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == "1" || key == &id.to_string());
        config
    };
    let learner =
        Member::start_with_head(root.path(), &config_for(2), 2, Some(payload.hash)).await?;
    let lagging =
        Member::start_with_head(root.path(), &config_for(3), 3, Some(payload.hash)).await?;
    let (_good_tx, good) = watch::channel(payload.hash);
    let (lagging_tx, wrong) = watch::channel(GENESIS);
    learner
        .quorum
        .attach_execution(checkpoint_provider(good)?)?;
    lagging
        .quorum
        .attach_execution(checkpoint_provider(wrong)?)?;
    let members = [leader, learner, lagging];
    let leader = &members[0].quorum;
    let admission = leader.admission.as_ref().unwrap();
    let signing = leader.signing_work().await.unwrap();

    let roster = json!({"revision":1,"voters":[1,2,3],"peers":config.config["peers"]});
    let next = root.path().join("roster.next");
    fs::write(&next, serde_json::to_vec(&roster)?)?;
    fs::rename(next, root.path().join("roster.json"))?;

    timeout(Duration::from_secs(10), async {
        loop {
            let status = admission.status();
            if status["ready"] == json!([2])
                && status["waiting"]["3"] == "canonical execution checkpoint does not match"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .wrap_err("wait for the lagging learner to apply Raft state")?;
    assert_eq!(leader.local_status()["voters"], json!([1]));
    assert_eq!(leader.epoch(), original_epoch);

    lagging_tx.send_replace(payload.hash);
    timeout(Duration::from_secs(5), async {
        while admission.status()["phase"] != "waitingForWorkBoundary" {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .wrap_err("wait for both execution checkpoints")?;
    leader.work_boundary();
    assert!(leader.store.authorized_expansion().await?.is_none());
    assert_eq!(leader.local_status()["voters"], json!([1]));
    drop(signing);

    timeout(Duration::from_secs(8), async {
        loop {
            leader.work_boundary();
            if members
                .iter()
                .all(|member| member.quorum.local_status()["admission"]["phase"] == "expanded")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .wrap_err("wait for both learners to become voters")?;

    assert_eq!(leader.epoch(), original_epoch);
    for member in members {
        let status = member.quorum.local_status();
        assert_eq!(status["voters"], json!([1, 2, 3]));
        assert_eq!(status["joint"], false);
        let stored = member.quorum.store.state().await?.fleet.batch.unwrap();
        assert_eq!(stored.position, checkpoint);
        assert_eq!(stored.journal.get(), journal.get());
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_voter_recovers_its_sealed_head_and_pending_batch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut config = certificates(root.path())?;
    config.config["voters"] = json!([1]);
    let original = [Member::start(root.path(), &config, 1).await?];
    assert_eq!(wait_for_leader(&original).await?, 1);
    let payload = SealedPayload {
        number: 1,
        hash: B256::repeat_byte(0x49),
        parent: GENESIS,
        envelope: to_raw_value(&json!({"fixture": "block"}))?,
    };
    original[0].quorum.seal(payload.clone()).await?;
    let journal = to_raw_value(&json!({"nonce":44,"signed":"0xcafe"}))?;
    let checkpoint = original[0].quorum.checkpoint(None, journal.clone()).await?;
    let [member] = original;
    member.stop().await?;

    let restarted = [Member::start_with_head(root.path(), &config, 1, Some(payload.hash)).await?];
    assert_eq!(wait_for_leader(&restarted).await?, 1);
    let quorum = &restarted[0].quorum;
    let epoch = quorum
        .epoch()
        .ok_or_else(|| eyre!("restarted voter lost its lease"))?;
    let (position, restored) = quorum
        .load_batch_checkpoint(epoch)
        .await?
        .ok_or_else(|| eyre!("missing durable batch state"))?;
    assert_eq!(position, checkpoint);
    assert_eq!(restored.get(), journal.get());
    let state = quorum.store.state().await?;
    assert_eq!(
        state.fleet.payloads.back().map(|record| record.hash),
        Some(payload.hash)
    );
    assert_eq!(
        state
            .membership
            .membership()
            .voter_ids()
            .collect::<Vec<_>>(),
        vec![1]
    );
    let [member] = restarted;
    member.stop().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn majority_elects_persists_and_fences_batch_and_payload_state() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = certificates(root.path())?;
    let mut members = vec![Member::start(root.path(), &config, 1).await?];
    tokio::time::sleep(Duration::from_millis(1550)).await;
    assert!(members[0].quorum.lease().is_none());

    members.push(Member::start(root.path(), &config, 2).await?);
    members.push(Member::start(root.path(), &config, 3).await?);
    let id = wait_for_leader(&members).await?;
    let idx = members
        .iter()
        .position(|node| node.quorum.id == id)
        .ok_or_else(|| eyre!("missing leader"))?;
    let leader = &members[idx].quorum;
    let payload = SealedPayload {
        number: 1,
        hash: B256::repeat_byte(0x49),
        parent: GENESIS,
        envelope: to_raw_value(&json!({"fixture": "block"}))?,
    };
    leader.seal(payload.clone()).await?;
    let progress = to_raw_value(&json!({"nonce":44,"frame":"0x1234"}))?;
    let position = leader.checkpoint(None, progress.clone()).await?;
    assert!(leader.checkpoint(None, progress.clone()).await.is_err());
    let previous_fence = leader
        .lease()
        .ok_or_else(|| eyre!("leader lost lease"))?
        .fence;
    for member in &members {
        member.quorum.set_execution_head(Some(payload.hash));
    }
    members.swap_remove(idx).stop().await?;

    let new_id = wait_for_leader(&members).await?;
    assert_ne!(id, new_id);
    let leader = &members
        .iter()
        .find(|node| node.quorum.id == new_id)
        .ok_or_else(|| eyre!("missing replacement leader"))?
        .quorum;
    let restored = leader.store.state().await?.fleet;
    assert_eq!(
        restored.payloads.back().map(|record| record.hash),
        Some(payload.hash)
    );
    assert_eq!(
        restored
            .batch
            .as_ref()
            .map(|checkpoint| checkpoint.position),
        Some(position)
    );
    assert_eq!(
        restored
            .batch
            .as_ref()
            .map(|checkpoint| checkpoint.journal.get()),
        Some(progress.get())
    );
    assert!(
        leader
            .write(Command::Checkpoint {
                fence: previous_fence,
                previous: Some(position),
                journal: progress.clone()
            })
            .await
            .is_err()
    );
    leader.checkpoint(Some(position), progress).await?;

    let remaining = members
        .pop()
        .ok_or_else(|| eyre!("missing surviving member"))?;
    members
        .pop()
        .ok_or_else(|| eyre!("missing member to stop"))?
        .stop()
        .await?;
    tokio::time::sleep(LEASE_WINDOW + Duration::from_millis(350)).await;
    assert!(remaining.quorum.lease().is_none());
    assert!(remaining.quorum.seal(payload.clone()).await.is_err());
    members.push(remaining);
    members.push(Member::start_with_head(root.path(), &config, id, Some(payload.hash)).await?);
    let final_leader = wait_for_leader(&members).await?;
    let survivor = &members
        .iter()
        .find(|node| node.quorum.id == final_leader)
        .ok_or_else(|| eyre!("missing recovered leader"))?
        .quorum;
    assert_eq!(
        survivor
            .store
            .state()
            .await?
            .fleet
            .payloads
            .back()
            .map(|record| record.hash),
        Some(payload.hash)
    );
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn execution_lag_allows_voting_but_prevents_write_authority() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = certificates(root.path())?;
    let ready = Member::start(root.path(), &config, 1).await?;
    let standby = Member::start_with_head(root.path(), &config, 2, None).await?;
    let members = [ready, standby];

    assert_eq!(wait_for_leader(&members).await?, 1);
    let journal = to_raw_value(&json!({"nonce":44,"frame":"0xcafe"}))?;
    let position = members[0].quorum.checkpoint(None, journal).await?;
    let original_epoch = members[0].quorum.epoch();
    members[0].quorum.set_execution_head(None);
    members[0].quorum.set_execution_head(Some(GENESIS));
    assert!(original_epoch.is_some());
    assert!(members[0].quorum.epoch().is_none());
    assert_eq!(wait_for_leader(&members).await?, 1);
    assert_ne!(members[0].quorum.epoch(), original_epoch);

    let payload = SealedPayload {
        number: 1,
        hash: B256::repeat_byte(0x49),
        parent: GENESIS,
        envelope: to_raw_value(&json!({"fixture": "block"}))?,
    };
    members[0].quorum.seal(payload.clone()).await?;
    members[0].quorum.set_execution_head(None);
    assert!(members[0].quorum.epoch().is_none());
    tokio::time::sleep(TAKEOVER_DRAIN + LEASE_WINDOW).await;
    assert!(members.iter().all(|member| member.quorum.epoch().is_none()));

    let standby = &members[1].quorum;
    standby.set_execution_head(Some(GENESIS));
    timeout(Duration::from_secs(8), async {
        while standby.execution_ready() {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await?;
    assert!(standby.epoch().is_none());

    standby.set_execution_head(Some(payload.hash));
    assert_eq!(wait_for_leader(&members).await?, 2);
    let epoch = members[1]
        .quorum
        .epoch()
        .ok_or_else(|| eyre!("replacement lost its lease"))?;
    assert_eq!(
        members[1]
            .quorum
            .load_batch_checkpoint(epoch)
            .await?
            .map(|(position, _)| position),
        Some(position)
    );
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conflicting_execution_view_cannot_fence_or_replay_an_old_writer() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = certificates(root.path())?;
    let mut members = Vec::new();
    for id in 1..=3 {
        members.push(Member::start(root.path(), &config, id).await?);
    }
    let writer = wait_for_leader(&members).await?;
    let index = members
        .iter()
        .position(|member| member.quorum.id == writer)
        .unwrap();
    let leader = &members[index].quorum;
    let previous_fence = leader.lease().unwrap().fence;
    let committed = SealedPayload {
        number: 1,
        hash: B256::repeat_byte(0x49),
        parent: GENESIS,
        envelope: to_raw_value(&json!({"fixture": 1}))?,
    };
    leader.seal(committed.clone()).await?;
    let checkpoint = to_raw_value(&json!({"pendingNonce": 44}))?;
    let position = leader.checkpoint(None, checkpoint.clone()).await?;
    for member in &members {
        if member.id() != writer {
            member
                .quorum
                .raft
                .wait(Some(Duration::from_secs(4)))
                .applied_index_at_least(Some(position.index), "apply the seal and batch checkpoint")
                .await?;
            member.quorum.report_execution_head(None);
        }
    }
    members.swap_remove(index).stop().await?;

    let contradictory_head = B256::repeat_byte(0x50);
    // Let each survivor try to fence while the other can vote but cannot campaign.
    for member in &members {
        let quorum = &member.quorum;
        quorum.report_execution_head(Some(contradictory_head));
        let mut execution = quorum.execution.subscribe();
        timeout(
            Duration::from_secs(8),
            execution.wait_for(|state| state.recheck_after.is_some()),
        )
        .await
        .wrap_err_with(|| {
            format!(
                "voter {} did not reject the conflicting head: {}",
                quorum.id,
                *quorum.raft.metrics().borrow()
            )
        })??;
        assert!(members.iter().all(|member| member.quorum.lease().is_none()));
        quorum.report_execution_head(Some(contradictory_head));
        assert!(!quorum.execution_ready());
    }

    let replacement = &members[0];
    replacement
        .quorum
        .report_execution_head(Some(committed.hash));
    assert_eq!(wait_for_leader(&members).await?, replacement.id());
    let leader = &replacement.quorum;
    let next = SealedPayload {
        number: 2,
        hash: B256::repeat_byte(0x51),
        parent: committed.hash,
        envelope: to_raw_value(&json!({"fixture": 2}))?,
    };
    assert_eq!(
        leader
            .write_entry(Command::Seal {
                fence: previous_fence,
                payload: next.clone(),
            })
            .await?
            .data,
        Applied::StaleFence
    );
    assert_eq!(
        leader
            .write_entry(Command::Checkpoint {
                fence: previous_fence,
                previous: Some(position),
                journal: checkpoint.clone(),
            })
            .await?
            .data,
        Applied::StaleFence
    );

    let epoch = leader.epoch().unwrap();
    let (observed, restored) = leader.load_batch_checkpoint(epoch).await?.unwrap();
    assert_eq!(observed, position);
    assert_eq!(restored.get(), checkpoint.get());
    leader.seal(next.clone()).await?;
    let new_checkpoint = leader
        .checkpoint(Some(position), to_raw_value(&json!({"pendingNonce": 45}))?)
        .await?;
    timeout(Duration::from_secs(4), async {
        loop {
            let mut all_applied = true;
            for member in &members {
                let state = member.quorum.store.state().await?.fleet;
                all_applied &= state.payloads.back().map(|payload| payload.hash) == Some(next.hash)
                    && state.batch.map(|batch| batch.position) == Some(new_checkpoint);
            }
            if all_applied {
                return Ok::<_, eyre::Report>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_joins_with_a_distinct_identity_after_catchup() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = certificates(root.path())?;
    let mut members = Vec::new();
    for id in 1..=3 {
        members.push(Member::start(root.path(), &config, id).await?);
    }
    let leader = wait_for_leader(&members).await?;
    let removed = members
        .iter()
        .position(|node| node.quorum.id != leader)
        .ok_or_else(|| eyre!("missing voter to replace"))?;
    let old = members[removed].quorum.id;
    members.swap_remove(removed).stop().await?;
    let leader = &members
        .iter()
        .find(|node| node.quorum.id == leader)
        .ok_or_else(|| eyre!("missing membership leader"))?
        .quorum;
    let checkpoint = to_raw_value(&json!({"nonce":44,"frame":"0xcafe"}))?;
    let position = leader.checkpoint(None, checkpoint).await?;
    let replacement = Member::start(root.path(), &config, 4).await?;
    assert!(replacement.quorum.lease().is_none());
    let voters = leader.replace_voter(old, 4).await?;
    assert_eq!(voters.len(), 3);
    assert!(voters.contains(&4) && !voters.contains(&old));
    assert_eq!(leader.replace_voter(old, 4).await?, voters);
    let status = replacement.quorum.raft.metrics();
    timeout(Duration::from_secs(8), async {
        while status
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect::<Vec<_>>()
            != voters
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert_eq!(
        replacement
            .quorum
            .store
            .state()
            .await?
            .fleet
            .batch
            .map(|batch| batch.position),
        Some(position)
    );
    replacement.stop().await?;
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn survivors_break_a_split_vote_and_resume_with_one_lease() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = certificates(dir.path())?;
    let mut members = Vec::new();
    for id in 1..=3 {
        members.push(Member::start(dir.path(), &config, id).await?);
    }
    let old_id = wait_for_leader(&members).await?;
    let old_writer = &members
        .iter()
        .find(|member| member.id() == old_id)
        .unwrap()
        .quorum;
    let journal = old_writer
        .checkpoint(None, to_raw_value(&json!({"pendingNonce": 44}))?)
        .await?;
    let mut survivors = Vec::new();
    for member in members.iter().filter(|member| member.id() != old_id) {
        member
            .quorum
            .raft
            .wait(Some(Duration::from_secs(4)))
            .applied_index_at_least(
                Some(journal.index),
                "apply the original writer's checkpoint",
            )
            .await?;
        survivors.push(member.id());
    }
    for member in members {
        member.stop().await?;
    }
    let (a, a_runtime) = Member::prepare(dir.path(), &config, survivors[0]).await?;
    let (b, b_runtime) = Member::prepare(dir.path(), &config, survivors[1]).await?;

    // Both vote for themselves in the same term before either listener processes peer votes.
    let a_trigger = a.raft.trigger();
    let b_trigger = b.raft.trigger();
    tokio::try_join!(a_trigger.elect(), b_trigger.elect())?;
    let a_wait = a.raft.wait(Some(Duration::from_secs(2)));
    let b_wait = b.raft.wait(Some(Duration::from_secs(2)));
    let (a_vote, b_vote) = tokio::try_join!(
        a_wait.state(openraft::ServerState::Candidate, "first split vote"),
        b_wait.state(openraft::ServerState::Candidate, "second split vote"),
    )?;
    assert_eq!(a_vote.current_term, b_vote.current_term);
    assert!(!a_vote.vote.committed && !b_vote.vote.committed);
    assert_ne!(a_vote.vote, b_vote.vote);

    let members = [Member::run(a, a_runtime), Member::run(b, b_runtime)];
    for member in &members {
        timeout(
            Duration::from_secs(2),
            member
                .quorum
                .execution
                .subscribe()
                .wait_for(|state| state.election_backoff),
        )
        .await??;
        member.quorum.report_execution_head(Some(GENESIS));
    }
    let winner = wait_for_leader(&members).await?;
    let quorum = &members
        .iter()
        .find(|member| member.id() == winner)
        .unwrap()
        .quorum;
    let lease = quorum.lease().unwrap();
    assert!(lease.leadership.term > a_vote.current_term);
    assert_eq!(
        quorum
            .load_batch_checkpoint(lease.fence.index)
            .await?
            .map(|(position, _)| position),
        Some(journal),
    );
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn derived_reset_to_unchanged_safe_rebases_matching_sealed_tip() -> Result<()> {
    recover_unchanged_safe_reset(2, ResetOutcome::Rebase).await
}

#[tokio::test]
async fn derived_reset_below_retained_history_rebases_matching_sealed_tip() -> Result<()> {
    recover_unchanged_safe_reset(MAX_PAYLOAD_HISTORY as u64 + 2, ResetOutcome::Rebase).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leader_commits_witnessed_reset_before_handover() -> Result<()> {
    check_witnessed_reset_handover(ResetHandover::Commit).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leader_yields_when_engine_restores_the_witnessed_tip() -> Result<()> {
    check_witnessed_reset_handover(ResetHandover::Restored).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leader_retries_witnessed_reset_after_engine_timeouts() -> Result<()> {
    check_witnessed_reset_handover(ResetHandover::Retry).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn former_leader_services_its_pending_local_reset_after_handover() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = certificates(dir.path())?;
    let mut members = Vec::new();
    for id in 1..=3 {
        members.push(Member::start(dir.path(), &config, id).await?);
    }
    let leader = wait_for_leader(&members).await?;
    let writer = &members
        .iter()
        .find(|member| member.id() == leader)
        .unwrap()
        .quorum;
    let term = writer.local_term().unwrap();

    // Pause before the sequencer can request the reset and let the other voters elect.
    writer.hold_for_engine_reset(Some(term));
    writer.raft.runtime_config().heartbeat(false);
    assert!(writer.unsafe_replay_blocked());
    assert!(writer.epoch().is_none());
    assert_ne!(wait_for_leader(&members).await?, leader);
    timeout(Duration::from_secs(4), async {
        loop {
            if writer.local_term().is_none()
                && writer.execution.borrow().reset_commit_term.is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;

    assert!(
        writer.needs_engine_reset(),
        "the standby must finish its local reset"
    );
    assert_eq!(writer.prepare_engine_reset().await?, None);
    assert!(writer.unsafe_replay_blocked());
    writer.complete_local_engine_reset();
    assert!(!writer.needs_engine_reset());
    assert!(!writer.unsafe_replay_blocked());
    writer.report_execution_head(Some(GENESIS));
    assert!(writer.execution_ready());
    assert!(writer.epoch().is_none());
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_reset_barrier_survives_leader_loss_and_resumes_from_safe() -> Result<()> {
    check_reset_barrier_handover(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_reset_barrier_allows_handover_after_engine_failure() -> Result<()> {
    check_reset_barrier_handover(false).await
}

async fn check_reset_barrier_handover(fail_stop: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = certificates(dir.path())?;
    let mut members = Vec::new();
    for id in 1..=3 {
        members.push(Member::start(dir.path(), &config, id).await?);
    }
    let leader = wait_for_leader(&members).await?;
    let index = members
        .iter()
        .position(|member| member.id() == leader)
        .unwrap();
    let writer = &members[index].quorum;
    let old_fence = writer.lease().unwrap().fence;
    let safe = BlockNumHash::new(0, GENESIS);
    let discarded = BlockNumHash::new(1, B256::repeat_byte(0x71));
    let descendant = BlockNumHash::new(2, B256::repeat_byte(0x72));
    let payload = |block: BlockNumHash, parent: BlockNumHash| -> Result<SealedPayload> {
        Ok(SealedPayload {
            number: block.number,
            hash: block.hash,
            parent: parent.hash,
            envelope: to_raw_value(&json!({"fixture": block.number}))?,
        })
    };
    writer.seal(payload(discarded, safe)?).await?;
    writer.seal(payload(descendant, discarded)?).await?;
    let journal = writer
        .checkpoint(None, to_raw_value(&json!({"pendingNonce": 42}))?)
        .await?;
    let stale = CanonicalView {
        safe,
        latest: descendant,
        canonical: vec![safe, discarded, descendant],
    };
    let mut views = BTreeMap::new();
    for member in &members {
        if member.id() != leader {
            let (view, receiver) = watch::channel(stale.clone());
            member
                .quorum
                .attach_execution(recovery_provider(receiver)?)?;
            member.quorum.report_execution_head(Some(descendant.hash));
            views.insert(member.id(), view);
        }
    }
    let revision = writer.prepare_engine_reset().await?.unwrap();
    assert_eq!(writer.prepare_engine_reset().await?, Some(revision));
    assert!(writer.epoch().is_none());
    assert_eq!(
        writer
            .write_entry(Command::Seal {
                fence: old_fence,
                payload: payload(BlockNumHash::new(3, B256::repeat_byte(0x74)), descendant)?,
            })
            .await?
            .data,
        Applied::StaleFence
    );
    for member in &members {
        member
            .quorum
            .raft
            .wait(Some(Duration::from_secs(4)))
            .applied_index_at_least(Some(revision), "apply the reset barrier")
            .await?;
    }
    if fail_stop {
        members.swap_remove(index).stop().await?;
    } else {
        writer.defer_engine_reset();
        assert!(writer.epoch().is_none());
        assert!(!writer.needs_engine_reset());
    }

    let recovering = timeout(Duration::from_secs(8), async {
        loop {
            assert!(members.iter().all(|member| member.quorum.epoch().is_none()));
            if let Some(member) = members
                .iter()
                .find(|member| member.quorum.needs_engine_reset())
            {
                return member.id();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let successor = &members
        .iter()
        .find(|member| member.id() == recovering)
        .unwrap()
        .quorum;
    assert_eq!(successor.prepare_engine_reset().await?, Some(revision));
    assert!(successor.recover_unsafe_payloads().await.is_err());
    assert!(
        successor
            .proposed_recovery_fence(descendant.hash)
            .await?
            .is_none()
    );

    views[&recovering].send_replace(CanonicalView {
        safe,
        latest: safe,
        canonical: vec![safe],
    });
    successor.complete_engine_reset(revision, safe).await?;
    let checkpoint = successor.store.recovery_history().await?.recovery.unwrap();
    let standby = members
        .iter()
        .find(|member| member.id() != leader && member.id() != recovering)
        .unwrap();
    standby
        .quorum
        .raft
        .wait(Some(Duration::from_secs(4)))
        .applied_index_at_least(
            Some(checkpoint.revision.index),
            "apply the recovered checkpoint",
        )
        .await?;
    assert!(
        standby
            .quorum
            .proposed_recovery_fence(descendant.hash)
            .await?
            .is_none()
    );
    views[&standby.id()].send_replace(CanonicalView {
        safe,
        latest: discarded,
        canonical: vec![safe, discarded],
    });
    assert!(
        standby
            .quorum
            .proposed_recovery_fence(discarded.hash)
            .await?
            .is_none()
    );
    assert_eq!(wait_for_leader(&members).await?, recovering);
    assert_eq!(
        successor
            .load_batch_checkpoint(successor.epoch().unwrap())
            .await?
            .unwrap()
            .0,
        journal
    );
    let replacement = BlockNumHash::new(1, B256::repeat_byte(0x73));
    successor.seal(payload(replacement, safe)?).await?;
    assert_eq!(
        successor.store.recovery_history().await?.payloads,
        [replacement]
    );
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResetHandover {
    Commit,
    Restored,
    Retry,
}

async fn check_witnessed_reset_handover(outcome: ResetHandover) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = certificates(dir.path())?;
    let mut members = Vec::new();
    for id in 1..=3 {
        members.push(Member::start(dir.path(), &config, id).await?);
    }
    let leader = wait_for_leader(&members).await?;
    let writer = &members
        .iter()
        .find(|member| member.id() == leader)
        .unwrap()
        .quorum;
    let fence = writer.lease().unwrap().fence;
    let safe = BlockNumHash::new(0, GENESIS);
    let tip = BlockNumHash::new(1, B256::repeat_byte(0x71));
    writer
        .seal(SealedPayload {
            number: tip.number,
            hash: tip.hash,
            parent: GENESIS,
            envelope: to_raw_value(&json!({"fixture": tip.number}))?,
        })
        .await?;
    for member in &members {
        timeout(Duration::from_secs(4), async {
            while member
                .quorum
                .store
                .recovery_history()
                .await?
                .payloads
                .last()
                != Some(&tip)
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, eyre::Report>(())
        })
        .await??;
        member.quorum.report_execution_head(Some(tip.hash));
    }
    let (observed, view) = watch::channel(CanonicalView {
        safe,
        latest: tip,
        canonical: vec![safe, tip],
    });
    let (read_mode, fault) = watch::channel(if outcome == ResetHandover::Retry {
        RecoveryRead::Timeout
    } else {
        RecoveryRead::Available
    });
    writer.attach_execution(recovery_provider_with_read_control(view, fault)?)?;
    let revision = writer.unsafe_reset_revision(tip).await.unwrap();
    if outcome != ResetHandover::Restored {
        observed.send_replace(CanonicalView {
            safe,
            latest: safe,
            canonical: vec![safe],
        });
    }
    writer.report_unsafe_reset(revision, tip, safe);
    assert!(writer.epoch().is_none());

    if outcome == ResetHandover::Retry {
        let mut execution = writer.execution.subscribe();
        let mut last_attempt = execution.borrow_and_update().recheck_after;
        for retry in 0..2 {
            let state = *timeout(
                Duration::from_secs(4),
                execution.wait_for(|state| state.recheck_after > last_attempt),
            )
            .await
            .wrap_err("recovery should schedule a retry while the witness is unresolved")??;
            assert_eq!(state.reset_commit_term, Some(fence.leader_id.term));
            assert!(state.unsafe_reset.is_some());
            assert_eq!(writer.local_term(), Some(fence.leader_id.term));
            assert!(members.iter().all(|member| member.quorum.epoch().is_none()));
            last_attempt = state.recheck_after;
            if retry == 0 {
                observed.send_replace(CanonicalView {
                    safe,
                    latest: safe,
                    canonical: vec![],
                });
                read_mode.send_replace(RecoveryRead::Available);
            }
        }
        observed.send_replace(CanonicalView {
            safe,
            latest: safe,
            canonical: vec![safe],
        });
    }

    if outcome != ResetHandover::Restored {
        assert!(writer.unsafe_replay_blocked());
        for member in &members {
            let checkpoint = timeout(Duration::from_secs(8), async {
                loop {
                    if let Some(checkpoint) = member.quorum.store.recovery_history().await?.recovery
                    {
                        return Ok::<_, eyre::Report>(checkpoint);
                    }
                    assert!(
                        member.quorum.epoch().is_none(),
                        "lease issued before reset committed"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .wrap_err("witnessed reset should reach every voter before handover")??;
            assert_eq!(checkpoint.revision.leader_id, fence.leader_id);
            assert_eq!(checkpoint.safe, safe);
        }
    } else {
        let successor = wait_for_leader(&members).await?;
        assert_ne!(successor, leader);
        let quorum = &members
            .iter()
            .find(|member| member.id() == successor)
            .unwrap()
            .quorum;
        let history = quorum.store.recovery_history().await?;
        assert!(history.recovery.is_none());
        assert_eq!(history.payloads.last(), Some(&tip));
        assert!(!writer.unsafe_replay_blocked());
    }
    for member in members {
        member.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn same_tip_fence_change_requires_a_fresh_reset_proof() -> Result<()> {
    recover_unchanged_safe_reset(2, ResetOutcome::NewFence).await
}

#[tokio::test]
async fn safe_catching_the_sealed_tip_clears_a_pending_reset() -> Result<()> {
    recover_unchanged_safe_reset(2, ResetOutcome::TipSafe).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResetOutcome {
    Rebase,
    NewFence,
    TipSafe,
}

async fn recover_unchanged_safe_reset(tip_height: u64, outcome: ResetOutcome) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = certificates(dir.path())?;
    config.config["voters"] = json!([1]);
    let members = [Member::start(dir.path(), &config, 1).await?];
    let quorum = &members[0].quorum;
    wait_for_leader(&members).await?;
    let old_fence = quorum.lease().unwrap().fence;
    let canonical = |number| BlockNumHash::new(number, B256::repeat_byte(0x80 + number as u8));
    let payload = |block: BlockNumHash, parent: B256| -> Result<SealedPayload> {
        Ok(SealedPayload {
            number: block.number,
            hash: block.hash,
            parent,
            envelope: to_raw_value(&json!({"fixture": block.number}))?,
        })
    };
    let mut previous = GENESIS;
    for number in 1..=tip_height {
        let block = canonical(number);
        quorum.seal(payload(block, previous)?).await?;
        previous = block.hash;
    }
    let pending = to_raw_value(&json!({"pendingNonce": 44}))?;
    let journal = quorum.checkpoint(None, pending.clone()).await?;
    let tip = canonical(tip_height);
    let revision = quorum.unsafe_reset_revision(tip).await.unwrap();
    assert_eq!(revision, old_fence.index);
    assert_eq!(
        quorum
            .unsafe_reset_revision(canonical(tip_height - 1))
            .await,
        Some(revision)
    );
    assert_eq!(
        quorum
            .unsafe_reset_revision(BlockNumHash::new(tip_height, B256::repeat_byte(0x44)))
            .await,
        None
    );
    if outcome == ResetOutcome::NewFence {
        quorum
            .write(Command::FenceAtHead {
                execution_head: tip.hash,
            })
            .await?;
    }
    let safe = canonical(1);
    if outcome == ResetOutcome::NewFence {
        assert_eq!(
            quorum
                .write_entry(Command::ResetUnsafe(ResetProof {
                    revision: old_fence,
                    tip,
                    safe,
                }))
                .await?
                .data,
            Applied::ExecutionBehind,
        );
    }
    let (observed, current) = watch::channel(CanonicalView {
        safe,
        latest: safe,
        canonical: vec![BlockNumHash::new(0, GENESIS), safe],
    });
    quorum.attach_execution(recovery_provider(current)?)?;
    quorum.report_execution_head(None);
    quorum.try_recover_unsafe().await;
    let before = quorum.store.recovery_history().await?;
    assert_eq!(before.payloads.last(), Some(&tip));
    assert_eq!(before.payloads.contains(&safe), tip_height == 2);
    assert!(
        before.recovery.is_none(),
        "ordinary replay lag cannot clear the sealed tip"
    );

    if tip_height > MAX_PAYLOAD_HISTORY as u64 {
        // A second checked reset can arrive before the first one is committed.
        let intermediate = canonical(2);
        observed.send_replace(CanonicalView {
            safe,
            latest: intermediate,
            canonical: vec![safe, intermediate],
        });
        quorum.report_unsafe_reset(revision, tip, intermediate);
        assert_eq!(
            quorum.unsafe_reset_revision(intermediate).await,
            Some(revision)
        );
        observed.send_replace(CanonicalView {
            safe,
            latest: safe,
            canonical: vec![safe],
        });
        quorum.report_unsafe_reset(revision, intermediate, safe);
    } else {
        quorum.report_unsafe_reset(revision, tip, safe);
    }
    assert!(quorum.epoch().is_none());
    assert!(
        quorum
            .recover_unsafe_payloads()
            .await
            .unwrap_err()
            .to_string()
            .contains("waiting for committed unsafe reset")
    );
    if outcome == ResetOutcome::TipSafe {
        observed.send_replace(CanonicalView {
            safe: tip,
            latest: tip,
            canonical: vec![safe, tip],
        });
    }
    quorum.try_recover_unsafe().await;
    let after = quorum.store.recovery_history().await?;
    let resume_from = if outcome == ResetOutcome::TipSafe {
        assert_eq!(after.payloads.last(), Some(&tip));
        assert!(after.recovery.is_none());
        assert!(!quorum.unsafe_replay_blocked());
        tip
    } else {
        assert!(after.payloads.is_empty());
        assert_eq!(after.recovery.unwrap().safe, safe);
        safe
    };
    quorum.report_execution_head(Some(resume_from.hash));
    wait_for_leader(&members).await?;
    let epoch = quorum.epoch().unwrap();
    let (position, snapshot) = quorum.load_batch_checkpoint(epoch).await?.unwrap();
    assert_eq!(position, journal);
    assert_eq!(snapshot.get(), pending.get());
    let next = payload(
        BlockNumHash::new(resume_from.number + 1, B256::repeat_byte(0x66)),
        resume_from.hash,
    )?;
    assert_eq!(
        quorum
            .write_entry(Command::Seal {
                fence: old_fence,
                payload: next.clone()
            })
            .await?
            .data,
        Applied::StaleFence,
    );
    quorum.seal(next).await?;
    let [member] = members;
    member.stop().await?;
    Ok(())
}
