use std::{fs, path::Path};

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

const GENESIS: B256 = B256::repeat_byte(0x31);

pub(crate) struct Member {
    pub(crate) quorum: Quorum,
    stop: CancellationToken,
    runtime: JoinHandle<Result<()>>,
}

impl Member {
    pub(crate) fn id(&self) -> u64 {
        self.quorum.id
    }

    pub(crate) async fn start(root: &Path, config: &Value, id: u64) -> Result<Self> {
        Self::start_with_head(root, config, id, Some(GENESIS)).await
    }

    async fn start_with_head(
        root: &Path,
        config: &Value,
        id: u64,
        head: Option<B256>,
    ) -> Result<Self> {
        let mut config = config.clone();
        config["id"] = id.into();
        config["listen"] = config["peers"][id.to_string()]["address"].clone();
        config["private_key"] = format!("node-{id}.key").into();
        config["state_directory"] = format!("state-{id}").into();
        let (quorum, runtime) =
            Quorum::prepare(serde_json::from_value(config)?, root, B256::repeat_byte(3)).await?;
        quorum.set_execution_head(head);
        let stop = CancellationToken::new();
        let task = tokio::spawn(runtime.run(stop.clone()));
        Ok(Self {
            quorum,
            stop,
            runtime: task,
        })
    }

    pub(crate) async fn stop(self) -> Result<()> {
        self.stop.cancel();
        self.runtime.await??;
        Ok(())
    }
}

pub(crate) fn certificates(root: &Path) -> Result<Value> {
    let mut ca = CertificateParams::new(Vec::new())?;
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let ca_key = KeyPair::generate()?;
    fs::write(root.join("ca.pem"), ca.self_signed(&ca_key)?.pem())?;
    let issuer = Issuer::new(ca, ca_key);
    let mut peers = serde_json::Map::new();
    let mut ports = Vec::new();
    for id in 1..=4 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        ports.push(listener);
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
    Ok(json!({"peers":peers,"voters":[1,2,3],"ca":"ca.pem"}))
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
    .wrap_err("wait for fenced Raft leader")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_roster_rejects_stale_and_conflicting_revisions_without_fencing_writer() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let mut config = certificates(root.path())?;
    config["voters"] = json!([1]);
    config["admission_file"] = json!("roster.json");
    let peers = config["peers"].clone();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_expansion_waits_for_both_checkpoints_and_settled_signing() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut config = certificates(root.path())?;
    config["peers"].as_object_mut().unwrap().remove("4");
    config["voters"] = json!([1]);
    config["admission_file"] = json!("roster.json");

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
        config["peers"]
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

    let roster = json!({"revision":1,"voters":[1,2,3],"peers":config["peers"]});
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
    config["voters"] = json!([1]);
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
    let contradictory_head = B256::repeat_byte(0x50);
    for member in &members {
        member.quorum.set_execution_head(Some(contradictory_head));
    }
    members.swap_remove(index).stop().await?;

    timeout(Duration::from_secs(8), async {
        while members.iter().all(|member| member.quorum.execution_ready()) {
            assert!(members.iter().all(|member| member.quorum.lease().is_none()));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert!(members.iter().all(|member| member.quorum.lease().is_none()));

    for member in &members {
        member.quorum.set_execution_head(Some(committed.hash));
    }
    let writer = wait_for_leader(&members).await?;
    let leader = &members
        .iter()
        .find(|member| member.quorum.id == writer)
        .unwrap()
        .quorum;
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
