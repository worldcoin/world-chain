use std::{collections::BTreeMap, fs, sync::Mutex};

use alloy_primitives::{Bytes, U256};
use alloy_rpc_types_eth::{Block, BlockTransactions};
use jsonrpsee::{RpcModule, server::ServerHandle, types::ErrorObjectOwned};
use kona_protocol::L1BlockInfoBedrock;
use serde_json::{Value, json};
use world_chain_node::engine_transport::LocalEngine;
use world_chain_signer::config::{ConnectionConfig, TlsFiles};

use super::*;

fn at(number: u64) -> BlockNumHash {
    BlockNumHash::new(number, B256::repeat_byte(number as u8))
}

fn channel_after(parent: BlockNumHash) -> ActiveChannel {
    ActiveChannel {
        parent,
        blocks: vec![at(parent.number + 1)],
        first_epoch: 7,
        frames: vec![Bytes::from_static(&[1])],
        included: Vec::new(),
        replay: VecDeque::new(),
        pending: None,
        abandoned: false,
    }
}

fn attempt(nonce: u64) -> PendingTransaction {
    PendingTransaction {
        nonce,
        attempts: vec![journal::Attempt {
            hash: at(nonce).hash,
            wire: Bytes::from_static(&[1]),
            signed_at: 20,
            cancellation: false,
        }],
    }
}

fn header(block: BlockNumHash) -> Block<B256> {
    let mut result = Block::<B256> {
        transactions: BlockTransactions::Hashes(Vec::new()),
        ..Default::default()
    };
    result.header.hash = block.hash;
    result.header.inner.number = block.number;
    result.header.inner.parent_hash = at(block.number - 1).hash;
    result.header.inner.timestamp = block.number * 2;
    result
}

fn receipt(nonce: u64) -> Value {
    json!({
        "type": "0x2", "status": "0x1", "transactionHash": at(nonce).hash,
        "blockNumber": "0x55", "blockHash": at(85).hash, "transactionIndex": "0x0",
        "to": Address::repeat_byte(3), "from": Address::repeat_byte(4), "contractAddress": null,
        "gasUsed": "0x5208", "effectiveGasPrice": "0x1", "cumulativeGasUsed": "0x5208",
        "logs": [], "logsBloom": alloy_primitives::Bloom::ZERO,
    })
}

#[derive(Default)]
struct Chain {
    hashes: BTreeMap<u64, B256>,
    receipts: BTreeMap<B256, Value>,
    requests: Vec<B256>,
    full_blocks: Vec<u64>,
    unavailable_receipt: Option<B256>,
    latest: u64,
    safe: u64,
    finalized: u64,
}

type FixtureChain = Arc<Mutex<Chain>>;

fn rpc_module(chain: FixtureChain) -> Result<RpcModule<FixtureChain>> {
    let mut module = RpcModule::new(chain);
    module.register_method("eth_getBlockByNumber", |params, chain, _| {
        let (height, full): (String, bool) = params.parse()?;
        let mut chain = chain.lock().unwrap();
        let number = match height.as_str() {
            "latest" => chain.latest,
            "safe" => chain.safe,
            "finalized" => chain.finalized,
            height => u64::from_str_radix(height.trim_start_matches("0x"), 16).unwrap(),
        };
        let hash = chain
            .hashes
            .get(&number)
            .copied()
            .unwrap_or(at(number).hash);
        let mut block = header(BlockNumHash::new(number, hash));
        if let Some(parent) = chain.hashes.get(&(number - 1)) {
            block.header.inner.parent_hash = *parent;
        }
        let mut block = serde_json::to_value(block).unwrap();
        if full {
            chain.full_blocks.push(number);
            let mut input = L1BlockInfoBedrock::default().encode_calldata().to_vec();
            input[4..36].copy_from_slice(&U256::from(89).to_be_bytes::<32>());
            block["transactions"] = json!([{
                "type": "0x7e", "hash": at(99).hash, "sourceHash": at(98).hash,
                "from": Address::repeat_byte(1), "to": Address::repeat_byte(2),
                "value": "0x0", "mint": "0x0", "gas": "0xf4240", "gasPrice": "0x0",
                "isSystemTx": false, "input": Bytes::from(input), "nonce": "0x0",
            }]);
        }
        Ok::<_, ErrorObjectOwned>(block)
    })?;
    module.register_method("eth_getTransactionReceipt", |params, chain, _| {
        let (hash,): (B256,) = params.parse()?;
        let mut chain = chain.lock().unwrap();
        chain.requests.push(hash);
        if chain.unavailable_receipt == Some(hash) {
            return Err(ErrorObjectOwned::owned(
                -32000,
                "fixture unavailable",
                None::<()>,
            ));
        }
        Ok(chain.receipts.get(&hash).cloned())
    })?;
    module.register_method("eth_getTransactionCount", |_, _, _| "0x2a")?;
    module.register_method("eth_call", |_, _, _| {
        format!("0x{}{}", "00".repeat(12), "04".repeat(20))
    })?;
    Ok(module)
}

async fn l1_provider(chain: FixtureChain) -> Result<(RootProvider, ServerHandle)> {
    let server = jsonrpsee::server::Server::builder()
        .build("127.0.0.1:0")
        .await?;
    let url = format!("http://{}/", server.local_addr()?).parse()?;
    Ok((
        RootProvider::new_http(url),
        server.start(rpc_module(chain)?),
    ))
}

fn batcher(path: &Path, l1: RootProvider, l2: FixtureChain) -> Result<Batcher> {
    let identity = Identity {
        l1_chain_id: 23,
        l2_chain_id: 24,
        l2_genesis: at(1).hash,
        inbox: Address::repeat_byte(3),
        sender: Address::repeat_byte(4),
        da: DataAvailability::Calldata,
    };
    let journal = Journal::open(path)?;
    let fixture = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let cert = path.join("fixture.pem");
    let key = path.join("fixture.key");
    fs::write(&cert, fixture.cert.pem())?;
    fs::write(&key, fixture.signing_key.serialize_pem())?;
    let signer = BatcherSigner::new(BatcherSignerConfig {
        expected_address: identity.sender,
        connection: ConnectionConfig {
            endpoint: "https://localhost/".parse()?,
            tls: TlsFiles {
                ca: cert.clone(),
                certificate: cert,
                private_key: key,
            },
            transport: Default::default(),
        },
    })?;
    let (pause, _) = watch::channel(false);
    Ok(Batcher {
        journal,
        quorum: None,
        epoch: None,
        checkpoint: None,
        identity,
        l1,
        l2: RootProvider::new(LocalEngine::client(
            rpc_module(l2)?.into(),
            Duration::from_secs(1),
        )),
        rollup: Arc::new(RollupConfig {
            block_time: 2,
            seq_window_size: 8,
            ..Default::default()
        }),
        signer,
        pause,
        max_backlog: 64,
        fee_ceiling: 1,
        state: None,
        observed_l1: None,
        last_broadcast: None,
    })
}

#[tokio::test]
async fn obsolete_suffix_settles_known_nonces_in_order_across_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let l1 = FixtureChain::default();
    let l2 = FixtureChain::default();
    {
        let mut chain = l1.lock().unwrap();
        chain.receipts.insert(at(40).hash, receipt(40));
        chain.unavailable_receipt = Some(at(41).hash);
    }
    let (provider, _server) = l1_provider(l1.clone()).await?;
    let mut service = batcher(dir.path(), provider.clone(), l2.clone())?;
    let mut state = State::new(service.identity.clone(), at(1));
    let mut first = channel_after(at(1));
    first.replay.push_back(attempt(40));
    state.active = Some(first);
    let mut second = channel_after(at(2));
    second.replay.push_back(attempt(41));
    state.recovering.push_back(second);
    service.save(&state).await?;

    let error = service.discard_obsolete(&mut state).await.unwrap_err();
    assert!(
        error.to_string().contains("read batch receipt failed"),
        "{error}"
    );
    assert_eq!(l1.lock().unwrap().requests, [at(40).hash, at(41).hash]);
    drop(service);
    {
        let mut chain = l1.lock().unwrap();
        chain.receipts.insert(at(41).hash, receipt(41));
        chain.unavailable_receipt = None;
    }
    let mut service = batcher(dir.path(), provider, l2)?;
    let mut persisted = service.journal.load(&service.identity)?.unwrap();
    assert!(persisted.active.as_ref().unwrap().abandoned);
    assert!(persisted.recovering[0].abandoned);
    assert_eq!(persisted.recovering[0].pending.as_ref().unwrap().nonce, 41);
    assert!(service.discard_obsolete(&mut persisted).await?);
    assert!(service.journal.load(&service.identity)?.unwrap().is_idle());
    assert_eq!(
        l1.lock().unwrap().requests,
        [at(40).hash, at(41).hash, at(41).hash]
    );
    assert!(
        service
            .reconcile(&mut persisted, at(90), at(85), at(3), at(4))
            .await?
    );
    let next = service
        .build_channel(persisted.published(), at(4), at(90))
        .await?;
    assert_eq!(next.blocks, [at(4)]);
    assert_eq!(next.parent, at(3));
    Ok(())
}

#[tokio::test]
async fn l1_reorg_restores_all_channels_and_replays_nonces_before_rebuilding() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let l1 = FixtureChain::default();
    let l2 = FixtureChain::default();
    let (provider, _server) = l1_provider(l1.clone()).await?;
    let mut service = batcher(dir.path(), provider, l2)?;
    let orphan = BlockNumHash::new(85, B256::repeat_byte(0x99));
    let mut state = State::new(service.identity.clone(), at(1));
    for (height, nonce) in [(1, 40), (2, 41)] {
        let mut channel = channel_after(at(height));
        channel.included.push(IncludedFrame {
            block: orphan,
            transaction: attempt(nonce),
        });
        state.completed.push(channel);
    }
    service.save(&state).await?;
    assert!(
        service
            .reconcile(&mut state, at(90), at(84), at(1), at(4))
            .await?
    );
    let saved = service.journal.load(&service.identity)?.unwrap();
    assert!(saved.completed.is_empty());
    assert_eq!(
        saved
            .recovering
            .iter()
            .map(|channel| channel.replay[0].nonce)
            .collect::<Vec<_>>(),
        [40, 41]
    );

    {
        let mut chain = l1.lock().unwrap();
        chain.receipts.insert(at(40).hash, receipt(40));
        chain.receipts.insert(at(41).hash, receipt(41));
    }
    assert!(service.discard_obsolete(&mut state).await?);
    assert_eq!(l1.lock().unwrap().requests, [at(40).hash, at(41).hash]);
    assert!(
        service
            .reconcile(&mut state, at(90), at(85), at(3), at(4))
            .await?
    );
    let next = service
        .build_channel(state.published(), at(4), at(90))
        .await?;
    assert_eq!(next.blocks, [at(4)]);
    Ok(())
}

#[tokio::test]
async fn restart_after_expiry_starts_at_derived_safe_head() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (l1, _server) = l1_provider(FixtureChain::default()).await?;
    let l2 = FixtureChain::default();
    let mut service = batcher(dir.path(), l1.clone(), l2.clone())?;
    service
        .save(&State::new(service.identity.clone(), at(1)))
        .await?;
    drop(service);

    let mut service = batcher(dir.path(), l1, l2.clone())?;
    let mut state = service.journal.load(&service.identity)?.unwrap();
    service.update_backpressure(state.published().number, at(81));
    assert!(*service.pause.borrow());
    assert!(
        service
            .reconcile(&mut state, at(90), at(85), at(80), at(81))
            .await?
    );
    assert_eq!(
        service.journal.load(&service.identity)?.unwrap().anchor,
        at(80)
    );
    service.update_backpressure(state.published().number, at(81));
    assert!(!*service.pause.borrow());
    let next = service
        .build_channel(state.published(), at(81), at(90))
        .await?;
    assert_eq!(next.parent, at(80));
    assert_eq!(next.blocks, [at(81)]);
    assert_eq!(l2.lock().unwrap().full_blocks, [81]);
    Ok(())
}

#[tokio::test]
async fn reorg_rebases_the_checkpoint_only_after_resolving_signed_work() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let l1 = FixtureChain::default();
    let l2 = FixtureChain::default();
    let (provider, _server) = l1_provider(l1.clone()).await?;
    let mut service = batcher(dir.path(), provider, l2.clone())?;
    let new_safe = BlockNumHash::new(1, B256::repeat_byte(98));
    l2.lock().unwrap().hashes.insert(1, new_safe.hash);
    let mut state = State::new(service.identity.clone(), at(1));
    state.active = Some(channel_after(at(1)));
    state.active.as_mut().unwrap().pending = Some(attempt(40));
    service.save(&state).await?;
    l1.lock().unwrap().unavailable_receipt = Some(at(40).hash);
    let error = service
        .reconcile(&mut state, at(90), at(85), new_safe, at(2))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("read batch receipt failed"));
    let existing = service.journal.load(&service.identity)?.unwrap();
    assert_eq!(existing.anchor, at(1));
    assert_eq!(existing.active.unwrap().pending.unwrap().nonce, 40);

    {
        let mut chain = l1.lock().unwrap();
        chain.unavailable_receipt = None;
        chain.receipts.insert(at(40).hash, receipt(40));
    }
    assert!(
        service
            .reconcile(&mut state, at(90), at(85), new_safe, at(2))
            .await?
    );
    assert_eq!(
        service.journal.load(&service.identity)?.unwrap().anchor,
        new_safe
    );
    let next = service
        .build_channel(state.published(), at(2), at(90))
        .await?;
    assert_eq!(next.parent, new_safe);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batcher_step_recovers_durable_nonce_after_raft_leader_loss() -> Result<()> {
    use crate::embedded_ha::tests::{Member, certificates, wait_for_leader};

    let root = tempfile::tempdir()?;
    let config = certificates(root.path())?;
    let mut members = Vec::new();
    for id in 1..=3 {
        members.push(Member::start(root.path(), &config, id).await?);
    }
    let id = wait_for_leader(&members).await?;
    let index = members.iter().position(|member| member.id() == id).unwrap();
    let original = &members[index].quorum;
    let l1 = Arc::new(Mutex::new(Chain {
        latest: 90,
        safe: 85,
        finalized: 85,
        receipts: BTreeMap::from([(at(40).hash, receipt(40))]),
        unavailable_receipt: Some(at(41).hash),
        ..Default::default()
    }));
    let l2 = Arc::new(Mutex::new(Chain {
        latest: 3,
        safe: 1,
        ..Default::default()
    }));
    let (provider, _server) = l1_provider(l1.clone()).await?;
    let dir = tempfile::tempdir()?;
    let mut first = batcher(dir.path(), provider.clone(), l2.clone())?;
    first.quorum = Some(original.clone());
    first.epoch = original.epoch();
    let mut state = State::new(first.identity.clone(), at(1));
    let mut abandoned = channel_after(at(1));
    abandoned.abandoned = true;
    abandoned.replay.push_back(attempt(40));
    state.active = Some(abandoned);
    let mut successor = channel_after(at(2));
    successor.replay.push_back(attempt(41));
    state.recovering.push_back(successor);
    first.save(&state).await?;
    first.state = Some(state);
    let error = first.step().await.unwrap_err();
    assert!(error.to_string().contains("read batch receipt failed"));
    drop(first);
    members.swap_remove(index).stop().await?;

    {
        let mut chain = l1.lock().unwrap();
        chain.receipts.insert(at(41).hash, receipt(41));
        chain.unavailable_receipt = None;
    }
    l2.lock().unwrap().safe = 3;
    let id = wait_for_leader(&members).await?;
    let current = &members
        .iter()
        .find(|member| member.id() == id)
        .unwrap()
        .quorum;
    let dir = tempfile::tempdir()?;
    let mut recovered = batcher(dir.path(), provider, l2)?;
    recovered.quorum = Some(current.clone());
    recovered.step().await?;
    let epoch = recovered.epoch.expect("replacement writer epoch");
    let (position, snapshot) = current.load_batch_checkpoint(epoch).await?.unwrap();
    let snapshot: State = serde_json::from_str(snapshot.get())?;
    assert_eq!(recovered.checkpoint, Some(position));
    assert_eq!(
        l1.lock().unwrap().requests,
        [at(40).hash, at(41).hash, at(41).hash]
    );
    assert!(snapshot.is_idle());
    assert_eq!(snapshot.anchor, at(3));
    let next = recovered
        .build_channel(snapshot.published(), at(4), at(90))
        .await?;
    assert_eq!(next.parent, at(3));
    assert_eq!(next.blocks, [at(4)]);
    for member in members {
        member.stop().await?;
    }
    Ok(())
}
