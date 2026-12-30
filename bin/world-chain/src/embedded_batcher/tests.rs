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
        safe_gap: false,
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
    latest_on_receipt: Option<u64>,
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
        if let Some(latest) = chain.latest_on_receipt.take() {
            chain.latest = latest;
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
async fn non_gap_resend_rechecks_l2_after_observing_the_l1_nonce() -> Result<()> {
    use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
    use alloy_eips::Encodable2718;
    use alloy_network::TxSignerSync;
    use alloy_signer_local::PrivateKeySigner;

    let directory = tempfile::tempdir()?;
    let l1 = Arc::new(Mutex::new(Chain {
        latest: 90,
        safe: 85,
        finalized: 80,
        ..Default::default()
    }));
    let l2 = Arc::new(Mutex::new(Chain {
        latest: 2,
        safe: 1,
        finalized: 1,
        ..Default::default()
    }));
    let mut channel = channel_after(at(1));
    channel.first_epoch = 89;
    let key = PrivateKeySigner::from_bytes(&B256::repeat_byte(7))?;
    let sender = key.address();
    let mut unsigned = TxEip1559 {
        chain_id: 23,
        nonce: 42,
        gas_limit: 21_100,
        max_fee_per_gas: 3,
        max_priority_fee_per_gas: 1,
        to: alloy_primitives::TxKind::Call(Address::repeat_byte(3)),
        input: channel.frames[0].clone(),
        ..Default::default()
    };
    let signature = key.sign_transaction_sync(&mut unsigned)?;
    let signed: TxEnvelope = unsigned.into_signed(signature).into();
    let hash = *signed.tx_hash();
    let wire = Bytes::from(signed.encoded_2718());
    channel.pending = Some(PendingTransaction {
        nonce: 42,
        attempts: vec![journal::Attempt {
            hash,
            wire: wire.clone(),
            signed_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            cancellation: false,
        }],
    });

    let replacement = B256::repeat_byte(0x99);
    let mut module = rpc_module(l1)?;
    module.remove_method("eth_getTransactionReceipt");
    let receipt_l2 = l2.clone();
    module.register_method("eth_getTransactionReceipt", move |params, _, _| {
        let (requested,): (B256,) = params.parse()?;
        assert_eq!(requested, hash);
        receipt_l2.lock().unwrap().hashes.insert(2, replacement);
        Ok::<_, ErrorObjectOwned>(Option::<Value>::None)
    })?;
    module.remove_method("eth_call");
    module.register_method("eth_call", move |_, _, _| {
        format!(
            "0x{}{}",
            "00".repeat(12),
            alloy_primitives::hex::encode(sender)
        )
    })?;
    let broadcasts = Arc::new(Mutex::new(Vec::new()));
    let observed = broadcasts.clone();
    module.register_method("eth_sendRawTransaction", move |params, _, _| {
        let (raw,): (Bytes,) = params.parse()?;
        observed.lock().unwrap().push(raw);
        Ok::<_, ErrorObjectOwned>(hash)
    })?;
    let server = jsonrpsee::server::Server::builder()
        .build("127.0.0.1:0")
        .await?;
    let l1 = RootProvider::new_http(format!("http://{}/", server.local_addr()?).parse()?);
    let _server = server.start(module);
    let mut service = batcher(directory.path(), l1, l2)?;
    service.identity.sender = sender;
    let mut state = State::new(service.identity.clone(), at(1));
    state.active = Some(channel);
    service.save(&state).await?;

    // The local Engine changes from at(2) while the L1 receipt RPC is in flight.
    let result = service.advance(&mut state, at(2), at(1)).await;
    assert_eq!(
        service.l2_block(BlockNumberOrTag::Latest).await?.hash,
        replacement
    );
    let broadcasts = broadcasts.lock().unwrap();
    assert!(
        broadcasts.is_empty(),
        "resent {} stale frame(s) to the mock L1 after the L2 reorg, including original wire = {}; step = {result:#?}",
        broadcasts.len(),
        broadcasts.contains(&wire),
    );
    if let Err(error) = result {
        assert!(
            error.to_string().contains("L2 canonical chain changed"),
            "{error:#}"
        );
    }
    Ok(())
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

    let error = service
        .discard_obsolete(&mut state, at(90))
        .await
        .unwrap_err();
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
    assert!(service.discard_obsolete(&mut persisted, at(90)).await?);
    let archived = service.journal.load(&service.identity)?.unwrap();
    assert!(archived.active.is_none() && archived.recovering.is_empty());
    assert_eq!(
        archived
            .completed
            .iter()
            .map(|channel| {
                assert!(channel.abandoned);
                channel.included[0].transaction.nonce
            })
            .collect::<Vec<_>>(),
        [40, 41],
    );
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
    assert!(service.discard_obsolete(&mut state, at(90)).await?);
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

#[tokio::test]
async fn safe_gap_starts_a_channel_before_older_receipts_finalize() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let l1 = Arc::new(Mutex::new(Chain {
        latest: 90,
        safe: 85,
        finalized: 80,
        ..Default::default()
    }));
    let l2 = Arc::new(Mutex::new(Chain {
        latest: 5,
        safe: 4,
        finalized: 1,
        ..Default::default()
    }));
    let (provider, _server) = l1_provider(l1).await?;
    let mut service = batcher(dir.path(), provider, l2)?;
    let mut state = State::new(service.identity.clone(), at(1));
    let mut completed = channel_after(at(1));
    completed.included.push(IncludedFrame {
        block: at(85),
        transaction: attempt(40),
    });
    state.completed.push(completed);
    service.save(&state).await?;

    // This fixture serves headers and nonces but cannot sign or broadcast.
    let error = service.advance(&mut state, at(5), at(4)).await.unwrap_err();
    assert!(
        error.to_string().contains("estimate L1 transaction fees"),
        "{error:#}"
    );
    let saved = service.journal.load(&service.identity)?.unwrap();
    assert_eq!(saved.completed[0].included[0].transaction.nonce, 40);
    let next = saved.active.unwrap();
    assert!(next.safe_gap);
    assert_eq!(next.parent, at(4));
    assert_eq!(next.blocks, [at(5)]);
    Ok(())
}

#[tokio::test]
async fn safe_gap_rollback_releases_l2_coverage_and_recovers_orphaned_nonces() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let l1 = FixtureChain::default();
    let l2 = FixtureChain::default();
    let (provider, _server) = l1_provider(l1.clone()).await?;
    let mut service = batcher(dir.path(), provider.clone(), l2.clone())?;
    let mut state = State::new(service.identity.clone(), at(1));
    for (parent, nonce, inclusion) in [(1, 40, 84), (4, 41, 85)] {
        let mut channel = channel_after(at(parent));
        channel.safe_gap = parent == 4;
        channel.included.push(IncludedFrame {
            block: at(inclusion),
            transaction: attempt(nonce),
        });
        state.completed.push(channel);
    }
    service.save(&state).await?;

    // The safe label rolls back while the exact same L2 blocks remain locally available.
    assert!(
        service
            .reconcile(&mut state, at(90), at(80), at(3), at(6))
            .await?
    );
    assert_eq!(state.published(), at(2));
    assert!(!state.completed[0].abandoned);
    assert!(state.completed[1].abandoned);
    assert_eq!(state.completed[1].included[0].transaction.nonce, 41);
    drop(service);

    // L1 now drops the older receipt. Its signed nonce is still available after restart.
    l1.lock()
        .unwrap()
        .hashes
        .insert(85, B256::repeat_byte(0x99));
    let mut service = batcher(dir.path(), provider, l2)?;
    let mut state = service.journal.load(&service.identity)?.unwrap();
    l1.lock().unwrap().unavailable_receipt = Some(at(41).hash);
    let error = service
        .reconcile(&mut state, at(90), at(80), at(3), at(6))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("read batch receipt failed"));
    assert_eq!(l1.lock().unwrap().requests, [at(41).hash]);
    assert_eq!(state.recovering[0].pending.as_ref().unwrap().nonce, 41);
    assert_eq!(state.published(), at(2));
    Ok(())
}

#[tokio::test]
async fn safe_gap_metadata_is_retained_until_its_l2_parent_is_finalized() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let l1 = FixtureChain::default();
    let l2 = Arc::new(Mutex::new(Chain {
        finalized: 2,
        ..Default::default()
    }));
    let (provider, _server) = l1_provider(l1).await?;
    let mut service = batcher(dir.path(), provider, l2.clone())?;
    let mut state = State::new(service.identity.clone(), at(2));
    let mut channel = channel_after(at(4));
    channel.safe_gap = true;
    channel.included.push(IncludedFrame {
        block: at(85),
        transaction: attempt(41),
    });
    state.completed.push(channel);
    service.save(&state).await?;

    assert!(
        service
            .reconcile(&mut state, at(90), at(85), at(5), at(6))
            .await?
    );
    assert_eq!(state.anchor, at(2));
    assert_eq!(state.completed.len(), 1);
    l2.lock().unwrap().finalized = 4;
    assert!(
        service
            .reconcile(&mut state, at(90), at(85), at(5), at(6))
            .await?
    );
    assert!(state.is_idle());
    assert_eq!(state.anchor, at(5));
    Ok(())
}

#[tokio::test]
async fn safe_gap_invalidated_after_reconcile_cannot_start_submission() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let l1 = FixtureChain::default();
    let l2 = Arc::new(Mutex::new(Chain {
        latest: 5,
        safe: 3,
        ..Default::default()
    }));
    let (provider, _server) = l1_provider(l1.clone()).await?;
    let mut service = batcher(dir.path(), provider, l2)?;
    let mut state = State::new(service.identity.clone(), at(2));
    state.active = Some(channel_after(at(4)));
    assert!(
        state.validate(&service.identity).is_err(),
        "unmarked journal gaps are invalid"
    );
    state.active.as_mut().unwrap().safe_gap = true;
    service.save(&state).await?;
    let Err(error) = service
        .submit_frame(&mut state, ChannelSlot::Active, at(90), false)
        .await
    else {
        panic!("submitted a batch after its parent became unsafe");
    };
    assert!(error.to_string().contains("safe head no longer covers"));
    assert!(state.active.unwrap().pending.is_none());
    assert!(l1.lock().unwrap().requests.is_empty());
    Ok(())
}

#[tokio::test]
async fn safe_gap_rollback_preserves_included_frames_of_an_incomplete_channel() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let l1 = FixtureChain::default();
    let (provider, _server) = l1_provider(l1.clone()).await?;
    let mut service = batcher(dir.path(), provider, FixtureChain::default())?;
    let mut state = State::new(service.identity.clone(), at(2));
    let mut channel = channel_after(at(4));
    channel.safe_gap = true;
    channel.frames.push(Bytes::from_static(&[2]));
    channel.included.push(IncludedFrame {
        block: at(85),
        transaction: attempt(40),
    });
    state.active = Some(channel);
    service.save(&state).await?;

    assert!(
        service
            .reconcile(&mut state, at(90), at(80), at(3), at(5))
            .await?
    );
    let saved = service.journal.load(&service.identity)?.unwrap();
    assert!(saved.active.is_none());
    assert_eq!(saved.published(), at(2));
    assert!(saved.completed[0].abandoned);
    assert_eq!(saved.completed[0].included[0].transaction.nonce, 40);
    Ok(())
}

#[tokio::test]
async fn receipt_above_sampled_l1_tip_is_reconciled_after_reorg() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let l1 = Arc::new(Mutex::new(Chain {
        latest: 84,
        safe: 80,
        finalized: 80,
        latest_on_receipt: Some(85),
        receipts: BTreeMap::from([(at(42).hash, receipt(42))]),
        ..Default::default()
    }));
    let l2 = Arc::new(Mutex::new(Chain {
        latest: 2,
        safe: 1,
        finalized: 1,
        ..Default::default()
    }));
    let (provider, _server) = l1_provider(l1.clone()).await?;
    let mut service = batcher(directory.path(), provider, l2)?;
    let mut state = State::new(service.identity.clone(), at(1));
    let mut channel = channel_after(at(1));
    channel.first_epoch = 83;
    let mut pending = attempt(42);
    pending.attempts[0].signed_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    channel.pending = Some(pending);
    state.active = Some(channel);
    service.last_broadcast = Some((at(42).hash, Instant::now()));
    service.save(&state).await?;

    // Receipt 85 becomes available after the step samples the L1 tip at 84.
    service.advance(&mut state, at(2), at(1)).await?;
    assert_eq!(l1.lock().unwrap().latest, 85);
    {
        let mut chain = l1.lock().unwrap();
        chain.latest = 86;
        chain.hashes.insert(85, B256::repeat_byte(0x99));
        chain.receipts.clear();
    }

    // Block 84 survives. A guard for the last sampled head alone cannot detect the orphan.
    assert!(
        service
            .reconcile(&mut state, at(86), at(80), at(1), at(2))
            .await?
    );
    let active = state.active.as_ref().unwrap();
    assert!(
        active.included.is_empty(),
        "receipt from the orphaned L1 block survived reconcile"
    );
    let saved = service.journal.load(&service.identity)?.unwrap();
    let active = saved.active.unwrap();
    assert!(active.included.is_empty());
    assert_eq!(
        active
            .pending
            .as_ref()
            .or_else(|| active.replay.front())
            .unwrap()
            .nonce,
        42
    );
    Ok(())
}
