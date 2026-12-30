use alloy_consensus::BlockHeader;
use alloy_network::{Ethereum, EthereumWallet, NetworkTransactionBuilder, eip2718::Encodable2718};
use alloy_primitives::{Bytes, b64};
use alloy_provider::ProviderBuilder;
use alloy_rpc_types::TransactionRequest;
use alloy_rpc_types_engine::PayloadStatusEnum;
use eyre::eyre::eyre;
use op_alloy_consensus::OpTxEnvelope;
use reth_chainspec::EthChainSpec;
use reth_e2e_test_utils::testsuite::actions::Action;
use reth_network::{NetworkSyncUpdater, SyncState};
use reth_node_api::PayloadAttributes;
use reth_tasks::Runtime;
use reth_transaction_pool::TransactionPool;
use revm_primitives::{Address, B256, U256};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tracing::info;
use world_chain_node::context::WorldChainDefaultContext;
use world_chain_p2p::protocol::event::{ChainEvent, WorldChainEvent};
use world_chain_test_utils::{
    e2e_harness::setup::{TX_SET_L1_BLOCK, build_payload_attributes},
    node::{raw_pbh_bundle_bytes, tx},
    utils::{account, signer},
};

use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_engine::PayloadId;
use ed25519_dalek::SigningKey;
use proptest::{
    strategy::{Strategy, ValueTree},
    test_runner::TestRunner,
};
use reth_network::{Peers, PeersInfo};
use reth_network_peers::PeerId;
use reth_tracing::tracing_subscriber::{self, util::SubscriberInitExt};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use tokio::time::{Instant, sleep};
use tracing::Dispatch;
use world_chain_cli::FlashblocksArgs;
use world_chain_p2p::{
    monitor,
    protocol::{connection::ReceiveStatus, handler::PublishingStatus},
};
use world_chain_primitives::{
    flashblocks::FlashblockMetadata,
    p2p::{
        Authorization, Authorized, AuthorizedMsg, AuthorizedPayload, FlashblocksP2PMsg,
        StartPublish,
    },
    payload_id::force_op_payload_id_v3,
    primitives::{ExecutionPayloadBaseV1, ExecutionPayloadFlashblockDeltaV1, FlashblocksPayloadV1},
};
use world_chain_test_utils::{
    e2e_harness::setup::{
        CHAIN_SPEC, WorldChainTestBuilder, create_test_transaction, encode_eip1559_params,
    },
    utils::{eip1559, raw_tx},
};

async fn create_priority_transaction(
    signer_index: u32,
    nonce: u64,
    calldata_len: usize,
    gas_limit: u64,
    max_priority_fee_per_gas: u128,
) -> eyre::Result<(Bytes, B256)> {
    let mut tx_request = tx(
        CHAIN_SPEC.chain.id(),
        Some(Bytes::from(vec![0u8; calldata_len])),
        nonce,
        Address::default(),
        gas_limit,
    );
    tx_request.value = Some(U256::ZERO);
    tx_request.max_priority_fee_per_gas = Some(max_priority_fee_per_gas);
    tx_request.max_fee_per_gas = Some(100_000_000_000u128 + max_priority_fee_per_gas);

    let wallet = EthereumWallet::from(signer(signer_index));
    let signed =
        <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(tx_request, &wallet)
            .await?;

    Ok((signed.encoded_2718().into(), *signed.tx_hash()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_pbh_bundle_is_rejected_if_local_verified_blockspace_is_zero() -> eyre::Result<()> {
    use alloy_eips::eip2718::Decodable2718;

    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .flashblocks(false)
        .verified_blockspace_capacity(0)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    let bundle = raw_pbh_bundle_bytes(0, 0, 0, U256::ZERO, CHAIN_SPEC.chain_id()).await;
    let bundle_hash = OpTxEnvelope::decode_2718_exact(&bundle)?.tx_hash();
    let error = node.rpc.inject_tx(bundle).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("local builder has no verified blockspace")
    );
    assert!(!node.inner.pool().contains(&bundle_hash));

    let (ordinary, ordinary_hash) = create_priority_transaction(0, 0, 0, 30_000, 10).await?;
    assert_eq!(node.rpc.inject_tx(ordinary).await?, ordinary_hash);
    let block = node.advance_block().await?;
    node.assert_new_block(ordinary_hash, block.block().hash(), block.block().number)
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_can_build_pbh_payload() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (signers, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(false)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    let mut pbh_tx_hashes = vec![];
    let signers = signers.clone();
    for signer in signers.into_iter() {
        let raw_tx =
            raw_pbh_bundle_bytes(signer.into(), 0, 0, U256::ZERO, CHAIN_SPEC.chain_id()).await;
        let pbh_hash = node.rpc.inject_tx(raw_tx.clone()).await?;
        pbh_tx_hashes.push(pbh_hash);
    }

    let payload = node.advance_block().await?;

    assert_eq!(
        payload.block().body().transactions.len(),
        pbh_tx_hashes.len() + 1
    );
    let block_hash = payload.block().hash();
    let block_number = payload.block().number;

    let tip = pbh_tx_hashes[0];
    node.assert_new_block(tip, block_hash, block_number).await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn derived_payloads_match_and_fence_reorgs_over_both_engine_transports() -> eyre::Result<()> {
    use jsonrpsee::{core::client::ClientT, rpc_params};
    use reth_e2e_test_utils::node::Finality;
    use serde_json::Value;
    use world_chain_test_utils::e2e_harness::setup::world_chain_payload_attributes;

    reth_tracing::init_test_tracing();
    for flashblocks in [false, true] {
        let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
            .nodes(1)
            .flashblocks(flashblocks)
            .local_engine(true)
            .build()
            .setup::<WorldChainDefaultContext>()
            .await?;
        let test_node = &mut nodes[0];
        let local = test_node.local_engine.as_ref().unwrap();
        let http = test_node.node.auth_server_handle().http_client();
        let node = &mut test_node.node;
        node.set_finality(Finality::Keep);
        let genesis = node.current_forkchoice_state()?.head_block_hash;

        let old_head = node.advance_block().await?;
        let alternative = node.build_payload_on(genesis).await?;
        node.submit_payload(alternative.clone()).await?;
        node.update_forkchoice(genesis, old_head.block().hash())
            .await?;

        let timestamp = old_head.block().timestamp() + 1;
        let mut attributes = world_chain_payload_attributes(timestamp);
        attributes.0.no_tx_pool = Some(true);
        attributes.0.transactions = Some(vec![TX_SET_L1_BLOCK.clone()]);
        let state = node.current_forkchoice_state()?;
        let id = node
            .engine
            .forkchoice_updated_with_attributes(state, attributes)
            .await?
            .payload_id
            .ok_or_else(|| eyre!("derived forkchoice should start a payload"))?;
        let wire_id = force_op_payload_id_v3(id);

        let through_http: Value = http
            .request("engine_getPayloadV5", rpc_params![wire_id])
            .await?;
        let through_local: Value = local
            .client()
            .request("engine_getPayloadV5", (wire_id,))
            .await?;
        assert_eq!(through_local, through_http);
        assert_eq!(
            through_http["executionPayload"]["parentHash"]
                .as_str()
                .unwrap()
                .parse::<B256>()?,
            old_head.block().hash(),
        );
        let built_hash = through_http["executionPayload"]["blockHash"]
            .as_str()
            .unwrap()
            .parse::<B256>()?;

        assert_eq!(
            node.payload.resolve_payload(id).await?.block().hash(),
            built_hash
        );

        let replacement = node
            .update_forkchoice(genesis, alternative.block().hash())
            .await?;
        assert_eq!(replacement.payload_status.status, PayloadStatusEnum::Valid);

        let http_error = http
            .request::<Value, _>("engine_getPayloadV5", rpc_params![wire_id])
            .await
            .unwrap_err();
        assert!(
            matches!(http_error, jsonrpsee::core::ClientError::Call(error) if error.code() == -38001)
        );
        let local_error = local
            .client()
            .request::<_, Value>("engine_getPayloadV5", (wire_id,))
            .await
            .unwrap_err();
        assert_eq!(local_error.as_error_resp().unwrap().code, -38001);
        assert!(node.payload.resolve_payload(id).await.is_err());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_pbh_spends_only_nullifiers_from_executed_bundles() -> eyre::Result<()> {
    use alloy_consensus::Transaction;
    use alloy_eips::eip2718::Decodable2718;
    use alloy_sol_types::{SolCall, SolValue};
    use world_chain_test_utils::{
        PBH_DEV_ENTRYPOINT,
        bindings::IPBHEntryPoint::{PBHPayload, handleAggregatedOpsCall},
    };
    alloy_sol_types::sol! { function spendNullifierHashes(uint256[] _nullifierHashes); }

    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(false)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    let chain_id = CHAIN_SPEC.chain_id();
    let first = OpTxEnvelope::decode_2718(
        &mut raw_pbh_bundle_bytes(0, 0, 0, U256::ZERO, chain_id)
            .await
            .as_ref(),
    )?;
    let second = OpTxEnvelope::decode_2718(
        &mut raw_pbh_bundle_bytes(1, 0, 0, U256::ZERO, chain_id)
            .await
            .as_ref(),
    )?;
    let mut first_call = handleAggregatedOpsCall::abi_decode(first.input())?;
    let mut second_call = handleAggregatedOpsCall::abi_decode(second.input())?;
    let first_group = first_call
        ._0
        .pop()
        .ok_or_else(|| eyre!("missing first bundle group"))?;
    let mut second_group = second_call
        ._0
        .pop()
        .ok_or_else(|| eyre!("missing second bundle group"))?;
    let mut payloads = Vec::<PBHPayload>::abi_decode(&second_group.signature)?;
    let fresh = payloads[0].nullifierHash;
    let duplicate = Vec::<PBHPayload>::abi_decode(&first_group.signature)?
        .pop()
        .ok_or_else(|| eyre!("missing first operation proof"))?;
    let original = duplicate.nullifierHash;
    assert_ne!(fresh, original);
    payloads.push(duplicate);
    second_group.userOps.extend(first_group.userOps);
    second_group.signature = payloads.abi_encode().into();
    second_call._0.push(second_group);

    let mut first_request = tx(
        chain_id,
        Some(first.input().clone()),
        0,
        PBH_DEV_ENTRYPOINT,
        500_000,
    );
    first_request.max_priority_fee_per_gas = Some(2_000_000_000);
    first_request.max_fee_per_gas = Some(100_000_000_000);
    let first_wallet = EthereumWallet::from(signer(0));
    let first = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
        first_request,
        &first_wallet,
    )
    .await?;
    let mut second_request = tx(
        chain_id,
        Some(second_call.abi_encode().into()),
        0,
        PBH_DEV_ENTRYPOINT,
        1_000_000,
    );
    second_request.max_priority_fee_per_gas = Some(1_000_000_000);
    second_request.max_fee_per_gas = Some(100_000_000_000);
    let second_wallet = EthereumWallet::from(signer(1));
    let second = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
        second_request,
        &second_wallet,
    )
    .await?;

    let first_hash = node.rpc.inject_tx(first.encoded_2718().into()).await?;
    let skipped_hash = node.rpc.inject_tx(second.encoded_2718().into()).await?;
    let payload = node.advance_block().await?;
    let txs = &payload.block().body().transactions;
    assert!(txs.iter().any(|tx| *tx.tx_hash() == first_hash));
    assert!(!txs.iter().any(|tx| *tx.tx_hash() == skipped_hash));
    let (spend_hash, spend) = txs
        .iter()
        .find_map(|tx| {
            spendNullifierHashesCall::abi_decode(tx.input())
                .ok()
                .map(|call| (B256::from(*tx.tx_hash()), call))
        })
        .expect("builder generated its spend transaction");
    assert_eq!(spend._nullifierHashes, vec![original]);
    node.assert_new_block(spend_hash, payload.block().hash(), payload.block().number)
        .await?;
    use reth_provider::ReceiptProvider;
    let receipt = node
        .inner
        .provider
        .receipt_by_hash(spend_hash)?
        .expect("included spend receipt");
    assert!(alloy_consensus::TxReceipt::status(&receipt));
    let accepted = node
        .inner
        .provider
        .receipt_by_hash(first_hash)?
        .expect("included PBH receipt");
    assert!(alloy_consensus::TxReceipt::status(&accepted));
    assert!(node.inner.provider.receipt_by_hash(skipped_hash)?.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_reverted_pbh_bundles_are_excluded() -> eyre::Result<()> {
    use alloy_consensus::{Transaction, TxReceipt};
    use alloy_eips::eip2718::Decodable2718;
    use reth_provider::ReceiptProvider;
    use world_chain_chainspec::WorldChainSpecBuilder;
    use world_chain_test_utils::PBH_DEV_ENTRYPOINT;

    let reverting_contract = Address::repeat_byte(0x71);
    let revert = alloy_primitives::bytes!("60006000fd");
    let mut genesis = CHAIN_SPEC.genesis().clone();
    let pbh = genesis
        .alloc
        .get_mut(&PBH_DEV_ENTRYPOINT)
        .ok_or_else(|| eyre!("missing dev PBH entrypoint"))?;
    // Keep PBH admission configured so both wrappers reach execution.
    pbh.code = Some(revert.clone());
    genesis.alloc.entry(reverting_contract).or_default().code = Some(revert);
    let spec = WorldChainSpecBuilder::default()
        .chain(CHAIN_SPEC.chain)
        .genesis(genesis)
        .karst_activated()
        .build();
    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(false)
        .chain_spec(Arc::new(spec))
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    let chain_id = CHAIN_SPEC.chain_id();
    let bundle = raw_pbh_bundle_bytes(0, 0, 0, U256::ZERO, chain_id).await;
    let envelope = OpTxEnvelope::decode_2718_exact(&bundle)?;

    let first = node.rpc.inject_tx(bundle.clone()).await?;
    let wallet = EthereumWallet::from(signer(1));
    let second = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
        tx(
            chain_id,
            Some(envelope.input().clone()),
            0,
            PBH_DEV_ENTRYPOINT,
            210_000,
        ),
        &wallet,
    )
    .await?;
    let second = node.rpc.inject_tx(second.encoded_2718().into()).await?;
    assert_ne!(first, second);

    // Ordinary transactions can still be included with a failed receipt.
    let ordinary = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
        tx(chain_id, None, 0, reverting_contract, 210_000),
        &EthereumWallet::from(signer(2)),
    )
    .await?;
    let ordinary = node.rpc.inject_tx(ordinary.encoded_2718().into()).await?;
    let payload = node.advance_block().await?;
    node.assert_new_block(ordinary, payload.block().hash(), payload.block().number)
        .await?;
    let receipt = node
        .inner
        .provider
        .receipt_by_hash(ordinary)?
        .expect("included ordinary receipt");
    assert!(!receipt.status());
    for hash in [first, second] {
        assert!(node.inner.provider.receipt_by_hash(hash)?.is_none());
    }
    assert_eq!(payload.block().body().transactions.len(), 1);

    let (successor, successor_hash) = create_priority_transaction(0, 1, 0, 30_000, 1).await?;
    assert_eq!(node.rpc.inject_tx(successor).await?, successor_hash);
    let wallet = EthereumWallet::from(signer(0));
    let mut replacement_request = tx(chain_id, None, 0, Address::ZERO, 30_000);
    replacement_request.max_fee_per_gas = Some(envelope.max_fee_per_gas());
    replacement_request.max_priority_fee_per_gas = envelope.max_priority_fee_per_gas();
    let underpriced = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
        replacement_request.clone(),
        &wallet,
    )
    .await?;
    let error = node
        .rpc
        .inject_tx(underpriced.encoded_2718().into())
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("replacement transaction underpriced")
    );
    replacement_request.max_fee_per_gas = Some(envelope.max_fee_per_gas() * 2 + 1);
    replacement_request.max_priority_fee_per_gas =
        envelope.max_priority_fee_per_gas().map(|fee| fee * 2 + 1);
    let replacement = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
        replacement_request,
        &wallet,
    )
    .await?;
    let replacement_hash = *replacement.tx_hash();
    assert_eq!(
        node.rpc
            .inject_tx(replacement.encoded_2718().into())
            .await?,
        replacement_hash
    );
    let recovered = node.advance_block().await?;
    let transactions = &recovered.block().body().transactions;
    assert_eq!(
        transactions
            .iter()
            .map(|tx| *tx.tx_hash())
            .collect::<Vec<_>>(),
        [replacement_hash, successor_hash]
    );
    for hash in [replacement_hash, successor_hash] {
        assert!(
            node.inner
                .provider
                .receipt_by_hash(hash)?
                .expect("included transaction")
                .status()
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_discarded_pbh_gas_does_not_reduce_the_inclusion_limit() -> eyre::Result<()> {
    use alloy_consensus::{Transaction, TxReceipt};
    use alloy_eips::eip2718::Decodable2718;
    use reth_provider::ReceiptProvider;
    use world_chain_chainspec::WorldChainSpecBuilder;
    use world_chain_test_utils::{
        PBH_DEV_ENTRYPOINT, e2e_harness::setup::world_chain_payload_attributes,
    };

    const BLOCK_GAS_LIMIT: u64 = 1_000_000;
    let mut genesis = CHAIN_SPEC.genesis().clone();
    genesis.gas_limit = BLOCK_GAS_LIMIT;
    let pbh = genesis
        .alloc
        .get_mut(&PBH_DEV_ENTRYPOINT)
        .ok_or_else(|| eyre!("missing dev PBH entrypoint"))?;
    // The highest-tip wrapper reverts, and the control caller succeeds.
    let mut code = vec![0x33, 0x73]; // CALLER, PUSH20
    code.extend_from_slice(signer(0).address().as_slice());
    code.extend_from_slice(&[0x14, 0x60, 0x1b, 0x57, 0x00, 0x5b, 0x60, 0, 0x60, 0, 0xfd]);
    pbh.code = Some(code.into());
    let spec = WorldChainSpecBuilder::default()
        .chain(CHAIN_SPEC.chain)
        .genesis(genesis)
        .karst_activated()
        .build();
    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(false)
        .chain_spec(Arc::new(spec))
        .build()
        .setup_with::<WorldChainDefaultContext, _>(|timestamp| {
            let mut attrs = world_chain_payload_attributes(timestamp);
            attrs.0.gas_limit = Some(BLOCK_GAS_LIMIT);
            attrs
        })
        .await?;
    let node = &mut nodes[0].node;
    let chain_id = CHAIN_SPEC.chain_id();
    let mut hashes = Vec::new();
    for (account, gas_limit, tip) in [(0, 400_000, 2_000_000_000), (1, 350_000, 1_000_000_000)] {
        let bundle = raw_pbh_bundle_bytes(account, 0, 0, U256::ZERO, chain_id).await;
        let envelope = OpTxEnvelope::decode_2718_exact(&bundle)?;
        let mut request = tx(
            chain_id,
            Some(envelope.input().clone()),
            0,
            PBH_DEV_ENTRYPOINT,
            gas_limit,
        );
        request.max_priority_fee_per_gas = Some(tip);
        let wallet = EthereumWallet::from(signer(account));
        let signed =
            <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(request, &wallet)
                .await?;
        hashes.push(node.rpc.inject_tx(signed.encoded_2718().into()).await?);
    }

    let payload = node.advance_block().await?;
    assert_eq!(payload.block().gas_limit(), BLOCK_GAS_LIMIT);
    assert!(node.inner.provider.receipt_by_hash(hashes[0])?.is_none());
    assert!(
        node.inner
            .provider
            .receipt_by_hash(hashes[1])?
            .is_some_and(|receipt| receipt.status()),
        "the valid PBH wrapper should retain its admission to the payload"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_transaction_pool_ordering() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (signers, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(false)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;

    let non_pbh_tx = tx(CHAIN_SPEC.chain.id(), None, 0, Address::default(), 210_000);
    let wallet = signer(0);
    let signer_wallet = EthereumWallet::from(wallet);
    let signed = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
        non_pbh_tx,
        &signer_wallet,
    )
    .await
    .unwrap();
    let non_pbh_hash = node.rpc.inject_tx(signed.encoded_2718().into()).await?;
    let mut pbh_tx_hashes = vec![];
    let signers = signers.clone();
    for signer in signers.into_iter().skip(1) {
        let raw_tx =
            raw_pbh_bundle_bytes(signer.into(), 0, 0, U256::ZERO, CHAIN_SPEC.chain_id()).await;
        let pbh_hash = node.rpc.inject_tx(raw_tx.clone()).await?;
        pbh_tx_hashes.push(pbh_hash);
    }

    let payload = node.advance_block().await?;

    assert_eq!(
        payload.block().body().transactions.len(),
        pbh_tx_hashes.len() + 2
    );
    // Assert the non-pbh transaction is included in the block last
    assert_eq!(
        *payload.block().body().transactions[payload.block().body().transactions.len() - 2]
            .tx_hash(),
        non_pbh_hash
    );
    let block_hash = payload.block().hash();
    let block_number = payload.block().number;

    let tip = pbh_tx_hashes[0];
    node.assert_new_block(tip, block_hash, block_number).await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_local_builder_gas_limit_applies_to_pool_admission() -> eyre::Result<()> {
    use alloy_consensus::Transaction;
    use alloy_eips::eip2718::Decodable2718;
    use jsonrpsee::{core::client::ClientT, rpc_params};

    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .builder_gas_limit(300_000)
        .http_api("eth,miner".parse()?)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    let (large, large_hash) = create_priority_transaction(0, 0, 0, 600_000, 100).await?;
    let (small, small_hash) = create_priority_transaction(1, 0, 0, 230_000, 1).await?;
    let (above_budget, above_budget_hash) =
        create_priority_transaction(2, 0, 0, 230_001, 100).await?;
    assert!(node.rpc.inject_tx(large.clone()).await.is_err());
    assert!(!node.inner.pool().contains(&large_hash));
    assert!(node.rpc.inject_tx(above_budget).await.is_err());
    assert!(!node.inner.pool().contains(&above_budget_hash));
    assert_eq!(node.rpc.inject_tx(small).await?, small_hash);

    let payload = node.advance_block().await?;
    node.assert_new_block(small_hash, payload.block().hash(), payload.block().number)
        .await?;

    let rpc = node
        .rpc_client()
        .ok_or_else(|| eyre!("missing loopback RPC"))?;
    let accepted: bool = rpc
        .request(
            "miner_setGasLimit",
            rpc_params![alloy_primitives::U64::from(900_000)],
        )
        .await?;
    assert!(accepted);
    assert_eq!(node.rpc.inject_tx(large.clone()).await?, large_hash);
    assert!(node.inner.pool().contains(&large_hash));

    let (queued_large, queued_large_hash) =
        create_priority_transaction(0, 2, 0, 600_000, 10).await?;
    let (queued_fits, queued_fits_hash) = create_priority_transaction(0, 3, 0, 230_000, 10).await?;
    assert_eq!(node.rpc.inject_tx(queued_large).await?, queued_large_hash);
    assert_eq!(node.rpc.inject_tx(queued_fits).await?, queued_fits_hash);
    let queued = node.inner.pool().queued_transactions();
    assert!(
        queued
            .iter()
            .any(|entry| *entry.hash() == queued_large_hash)
    );
    assert!(queued.iter().any(|entry| *entry.hash() == queued_fits_hash));

    let chain_id = CHAIN_SPEC.chain_id();
    let bundle = raw_pbh_bundle_bytes(4, 0, 0, U256::ZERO, chain_id).await;
    let bundle = OpTxEnvelope::decode_2718_exact(&bundle)?;
    let bundle = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
        tx(
            chain_id,
            Some(bundle.input().clone()),
            0,
            world_chain_test_utils::PBH_DEV_ENTRYPOINT,
            600_000,
        ),
        &EthereumWallet::from(signer(4)),
    )
    .await?;
    let bundle_hash = *bundle.tx_hash();
    let bundle: Bytes = bundle.encoded_2718().into();
    assert_eq!(node.rpc.inject_tx(bundle.clone()).await?, bundle_hash);

    let accepted: bool = rpc
        .request(
            "miner_setGasLimit",
            rpc_params![alloy_primitives::U64::from(300_000)],
        )
        .await?;
    assert!(accepted);
    assert!(!node.inner.pool().contains(&large_hash));
    assert!(!node.inner.pool().contains(&queued_large_hash));
    assert!(!node.inner.pool().contains(&bundle_hash));
    assert!(node.inner.pool().contains(&queued_fits_hash));
    assert!(node.rpc.inject_tx(large).await.is_err());
    assert!(node.rpc.inject_tx(bundle).await.is_err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_local_builder_gas_limit_keeps_transactions_for_the_next_block() -> eyre::Result<()> {
    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .flashblocks(false)
        .builder_gas_limit(160_000)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    let (first, first_hash) = create_priority_transaction(0, 0, 6_000, 90_000, 100).await?;
    let (second, second_hash) = create_priority_transaction(1, 0, 6_000, 90_000, 10).await?;
    assert_eq!(node.rpc.inject_tx(first).await?, first_hash);
    assert_eq!(node.rpc.inject_tx(second).await?, second_hash);

    let payload = node.advance_block().await?;
    node.assert_new_block(first_hash, payload.block().hash(), payload.block().number)
        .await?;
    assert!(node.inner.pool().contains(&second_hash));

    let payload = node.advance_block().await?;
    node.assert_new_block(second_hash, payload.block().hash(), payload.block().number)
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_local_builder_gas_limit_preserves_karst_transaction_cap() -> eyre::Result<()> {
    use world_chain_chainspec::WorldChainSpecBuilder;

    let gas = (1 << 24) + 1;
    let (raw, hash) = create_priority_transaction(0, 0, 0, gas, 10).await?;
    let mut genesis = CHAIN_SPEC.genesis().clone();
    genesis
        .alloc
        .get_mut(&signer(0).address())
        .ok_or_else(|| eyre!("missing fixture sender"))?
        .balance = U256::from(2_000_000_000_000_000_000u128);
    for karst in [false, true] {
        let spec = WorldChainSpecBuilder::default()
            .chain(CHAIN_SPEC.chain)
            .genesis(genesis.clone());
        let spec = if karst {
            spec.karst_activated()
        } else {
            spec.jovian_activated()
        };
        let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
            .builder_gas_limit(20_000_000)
            .rpc_tx_fee_cap(0)
            .chain_spec(Arc::new(spec.build()))
            .build()
            .setup::<WorldChainDefaultContext>()
            .await?;
        let node = &mut nodes[0].node;
        if karst {
            assert!(node.rpc.inject_tx(raw.clone()).await.is_err());
        } else {
            assert_eq!(node.rpc.inject_tx(raw.clone()).await?, hash);
        }
        assert_eq!(node.inner.pool().contains(&hash), !karst);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_forwarding_pool_accepts_transactions_over_the_local_builder_limit() -> eyre::Result<()>
{
    let (raw, hash) = create_priority_transaction(0, 0, 0, 600_000, 100).await?;
    let received = Arc::new(AtomicBool::new(false));
    let mut rpc = jsonrpsee::RpcModule::new(received.clone());
    rpc.register_method("eth_sendRawTransaction", move |_, received, _| {
        received.store(true, Ordering::SeqCst);
        Ok::<_, jsonrpsee::types::ErrorObjectOwned>(hash)
    })?;
    let server = jsonrpsee::server::ServerBuilder::default()
        .build("127.0.0.1:0")
        .await?;
    let url = format!("http://{}", server.local_addr()?);
    let mock = server.start(rpc);
    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .builder_gas_limit(300_000)
        .sequencer_url(url)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    assert_eq!(node.rpc.inject_tx(raw).await?, hash);
    assert!(received.load(Ordering::SeqCst));
    mock.stop()?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_pool_applies_operator_transaction_limits() -> eyre::Result<()> {
    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .tx_pool_args(reth_node_core::args::TxPoolArgs {
            max_tx_input_bytes: 256,
            max_tx_gas_limit: Some(300_000),
            minimum_priority_fee: Some(10),
            ..Default::default()
        })
        .rpc_tx_fee_cap(200_000 * 100_000_000_010u128)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    for (input, gas, tip, expected) in [
        (256, 200_000, 10, "oversized data"),
        (0, 300_001, 10, "exceeds max transaction gas limit"),
        (0, 200_001, 10, "exceeds the configured cap"),
        (0, 200_000, 9, "priority fee below minimum"),
    ] {
        let (raw, hash) = create_priority_transaction(0, 0, input, gas, tip).await?;
        let error = node.rpc.inject_tx(raw).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(!node.inner.pool().contains(&hash));
    }
    let (valid, hash) = create_priority_transaction(0, 0, 0, 200_000, 10).await?;
    assert_eq!(node.rpc.inject_tx(valid).await?, hash);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_pool_revalidates_transactions_restored_at_startup() -> eyre::Result<()> {
    use reth_transaction_pool::{TransactionOrigin, maintain::TxBackup};

    let (fits, fits_hash) = create_priority_transaction(0, 0, 0, 230_000, 10).await?;
    let (too_large, too_large_hash) = create_priority_transaction(1, 0, 0, 230_001, 10).await?;
    let directory = tempfile::tempdir()?;
    let enabled_path = directory.path().join("custom-backup");
    let disabled_root = directory.path().join("disabled");
    let disabled_datadir = disabled_root.join("0");
    let disabled_path = disabled_datadir.join("txpool-transactions-backup.rlp");
    let backup = serde_json::to_vec(&[
        TxBackup {
            rlp: fits,
            origin: TransactionOrigin::Local,
        },
        TxBackup {
            rlp: too_large,
            origin: TransactionOrigin::Local,
        },
    ])?;
    std::fs::write(&enabled_path, &backup)?;
    std::fs::create_dir_all(&disabled_datadir)?;
    std::fs::write(&disabled_path, &backup)?;

    for (disabled, path) in [(false, enabled_path), (true, disabled_path)] {
        let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
            .builder_gas_limit(300_000)
            .maybe_data_dir(disabled.then_some(disabled_root.clone()))
            .tx_pool_args(reth_node_core::args::TxPoolArgs {
                disable_transactions_backup: disabled,
                transactions_backup_path: (!disabled).then(|| path.clone()),
                ..Default::default()
            })
            .build()
            .setup::<WorldChainDefaultContext>()
            .await?;
        let node = &mut nodes[0].node;
        if disabled {
            // Progress with the task configured off and confirm its input was never consumed.
            node.advance_block().await?;
            assert!(path.exists());
        } else {
            tokio::time::timeout(Duration::from_secs(3), async {
                while path.exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
        }
        assert_eq!(node.inner.pool().contains(&fits_hash), !disabled);
        assert!(!node.inner.pool().contains(&too_large_hash));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_enforces_block_uncompressed_size_limit() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (tx1, tx1_hash) = create_priority_transaction(0, 0, 50_000, 600_000, 100).await?;
    let (tx_small, tx_small_hash) = create_priority_transaction(1, 0, 30_000, 400_000, 95).await?;
    let (tx2, tx2_hash) = create_priority_transaction(2, 0, 50_000, 600_000, 90).await?;
    let (tx3, tx3_hash) = create_priority_transaction(3, 0, 50_000, 600_000, 80).await?;

    let block_uncompressed_size_limit =
        TX_SET_L1_BLOCK.len() as u64 + tx1.len() as u64 + tx_small.len() as u64;

    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .block_uncompressed_size_limit(block_uncompressed_size_limit)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;

    assert_eq!(node.rpc.inject_tx(tx1.clone()).await?, tx1_hash);
    assert_eq!(node.rpc.inject_tx(tx_small.clone()).await?, tx_small_hash);
    assert_eq!(node.rpc.inject_tx(tx2.clone()).await?, tx2_hash);
    assert_eq!(node.rpc.inject_tx(tx3.clone()).await?, tx3_hash);

    let block1 = node.advance_block().await?;
    assert!(
        block1
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx1_hash),
        "tx1 should be included in block 1"
    );
    assert!(
        block1
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx_small_hash),
        "tx_small should fit in block 1"
    );
    assert!(
        !block1
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx2_hash),
        "tx2 should go to a later block"
    );
    assert!(
        !block1
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx3_hash),
        "tx3 should go to a later block"
    );

    let block2 = node.advance_block().await?;
    assert!(
        block2
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx2_hash),
        "tx2 should be included in block 2"
    );
    assert!(
        !block2
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx3_hash),
        "tx3 should still go after block 2"
    );

    let block3 = node.advance_block().await?;
    assert!(
        block3
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx3_hash),
        "tx3 should be included in block 3"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_without_block_uncompressed_size_limit_includes_all_transactions() -> eyre::Result<()>
{
    reth_tracing::init_test_tracing();

    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(false)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;

    let (tx1, tx1_hash) = create_priority_transaction(0, 0, 50_000, 600_000, 100).await?;
    let (tx2, tx2_hash) = create_priority_transaction(1, 0, 50_000, 600_000, 90).await?;
    let (tx3, tx3_hash) = create_priority_transaction(2, 0, 50_000, 600_000, 80).await?;

    assert_eq!(node.rpc.inject_tx(tx1).await?, tx1_hash);
    assert_eq!(node.rpc.inject_tx(tx2).await?, tx2_hash);
    assert_eq!(node.rpc.inject_tx(tx3).await?, tx3_hash);

    let block = node.advance_block().await?;
    assert!(
        block
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx1_hash),
        "tx1 should be included"
    );
    assert!(
        block
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx2_hash),
        "tx2 should be included"
    );
    assert!(
        block
            .block()
            .body()
            .transactions
            .iter()
            .any(|tx| *tx.tx_hash() == tx3_hash),
        "tx3 should be included"
    );

    Ok(())
}

/// Sign a transaction that burns real gas via non-zero calldata, carrying an explicit `gas_limit`.
///
/// Under Prague (EIP-7623, active at Karst) every non-zero calldata byte costs a flat 40 gas, so
/// `calldata_len` deterministically dials the transaction's *actual* (pre-refund) gas consumption,
/// while `gas_limit` is what the builder reserves against the block limit. Accumulating real gas is
/// what makes the reservation gate in `WorldChainPayloadBuilderCtx::execute_best_transactions`
/// actually engage — a plain transfer (21k) never grows `cumulative_evm_gas_used` enough to matter.
async fn signed_gas_burner(
    signer_index: u32,
    nonce: u64,
    calldata_len: usize,
    gas_limit: u64,
) -> eyre::Result<(Bytes, B256)> {
    let mut tx_request = tx(
        CHAIN_SPEC.chain.id(),
        Some(Bytes::from(vec![1u8; calldata_len])),
        nonce,
        Address::random(),
        gas_limit,
    );
    tx_request.value = Some(U256::from(1));
    // Keep the fuzzed gas limits below the node's 1 ETH transaction fee cap.
    tx_request.max_fee_per_gas = Some(100_000_000_000);
    tx_request.max_priority_fee_per_gas = Some(100_000_000_000);

    let wallet = EthereumWallet::from(signer(signer_index));
    let signed =
        <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(tx_request, &wallet)
            .await?;

    Ok((signed.encoded_2718().into(), *signed.tx_hash()))
}

/// Fuzz transaction gas through the real `WorldChainPayloadBuilder` / `WorldChainPayloadBuilderCtx`
/// payload-building path **with flashblocks enabled**, deliberately overcommitting a block so the
/// gas-limit overflow is caught at *validation* time (the reservation gate) rather than surfacing
/// during the critical execution path.
///
/// The validator-side prop tests in `crate::fuzz` fuzz gas limits against the parallel BAL execution
/// strategy. This is the producer-side counterpart: it drives gas-heavy transactions through the
/// flashblocks builder via [`EngineDriver`], so `execute_best_transactions`' reservation logic is
/// stressed *across* the chained flashblocks that make up each block (the continuation-build
/// accounting that carries `cumulative_evm_gas_used` forward — the focus of this branch's fix).
///
/// Each transaction burns a fuzzed amount of real gas via non-zero calldata and carries a fuzzed,
/// over-provisioned `gas_limit`. The total real gas injected far exceeds one block, forcing the
/// builder to stop including transactions before the block overflows. Invariants:
///
/// 1. **Caps at validation, never overflows** – every built block reports `gas_used <= gas_limit`.
///    The builder must reject the over-the-limit transaction at the `is_tx_over_limits` gate, not by
///    failing mid-execution.
/// 2. **Validator accepts every block** – the driver canonicalizes each block via `newPayload`; a
///    block that overflowed (or a builder that mis-accounted gas) would be rejected there. Reaching
///    the end means the builder produced only valid blocks.
/// 3. **The gate actually engaged** – the load spills across multiple blocks and at least one block
///    fills close to the limit, proving the overflow path was exercised rather than trivially fitting.
/// 4. **No transaction is wrongly dropped** – deferred transactions drain over subsequent blocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_payload_builder_fuzzed_gas_limits_flashblocks() -> eyre::Result<()> {
    use std::sync::Mutex;

    reth_tracing::init_test_tracing();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Constrain the built block to the genesis gas limit (30M, an unchanged value FCU accepts) so a
    // modest number of gas-heavy transactions overcommits it and forces the reservation gate to fire.
    const BLOCK_GAS_LIMIT: u64 = 30_000_000;
    // Distinct funded senders (res/genesis.json funds 20 test-mnemonic accounts); signer 0 is skipped
    // because the e2e chain spec funds it with only 0.1 ETH. Each sends one nonce-0 transaction.
    const SENDERS: u32 = 12;
    // Cycles to fully drain the overcommitted load.
    const NUM_BLOCKS: usize = 5;
    const BLOCK_INTERVAL: Duration = Duration::from_millis(2000);

    let (_, nodes, _tasks, mut env, _spammer) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let builder_context = nodes[0].ext_context.clone().unwrap();
    let block_hash = nodes[0].node.block_hash(0);
    let chain_spec = nodes[0].node.inner.chain_spec().clone();

    for node in &nodes {
        node.node.update_forkchoice(block_hash, block_hash).await?;
    }

    // Deterministic runner so a failure reproduces from the same seed.
    let mut runner = TestRunner::deterministic();
    // Fuzz the real gas burned (via calldata length) and the over-provisioned headroom independently.
    // At 40 gas/non-zero-byte each tx burns ~3.2M–4.4M real gas, so SENDERS of them (~46M) overcommit
    // the 30M block; declared gas_limit always covers the floor cost (21k + 40*len) and stays below
    // the block limit so the pool accepts every tx.
    let calldata_len_strategy = 80_000usize..=110_000usize;
    let headroom_strategy = 0u64..=3_000_000u64;

    let mut injected: HashSet<Bytes> = HashSet::new();
    for signer_index in 1..=SENDERS {
        let calldata_len = calldata_len_strategy
            .new_tree(&mut runner)
            .expect("calldata strategy should produce a value")
            .current();
        let headroom = headroom_strategy
            .new_tree(&mut runner)
            .expect("headroom strategy should produce a value")
            .current();
        // Floor cost (21k + 40*len) plus slack, plus fuzzed over-provisioning.
        let gas_limit = 40 * calldata_len as u64 + 100_000 + headroom;
        let (raw, _hash) = signed_gas_burner(signer_index, 0, calldata_len, gas_limit).await?;
        nodes[0].node.rpc.inject_tx(raw.clone()).await?;
        injected.insert(raw);
    }

    let injected = Arc::new(injected);
    // Every user tx observed across all built blocks.
    let included: Arc<Mutex<HashSet<Bytes>>> = Arc::new(Mutex::new(HashSet::new()));
    // Per-block (gas_used, gas_limit, user_tx_count).
    let stats: Arc<Mutex<Vec<(u64, u64, usize)>>> = Arc::new(Mutex::new(Vec::new()));

    let builder_vk = builder_context
        .flashblocks_handle
        .builder_sk()
        .unwrap()
        .verifying_key();

    let authorization_gen =
        move |parent_hash: B256, attrs: reth_optimism_payload_builder::OpPayloadAttrs| {
            let authorizer_sk = ed25519_dalek::SigningKey::from_bytes(&[0; 32]);
            let payload_id = force_op_payload_id_v3(attrs.payload_id(&parent_hash));
            world_chain_primitives::p2p::Authorization::new(
                payload_id,
                attrs.payload_attributes.timestamp,
                &authorizer_sk,
                builder_vk,
            )
        };

    let mut driver = world_chain_test_utils::e2e_harness::actions::EngineDriver {
        builder_idx: 0,
        follower_idxs: vec![],
        initial_parent_hash: Some(block_hash),
        num_blocks: NUM_BLOCKS,
        block_interval: BLOCK_INTERVAL,
        flashblocks: true,
        authorization_gen,
        attributes_gen: Box::new({
            let chain_spec = chain_spec.clone();
            move |_block_number, timestamp| {
                let eip1559 = encode_eip1559_params(chain_spec.as_ref(), timestamp)?;
                let mut attrs = build_payload_attributes(
                    timestamp,
                    eip1559,
                    Some(vec![TX_SET_L1_BLOCK.clone()]),
                );
                attrs.0.gas_limit = Some(BLOCK_GAS_LIMIT);
                Ok(attrs)
            }
        }),
        during_build: None,
        on_block: Some(Box::new({
            let injected = injected.clone();
            let included = included.clone();
            let stats = stats.clone();
            move |_block_num, payload| {
                let injected = injected.clone();
                let included = included.clone();
                let stats = stats.clone();

                let inner = &payload
                    .execution_payload
                    .payload_inner
                    .payload_inner
                    .payload_inner;
                let gas_used = inner.gas_used;
                let gas_limit = inner.gas_limit;
                let transactions = inner.transactions.clone();

                Box::pin(async move {
                    let mut included = included.lock().unwrap();
                    let mut user_txs = 0;
                    for raw in &transactions {
                        if injected.contains(raw) {
                            included.insert(raw.clone());
                            user_txs += 1;
                        }
                    }
                    stats.lock().unwrap().push((gas_used, gas_limit, user_txs));
                    Ok(())
                })
            }
        })),
    };

    driver.execute(&mut env).await?;

    let stats = stats.lock().unwrap();

    // Invariant 1: the builder caps every block at its gas limit. A correct reservation gate stops
    // including transactions *before* the block overflows; it never produces gas_used > gas_limit.
    for (i, (gas_used, gas_limit, _)) in stats.iter().enumerate() {
        assert!(
            gas_used <= gas_limit,
            "block {i}: gas_used {gas_used} exceeds gas_limit {gas_limit}",
        );
    }

    // Invariant 2: the driver canonicalized every block via newPayload, so reaching here means the
    // validator accepted each block — an overflow would have surfaced as an Invalid status, i.e. it
    // is caught at validation time rather than crashing the critical execution path.

    // Invariant 3: the fuzzed load genuinely overcommitted a single block, so the gate had to defer
    // transactions across blocks and at least one block filled close to the limit.
    let block_gas_limit = stats.first().map(|(_, l, _)| *l).unwrap_or(BLOCK_GAS_LIMIT);
    let blocks_with_user_txs = stats.iter().filter(|(_, _, n)| *n > 0).count();
    assert!(
        blocks_with_user_txs >= 2,
        "expected the overcommitted load to spill across >= 2 blocks, got {blocks_with_user_txs}",
    );
    let max_gas_used = stats.iter().map(|(g, _, _)| *g).max().unwrap_or(0);
    assert!(
        max_gas_used > block_gas_limit / 2,
        "expected at least one block to fill past half its gas limit; max gas_used was {max_gas_used} of {block_gas_limit}",
    );

    // Invariant 4: deferred transactions are never dropped — they all drain across the driven blocks.
    let included = included.lock().unwrap();
    assert_eq!(
        included.len(),
        injected.len(),
        "{} of {} fuzzed transactions were never included across {NUM_BLOCKS} blocks",
        injected.len() - included.len(),
        injected.len(),
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_invalidate_dup_tx_and_nullifier() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (_signers, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(false)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    let signer = 0;
    let raw_tx = raw_pbh_bundle_bytes(signer, 0, 0, U256::ZERO, CHAIN_SPEC.chain_id()).await;
    node.rpc.inject_tx(raw_tx.clone()).await?;
    let dup_pbh_hash_res = node.rpc.inject_tx(raw_tx.clone()).await;
    assert!(dup_pbh_hash_res.is_err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_dup_pbh_nonce() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (_signers, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(false)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let node = &mut nodes[0].node;
    let signer = 0;

    let raw_tx_0 = raw_pbh_bundle_bytes(signer, 0, 0, U256::ZERO, CHAIN_SPEC.chain_id()).await;
    node.rpc.inject_tx(raw_tx_0.clone()).await?;
    let raw_tx_1 = raw_pbh_bundle_bytes(signer, 0, 0, U256::ZERO, CHAIN_SPEC.chain_id()).await;

    // Now that the nullifier has successfully been stored in
    // the `ExecutedPbhNullifierTable`, inserting a new tx with the
    // same pbh_nonce should fail to validate.
    assert!(node.rpc.inject_tx(raw_tx_1.clone()).await.is_err());

    let payload = node.advance_block().await?;

    // One transaction should be successfully validated
    // and included in the block.
    assert_eq!(payload.block().body().transactions.len(), 2);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_flashblocks() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const TRANSACTIONS_PER_FLASHBLOCK: u64 = 20;

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Builder and Follower
    let (_, mut nodes, _tasks, mut flashblocks_env, tx_spammer) = WorldChainTestBuilder::builder()
        .nodes(2)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    // Verifier
    let (_, basic_nodes, _tasks, mut basic_env, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let basic_worldchain_node = &basic_nodes[0];

    let [builder_node, _follower_node] = &mut nodes[..] else {
        unreachable!()
    };

    let builder_context = builder_node.ext_context.clone();
    let rpc_url = builder_node.node.rpc_url();

    tx_spammer.spawn(TRANSACTIONS_PER_FLASHBLOCK, rpc_url);

    let block_hash = builder_node.node.block_hash(0);
    let block_hash_basic = basic_worldchain_node.node.block_hash(0);

    assert_eq!(block_hash, block_hash_basic);

    let authorization_generator =
        world_chain_test_utils::e2e_harness::setup::create_authorization_generator(
            block_hash,
            builder_context
                .clone()
                .unwrap()
                .flashblocks_handle
                .builder_sk()
                .unwrap()
                .verifying_key(),
        );

    let timestamp = world_chain_test_utils::e2e_harness::setup::current_timestamp();

    let eip1559_params = world_chain_test_utils::e2e_harness::setup::encode_eip1559_params(
        builder_node.node.inner.chain_spec().as_ref(),
        timestamp,
    )?;

    let attributes = world_chain_test_utils::e2e_harness::setup::build_payload_attributes(
        timestamp,
        eip1559_params,
        Some(vec![
            world_chain_test_utils::e2e_harness::setup::TX_SET_L1_BLOCK.clone(),
        ]),
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel(1);

    let _tx = tx.clone();

    let mine_block = world_chain_test_utils::e2e_harness::actions::AssertMineBlock::new(
        0,
        None,
        attributes,
        authorization_generator,
        std::time::Duration::from_millis(3000),
        true,
        tx,
    )
    .await;

    let cannon_flashblocks_stream = Box::pin(
        builder_context
            .as_ref()
            .unwrap()
            .flashblocks_handle
            .flashblock_stream(),
    );

    let validation_stream =
        world_chain_test_utils::e2e_harness::actions::FlashblocksValidatonStream {
            beacon_engine_handles: vec![
                basic_worldchain_node
                    .node
                    .inner
                    .consensus_engine_handle()
                    .clone()
                    .into(),
            ],
            flashblocks_stream: cannon_flashblocks_stream,
            validation_hook: Some(Arc::new(move |status: PayloadStatusEnum| {
                info!(target: "test", "Flashblock validated with status: {:?}", status);
                assert_eq!(status, PayloadStatusEnum::Valid);
                Ok(())
            })),
            chain_spec: basic_worldchain_node.node.inner.chain_spec().clone(),
        };

    // Run mining and validation concurrently - validation must be listening
    // while mining produces flashblocks, otherwise they'll be missed
    tokio::spawn(async move {
        let mut mine_action = mine_block;
        mine_action.execute(&mut flashblocks_env).await
    });

    tokio::spawn(async move {
        let mut validation_action = validation_stream;
        validation_action.execute(&mut basic_env).await
    });

    // Wait for mining to complete
    rx.recv()
        .await
        .ok_or(eyre!("failed to receive mined block"))?;

    Ok(())
}

async fn assert_receipt_l1_costs(
    clients: Vec<jsonrpsee::http_client::HttpClient>,
    expected: Vec<(B256, u128, u128)>,
    canonical_block: u64,
) -> eyre::Result<()> {
    use jsonrpsee::{core::client::ClientT, rpc_params};

    for (node_idx, rpc) in clients.into_iter().enumerate() {
        let block_number: alloy_primitives::U64 =
            rpc.request("eth_blockNumber", rpc_params![]).await?;
        assert_eq!(block_number.to::<u64>(), canonical_block);

        for (hash, l1_fee, l1_gas_used) in &expected {
            let receipt = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let receipt: Option<op_alloy_rpc_types::OpTransactionReceipt> = rpc
                        .request("eth_getTransactionReceipt", rpc_params![hash])
                        .await?;
                    if let Some(receipt) = receipt {
                        break Ok::<_, eyre::Report>(receipt);
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .map_err(|_| eyre!("node {node_idx}: timed out waiting for receipt {hash} at canonical block {canonical_block}"))??;
            assert_eq!(receipt.inner.block_number, Some(1));
            assert_eq!(receipt.l1_block_info.l1_fee, Some(*l1_fee));
            assert_eq!(receipt.l1_block_info.l1_gas_used, Some(*l1_gas_used));
        }

        // Batch conversion must not reuse one transaction's cached L1 cost for another.
        let block_tag = if canonical_block == 0 {
            "pending"
        } else {
            "latest"
        };
        let receipts: Vec<op_alloy_rpc_types::OpTransactionReceipt> = rpc
            .request("eth_getBlockReceipts", rpc_params![block_tag])
            .await?;
        for (hash, l1_fee, l1_gas_used) in &expected {
            let receipt = receipts
                .iter()
                .find(|receipt| receipt.inner.transaction_hash == *hash)
                .ok_or_else(|| eyre!("missing block receipt for {hash}"))?;
            assert_eq!(receipt.l1_block_info.l1_fee, Some(*l1_fee));
            assert_eq!(receipt.l1_block_info.l1_gas_used, Some(*l1_gas_used));
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_eth_api_receipt() -> eyre::Result<()> {
    use alloy_eips::eip2718::Decodable2718;
    use reth_optimism_evm::l1::{RethL1BlockInfo, extract_l1_info_from_tx};

    reth_tracing::init_test_tracing();

    let (_, nodes, _tasks, mut env, _spammer) = WorldChainTestBuilder::builder()
        .nodes(3)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let block_hash = nodes[0].node.block_hash(0);
    for node in &nodes {
        node.node.update_forkchoice(block_hash, block_hash).await?;
    }
    let builder_vk = nodes[0]
        .ext_context
        .as_ref()
        .unwrap()
        .flashblocks_handle
        .builder_sk()
        .unwrap()
        .verifying_key();
    let authorization_generator =
        world_chain_test_utils::e2e_harness::setup::create_authorization_generator(
            block_hash, builder_vk,
        );
    let timestamp = world_chain_test_utils::e2e_harness::setup::current_timestamp() + 2;
    let chain_spec = nodes[0].node.inner.chain_spec().clone();

    // Give the Ecotone fixture a nonzero base fee and scalar.
    let deposit = OpTxEnvelope::decode_2718(&mut TX_SET_L1_BLOCK.as_ref())?;
    let mut deposit = deposit.as_deposit().unwrap().inner().clone();
    let mut input = deposit.input.to_vec();
    input[4..8].copy_from_slice(&1_000_000u32.to_be_bytes());
    input[36..68].copy_from_slice(&U256::from(1_000_000_000u64).to_be_bytes::<32>());
    deposit.input = input.into();
    let deposit = OpTxEnvelope::Deposit(alloy_primitives::Sealed::new(deposit));

    let mut expected = Vec::new();
    for (nonce, calldata_len, gas_limit) in [(0, 0, 21_000), (1, 50_000, 600_000)] {
        let (raw, hash) =
            create_priority_transaction(0, nonce, calldata_len, gas_limit, 100).await?;
        // Each transaction gets fresh L1 information, independent of the receipt converter's cache.
        let mut l1_info = extract_l1_info_from_tx(&deposit)?;
        let fee = l1_info.l1_tx_data_fee(chain_spec.as_ref(), timestamp, &raw, false)?;
        let gas = l1_info.l1_data_gas(chain_spec.as_ref(), timestamp, &raw)?;
        expected.push((hash, fee.to::<u128>(), gas.to::<u128>()));
        assert_eq!(nodes[0].node.rpc.inject_tx(raw).await?, hash);
    }
    assert!(expected[0].1 > 0);
    assert!(expected[0].2 > 0);
    assert_ne!(expected[0].1, expected[1].1);
    assert_ne!(expected[0].2, expected[1].2);

    let attributes = build_payload_attributes(
        timestamp,
        encode_eip1559_params(chain_spec.as_ref(), timestamp)?,
        Some(vec![deposit.encoded_2718().into()]),
    );
    let clients: Vec<_> = env
        .node_clients
        .iter()
        .map(|client| client.rpc.clone())
        .collect();
    let pending_clients = vec![clients[0].clone()];
    let pending_expected = expected.clone();
    let mut driver = world_chain_test_utils::e2e_harness::actions::EngineDriver {
        builder_idx: 0,
        follower_idxs: vec![1, 2],
        initial_parent_hash: Some(block_hash),
        num_blocks: 1,
        block_interval: Duration::from_secs(2),
        flashblocks: true,
        authorization_gen: move |_, attrs| authorization_generator(attrs),
        attributes_gen: Box::new(move |_, _| Ok(attributes.clone())),
        during_build: Some(Box::new(move |_| {
            Box::pin(assert_receipt_l1_costs(
                pending_clients.clone(),
                pending_expected.clone(),
                0,
            ))
        })),
        on_block: Some(Box::new(move |_, _| {
            Box::pin(assert_receipt_l1_costs(
                clients.clone(),
                expected.clone(),
                1,
            ))
        })),
    };
    tokio::time::timeout(Duration::from_secs(30), driver.execute(&mut env)).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_eth_api_call() -> eyre::Result<()> {
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let (_, nodes, _tasks, mut env, _) = WorldChainTestBuilder::builder()
        .nodes(3)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let ext_context = nodes[0].ext_context.clone();
    let block_hash = nodes[0].node.block_hash(0);

    let authorization_generator =
        world_chain_test_utils::e2e_harness::setup::create_authorization_generator(
            block_hash,
            ext_context
                .unwrap()
                .flashblocks_handle
                .builder_sk()
                .unwrap()
                .verifying_key(),
        );

    let timestamp = world_chain_test_utils::e2e_harness::setup::current_timestamp();
    let (sender, _rx) = tokio::sync::mpsc::channel(1);

    // 200ms backoff should be enough time to fetch the pending receipt
    let mut mock_tx: TransactionRequest = tx(
        nodes[0].node.inner.chain_spec().chain_id(),
        None,
        0,
        Address::ZERO,
        21_000,
    )
    .value(U256::from(100_000_000_000_000_000u64))
    .from(account(0));

    let wallet = EthereumWallet::from(signer(0));
    let raw_tx =
        world_chain_test_utils::e2e_harness::setup::sign_transaction(mock_tx.clone(), &wallet)
            .await;

    let attributes = world_chain_test_utils::e2e_harness::setup::build_payload_attributes(
        timestamp,
        b64!("0000000800000008"),
        Some(vec![raw_tx.clone()]),
    );

    let mine_block = world_chain_test_utils::e2e_harness::actions::AssertMineBlock::new(
        0,
        None,
        attributes,
        authorization_generator,
        std::time::Duration::from_millis(2000),
        true,
        sender,
    )
    .await;

    let (tx, mut rx) = tokio::sync::mpsc::channel(3);

    mock_tx.value = Some(U256::from(1));
    mock_tx.nonce = None;

    let eth_call =
        world_chain_test_utils::e2e_harness::actions::EthCall::new(mock_tx, vec![0, 1, 2], 200, tx);

    let mut action =
        world_chain_test_utils::e2e_harness::actions::EthApiAction::new(mine_block, eth_call);

    action.execute(&mut env).await?;

    let call_results = rx.recv().await.expect("should receive call results");

    for call_result in call_results {
        assert_eq!(call_result.as_ref(), b"");
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_op_api_supported_capabilities_call() -> eyre::Result<()> {
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let (_, _nodes, _tasks, mut env, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let (tx, mut rx) = tokio::sync::mpsc::channel(1);

    let mut action =
        world_chain_test_utils::e2e_harness::actions::SupportedCapabilitiesCall::new(tx);

    action.execute(&mut env).await?;

    let call_results = rx.recv().await.expect("should receive call results");

    assert_eq!(call_results, vec!["flashblocksv1".to_string()]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_debug_trace_call_prestate_keeps_code_hash_with_code_disabled() -> eyre::Result<()> {
    use jsonrpsee::{core::client::ClientT, rpc_params};
    use serde_json::{Value, json};

    let (_, nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .flashblocks(false)
        .http_api("debug".parse()?)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let rpc = nodes[0]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("missing loopback RPC"))?;
    let target = Address::with_last_byte(0x71);
    let address = format!("{target:#x}");
    let code = Bytes::from_static(&[0x00]);
    let call = TransactionRequest::default()
        .from(account(0))
        .to(target)
        .gas_limit(100_000);

    for disable_code in [false, true] {
        let options = json!({
            "tracer": "prestateTracer",
            "tracerConfig": { "disableCode": disable_code },
            "stateOverrides": { (&address): { "code": &code } },
        });
        let prestate: Value = rpc
            .request("debug_traceCall", rpc_params![&call, "latest", options])
            .await?;
        let account = &prestate[&address];
        assert_eq!(
            account["codeHash"],
            json!(alloy_primitives::keccak256(&code))
        );
        assert_eq!(
            account.get("code"),
            (!disable_code).then(|| json!(code)).as_ref()
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_eth_block_by_hash_pending() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let (_, nodes, _tasks, mut env, spammer) = WorldChainTestBuilder::builder()
        .nodes(2)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let ext_context = nodes[0].ext_context.clone();
    let block_hash = nodes[0].node.block_hash(0);

    let authorization_generator =
        world_chain_test_utils::e2e_harness::setup::create_authorization_generator(
            block_hash,
            ext_context
                .unwrap()
                .flashblocks_handle
                .builder_sk()
                .unwrap()
                .verifying_key(),
        );

    spammer.spawn(20, nodes[0].node.rpc_url());

    let cannon_flashblocks_stream = nodes[0]
        .ext_context
        .clone()
        .unwrap()
        .flashblocks_handle
        .flashblock_stream();

    let (sender, mut rx) = tokio::sync::mpsc::channel(1);
    let timestamp = world_chain_test_utils::e2e_harness::setup::current_timestamp();
    let eip1559_params =
        encode_eip1559_params(nodes[0].node.inner.chain_spec().as_ref(), timestamp)?;

    // Note: Using a fixed timestamp for deterministic block hash in this test
    let attributes = build_payload_attributes(
        timestamp,
        eip1559_params,
        Some(vec![TX_SET_L1_BLOCK.clone()]),
    );

    let mine_block = world_chain_test_utils::e2e_harness::actions::AssertMineBlock::new(
        0,
        None,
        attributes,
        authorization_generator,
        std::time::Duration::from_millis(2000),
        true,
        sender,
    )
    .await;

    let blocks_found = Arc::new(AtomicUsize::new(0));
    let blocks_counter = blocks_found.clone();
    let eth_block_by_hash = world_chain_test_utils::e2e_harness::actions::GetBlockByHash::new(
        vec![0, 1],
        cannon_flashblocks_stream,
    )
    .on_blocks(move |blocks| {
        world_chain_test_utils::e2e_harness::actions::assert::all_some(
            &blocks,
            "pending block by hash",
        )?;
        blocks_counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });

    let mut action = world_chain_test_utils::e2e_harness::actions::EthApiAction::new(
        mine_block,
        eth_block_by_hash,
    );
    let fut = async {
        let _ = action.execute(&mut env).await;
    };

    futures::future::select(Box::pin(fut), Box::pin(rx.recv())).await;

    Ok(())
}

// Transaction Propagation Tests

/// Test default transaction propagation behavior without tx_peers configuration
///
/// Verifies that without tx_peers configuration, transactions propagate to ALL connected peers
/// using Reth's default TransactionPropagationKind::All policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_default_propagation_policy() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // Spin up 3 nodes WITHOUT tx_peers configuration
    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(3)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let [node_0_ctx, node_1_ctx, node_2_ctx] = &mut nodes[..] else {
        unreachable!()
    };

    // Set nodes to Idle state to enable transaction propagation
    node_0_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);
    node_1_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);
    node_2_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);

    tokio::time::sleep(Duration::from_secs(2)).await;

    // Create and inject transaction into Node 0
    let (raw_tx, tx_hash) =
        world_chain_test_utils::e2e_harness::setup::create_test_transaction(0, 0).await;

    let result = node_0_ctx.node.rpc.inject_tx(raw_tx).await;
    assert!(result.is_ok(), "Transaction should be accepted by Node 0");

    tokio::time::sleep(Duration::from_secs(5)).await;

    assert!(
        node_0_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction should be in Node 0's pool"
    );

    assert!(
        node_1_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction SHOULD propagate to Node 1 with default policy (TransactionPropagationKind::All)"
    );

    assert!(
        node_2_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction SHOULD propagate to Node 2 with default policy (TransactionPropagationKind::All)"
    );

    Ok(())
}

/// Test selective transaction propagation with tx_peers configuration
///
/// Verifies that with tx_peers configuration, transactions only propagate to whitelisted peers
/// using WorldChainTransactionPropagationPolicy.
///
/// Setup:
/// - Node 0: no tx_peers (default propagation)
/// - Node 1: tx_peers = [Node 0] (only propagates to Node 0)
/// - Node 2: tx_peers = [Node 0, Node 1] (propagates to both)
///
/// Test Part 1:
/// - Inject tx into Node 1 -> should propagate to Node 0 only
/// - Node 2 should NOT receive it (not in Node 1's whitelist)
///
/// Test Part 2:
/// - Inject tx into Node 2 -> should propagate to both Node 0 and Node 1
/// - Verifies multi-peer whitelist works correctly
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_selective_propagation_policy() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // We disconnect Node 0 from Node 2 to prevent multi-hop forwarding in Part 1
    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(3)
        .flashblocks(true)
        .tx_peers(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let [node_0_ctx, node_1_ctx, node_2_ctx] = &mut nodes[..] else {
        unreachable!()
    };

    let node_0_peer_id = node_0_ctx.node.network.record().id;
    let node_1_peer_id = node_1_ctx.node.network.record().id;
    let node_2_peer_id = node_2_ctx.node.network.record().id;

    // Set nodes to Idle state to enable transaction propagation
    use reth_network_api::Peers;
    node_0_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);
    node_1_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);
    node_2_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);

    // Disconnect Node 0 from Node 2 to prevent multi-hop forwarding
    node_0_ctx
        .node
        .inner
        .network
        .disconnect_peer(node_2_peer_id);
    node_2_ctx
        .node
        .inner
        .network
        .disconnect_peer(node_0_peer_id);

    tokio::time::sleep(Duration::from_secs(2)).await;

    // Create and inject transaction into Node 1 (which has tx_peers = [Node 0 only])
    let (raw_tx, tx_hash) =
        world_chain_test_utils::e2e_harness::setup::create_test_transaction(0, 0).await;

    let result = node_1_ctx.node.rpc.inject_tx(raw_tx).await;
    assert!(result.is_ok(), "Transaction should be accepted by Node 1");

    tokio::time::sleep(Duration::from_secs(3)).await;

    assert!(
        node_1_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction should be in Node 1's pool"
    );

    assert!(
        node_0_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction SHOULD propagate to Node 0 (whitelisted in Node 1's tx_peers)"
    );

    assert!(
        !node_2_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction should NOT propagate to Node 2 (NOT in Node 1's tx_peers whitelist)"
    );

    // Part 2: Test Node 2 -> Node 0 and Node 1
    // Disconnect node 0 and node 1
    node_0_ctx
        .node
        .inner
        .network
        .disconnect_peer(node_1_peer_id);
    node_1_ctx
        .node
        .inner
        .network
        .disconnect_peer(node_0_peer_id);

    tokio::time::sleep(Duration::from_secs(3)).await;

    // Reconnect Node 0 and Node 2
    let node_0_addr = node_0_ctx.node.network.record().tcp_addr();
    node_2_ctx
        .node
        .inner
        .network
        .connect_peer(node_0_peer_id, node_0_addr);

    // Wait for reconnection to establish
    let start = tokio::time::Instant::now();
    loop {
        let peer = node_2_ctx
            .node
            .inner
            .network
            .get_peer_by_id(node_0_peer_id)
            .await?;
        if peer.is_some() {
            break;
        }
        if start.elapsed() > Duration::from_secs(10) {
            panic!("Timeout waiting for Node 0 <-> Node 2 reconnection");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Extra time for sync state to stabilize
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Create a new transaction and inject into Node 2
    // Node 2 has tx_peers = [Node 0, Node 1], so it should propagate to both
    let (raw_tx_2, tx_hash_2) =
        world_chain_test_utils::e2e_harness::setup::create_test_transaction(1, 0).await;

    // Inject transaction into Node 2
    let result = node_2_ctx.node.rpc.inject_tx(raw_tx_2).await;
    assert!(result.is_ok(), "Transaction should be accepted by Node 2");

    tokio::time::sleep(Duration::from_secs(2)).await;

    assert!(
        node_2_ctx.node.inner.pool().contains(&tx_hash_2),
        "Transaction should be in Node 2's pool"
    );

    assert!(
        node_0_ctx.node.inner.pool().contains(&tx_hash_2),
        "Transaction SHOULD propagate to Node 0 (whitelisted in Node 2's tx_peers)"
    );

    assert!(
        node_1_ctx.node.inner.pool().contains(&tx_hash_2),
        "Transaction SHOULD propagate to Node 1 (whitelisted in Node 2's tx_peers)"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_either_network_flag_disables_transaction_gossip() -> eyre::Result<()> {
    for (generic, rollup) in [(false, false), (true, false), (false, true), (true, true)] {
        let (_, nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
            .disable_tx_gossip(generic)
            .disable_gossip(rollup)
            .build()
            .setup::<WorldChainDefaultContext>()
            .await?;
        assert_eq!(
            nodes[0].node.inner.network.tx_gossip_disabled(),
            generic || rollup,
            "generic={generic} rollup={rollup}"
        );
    }
    Ok(())
}

/// Test that transactions do NOT propagate when gossip is completely disabled
///
/// Verifies that when --rollup.disable-tx-pool-gossip is set, transactions do NOT
/// propagate to ANY peers, regardless of tx_peers configuration. This flag completely
/// disables transaction gossip and takes precedence over tx_peers whitelist.
///
/// Setup:
/// - Node 0: gossip disabled, no tx_peers
/// - Node 1: gossip disabled, tx_peers = [Node 0]
/// - Node 2: gossip disabled, tx_peers = [Node 0, Node 1]
///
/// Test:
/// - Inject tx into Node 0 -> should NOT propagate to any node
/// - Inject tx into Node 1 -> should NOT propagate to any node (even though Node 0 is whitelisted)
/// - Verifies that disable_txpool_gossip takes precedence over tx_peers
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_gossip_disabled_no_propagation() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (_, mut nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(3)
        .flashblocks(true)
        .tx_peers(true)
        .disable_gossip(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let [node_0_ctx, node_1_ctx, node_2_ctx] = &mut nodes[..] else {
        unreachable!()
    };

    // Set nodes to Idle state to enable transaction propagation
    node_0_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);
    node_1_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);
    node_2_ctx
        .node
        .inner
        .network
        .update_sync_state(SyncState::Idle);

    tokio::time::sleep(Duration::from_secs(2)).await;

    // Inject transaction into Node 1 (which has tx_peers = [Node 0])
    // Even with tx_peers configured, gossip disabled should prevent propagation
    let (raw_tx, tx_hash) = create_test_transaction(1, 0).await;

    let result = node_1_ctx.node.rpc.inject_tx(raw_tx).await;
    assert!(result.is_ok(), "Transaction should be accepted by Node 1");

    // Wait for potential propagation
    tokio::time::sleep(Duration::from_secs(3)).await;

    assert!(
        node_1_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction should be in Node 1's pool"
    );

    assert!(
        !node_0_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction should NOT propagate to Node 0 (gossip disabled takes precedence over tx_peers)"
    );

    assert!(
        !node_2_ctx.node.inner.pool().contains(&tx_hash),
        "Transaction should NOT propagate to Node 2 (gossip disabled)"
    );

    Ok(())
}

/// End-to-end test: drives the builder's consensus engine through a block
/// building loop, using a hook on the `WorldChainEventsStream` to assert
/// stream invariants:
///
/// 1. Canon events are always yielded
/// 2. Pending flashblocks are only yielded after their epoch parent is canonical
/// 3. Flashblock indices are monotonically increasing within an epoch
/// 4. The P2P state's flushed cursor tracks the latest yielded flashblock
/// 5. Stale flashblocks (from old epochs) are never yielded
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_event_stream_invariants() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const TRANSACTIONS_PER_FLASHBLOCK: u64 = 10;

    tokio::time::sleep(Duration::from_millis(100)).await;

    let (_, mut nodes, _tasks, mut env, tx_spammer) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let builder_node = &mut nodes[0];
    let builder_context = builder_node.ext_context.clone().unwrap();
    let rpc_url = builder_node.node.rpc_url();

    tx_spammer.spawn(TRANSACTIONS_PER_FLASHBLOCK, rpc_url);

    let block_hash = builder_node.node.block_hash(0);

    let authorization_generator =
        world_chain_test_utils::e2e_harness::setup::create_authorization_generator(
            block_hash,
            builder_context
                .flashblocks_handle
                .builder_sk()
                .unwrap()
                .verifying_key(),
        );

    let timestamp = world_chain_test_utils::e2e_harness::setup::current_timestamp();
    let eip1559_params =
        encode_eip1559_params(builder_node.node.inner.chain_spec().as_ref(), timestamp)?;

    let attributes = build_payload_attributes(
        timestamp,
        eip1559_params,
        Some(vec![TX_SET_L1_BLOCK.clone()]),
    );

    // --- Assertion state shared with the hook ---
    let canon_count = Arc::new(AtomicUsize::new(0));
    let pending_count = Arc::new(AtomicUsize::new(0));
    let last_index = Arc::new(AtomicU64::new(0));
    let saw_canon_before_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let canon_count_hook = canon_count.clone();
    let pending_count_hook = pending_count.clone();
    let last_index_hook = last_index.clone();
    let saw_canon_hook = saw_canon_before_pending.clone();

    // Create the event stream with a hook that asserts invariants
    let p2p_state = builder_context.flashblocks_handle.state.clone();
    let mut stream = builder_context
        .flashblocks_handle
        .event_stream::<(), _, _, _>(
            builder_node.node.inner.provider.clone(),
            move |event: &WorldChainEvent<()>| {
                match event {
                    WorldChainEvent::Chain(ChainEvent::Canon(_tip)) => {
                        canon_count_hook.fetch_add(1, Ordering::SeqCst);
                    }
                    WorldChainEvent::Chain(ChainEvent::Pending(fb)) => {
                        // Invariant: we must have seen at least one canon event
                        // before any pending flashblock is yielded.
                        if canon_count_hook.load(Ordering::SeqCst) > 0 {
                            saw_canon_hook.store(true, Ordering::SeqCst);
                        }

                        // Invariant: indices are monotonically increasing
                        let prev = last_index_hook.swap(fb.index, Ordering::SeqCst);
                        if pending_count_hook.load(Ordering::SeqCst) > 0 {
                            assert!(
                                fb.index >= prev,
                                "flashblock index went backwards: {} -> {}",
                                prev,
                                fb.index
                            );
                        }

                        pending_count_hook.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
                None
            },
        );

    // Spawn the stream consumer
    let _stream_handle = tokio::spawn(async move {
        let mut count = 0usize;
        while let Some(_event) = futures::StreamExt::next(&mut stream).await {
            count += 1;
            if count > 50 {
                break; // safety valve
            }
        }
        count
    });

    // Mine a block
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mine_block = world_chain_test_utils::e2e_harness::actions::AssertMineBlock::new(
        0,
        None,
        attributes,
        authorization_generator,
        Duration::from_millis(3000),
        true,
        tx,
    )
    .await;

    tokio::spawn(async move {
        let mut mine_action = mine_block;
        mine_action.execute(&mut env).await
    });

    // Wait for mining to complete
    rx.recv()
        .await
        .ok_or(eyre!("failed to receive mined block"))?;

    // Give the stream a moment to process remaining events
    tokio::time::sleep(Duration::from_millis(500)).await;

    // --- Assert invariants ---
    let canons = canon_count.load(Ordering::SeqCst);
    let pendings = pending_count.load(Ordering::SeqCst);

    info!(
        target: "test",
        canon_events = canons,
        pending_events = pendings,
        "stream invariant results"
    );

    assert!(
        canons >= 1,
        "expected at least one canon event, got {canons}"
    );
    assert!(
        pendings >= 1,
        "expected at least one pending flashblock, got {pendings}"
    );
    assert!(
        saw_canon_before_pending.load(Ordering::SeqCst),
        "expected canon event before first pending flashblock"
    );

    // Verify P2P state was updated by publish_new
    let state = p2p_state.lock();
    assert!(
        state.payload_timestamp > 0,
        "expected payload_timestamp to be set on P2P state"
    );

    Ok(())
}

/// End-to-end test: uses [`EngineDriver`] to build multiple blocks while
/// querying the pending block, logs, transactions, and receipts via the
/// Eth JSON-RPC API at each block boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_engine_driver_pending_block_queries() -> eyre::Result<()> {
    use alloy_eips::BlockNumberOrTag;
    use reth_rpc_api::EthApiClient;

    reth_tracing::init_test_tracing();

    const NUM_BLOCKS: usize = 3;
    const BLOCK_INTERVAL: Duration = Duration::from_millis(2000);

    tokio::time::sleep(Duration::from_millis(100)).await;

    // 2 nodes: builder + follower
    let (_, nodes, _tasks, mut env, tx_spammer) = WorldChainTestBuilder::builder()
        .nodes(2)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let builder_context = nodes[0].ext_context.clone().unwrap();
    let block_hash = nodes[0].node.block_hash(0);
    let chain_spec = nodes[0].node.inner.chain_spec().clone();
    let rpc_url = nodes[0].node.rpc_url();

    // Initialize forkchoice on all nodes to genesis
    for node in &nodes {
        node.node.update_forkchoice(block_hash, block_hash).await?;
    }

    // Spawn background transactions so blocks have content
    tx_spammer.spawn(10, rpc_url);

    let builder_vk = builder_context
        .flashblocks_handle
        .builder_sk()
        .unwrap()
        .verifying_key();

    let authorization_gen =
        move |parent_hash: B256, attrs: reth_optimism_payload_builder::OpPayloadAttrs| {
            let authorizer_sk = ed25519_dalek::SigningKey::from_bytes(&[0; 32]);
            let payload_id = force_op_payload_id_v3(attrs.payload_id(&parent_hash));
            world_chain_primitives::p2p::Authorization::new(
                payload_id,
                attrs.payload_attributes.timestamp,
                &authorizer_sk,
                builder_vk,
            )
        };

    // --- Flashblock stream: capture latest pending flashblock ---
    use std::sync::RwLock;

    let latest_stream_fb: Arc<RwLock<Option<FlashblocksPayloadV1>>> = Arc::new(RwLock::new(None));
    let latest_stream_fb_writer = latest_stream_fb.clone();

    // Use the raw flashblock_stream (no buffering) to capture flashblocks
    // as they're broadcast, independent of canon state.
    let mut fb_stream = builder_context.flashblocks_handle.flashblock_stream();

    let _stream_task = tokio::spawn(async move {
        while let Some(fb) = futures::StreamExt::next(&mut fb_stream).await {
            *latest_stream_fb_writer.write().unwrap() = Some(fb);
        }
    });

    // Track per-block results
    let blocks_verified = Arc::new(AtomicUsize::new(0));
    let blocks_verified_cb = blocks_verified.clone();

    let builder_rpc = env.node_clients[0].rpc.clone();

    let mut driver = world_chain_test_utils::e2e_harness::actions::EngineDriver {
        builder_idx: 0,
        follower_idxs: vec![],
        initial_parent_hash: Some(block_hash),
        num_blocks: NUM_BLOCKS,
        block_interval: BLOCK_INTERVAL,
        flashblocks: true,
        authorization_gen,
        attributes_gen: Box::new({
            let chain_spec = chain_spec.clone();
            move |_block_number, timestamp| {
                let eip1559 = encode_eip1559_params(chain_spec.as_ref(), timestamp)?;
                Ok(build_payload_attributes(
                    timestamp,
                    eip1559,
                    Some(vec![TX_SET_L1_BLOCK.clone()]),
                ))
            }
        }),
        during_build: None,
        on_block: Some(Box::new({
            let builder_rpc = builder_rpc.clone();
            let latest_stream_fb = latest_stream_fb.clone();
            move |block_num, payload| {
                let builder_rpc = builder_rpc.clone();
                let blocks_verified = blocks_verified_cb.clone();
                let latest_stream_fb = latest_stream_fb.clone();

                let payload_tx_count = payload
                    .execution_payload
                    .payload_inner
                    .payload_inner
                    .payload_inner
                    .transactions
                    .len();

                Box::pin(async move {
                    assert!(
                        payload_tx_count > 0,
                        "block {block_num}: expected at least 1 transaction"
                    );

                    // Query the pending block from the Eth API
                    let pending: Option<alloy_rpc_types_eth::Block> =
                        EthApiClient::<
                            TransactionRequest,
                            alloy_rpc_types::Transaction,
                            alloy_rpc_types_eth::Block,
                            alloy_consensus::Receipt,
                            alloy_consensus::Header,
                            reth_optimism_primitives::OpTransactionSigned,
                        >::block_by_number(
                            &builder_rpc, BlockNumberOrTag::Pending, false
                        )
                        .await?;

                    // Get the latest flashblock from the event stream
                    let stream_fb = latest_stream_fb.read().unwrap().clone();

                    if let (Some(pending_block), Some(stream_fb)) = (&pending, &stream_fb) {
                        info!(
                            target: "engine_driver_test",
                            block = block_num,
                            pending_number = pending_block.header.number,
                            pending_tx_count = pending_block.transactions.len(),
                            stream_payload_id = %stream_fb.payload_id,
                            stream_index = stream_fb.index,
                            stream_tx_count = stream_fb.diff.transactions.len(),
                            "comparing pending block vs event stream flashblock"
                        );

                        // The pending block tx count should be >= the stream
                        // flashblock's cumulative tx count (pending block
                        // includes all transactions, stream fb has the diff).
                        assert!(
                            !pending_block.transactions.is_empty()
                                || stream_fb.diff.transactions.is_empty(),
                            "block {block_num}: pending block should have transactions if stream flashblock does"
                        );
                        assert!(
                            pending_block.hash() == stream_fb.diff.block_hash,
                            "block {block_num}: pending block hash should match stream flashblock hash"
                        );
                    } else {
                        info!(
                            target: "engine_driver_test",
                            block = block_num,
                            pending_available = pending.is_some(),
                            stream_available = stream_fb.is_some(),
                            "pending block or stream flashblock not yet available"
                        );
                    }

                    blocks_verified.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
        })),
    };

    driver.execute(&mut env).await?;

    let verified = blocks_verified.load(Ordering::SeqCst);

    info!(
        target: "engine_driver_test",
        verified,
        "engine driver test complete"
    );

    assert_eq!(
        verified, NUM_BLOCKS,
        "expected to verify {NUM_BLOCKS} blocks"
    );

    // Verify the event stream captured flashblocks
    let final_fb = latest_stream_fb.read().unwrap().clone();
    assert!(
        final_fb.is_some(),
        "expected the event stream to have captured at least one flashblock"
    );

    Ok(())
}

/// Large block production loop using [`EngineDriver`] that sanity-checks
/// all helper macros in the `on_block` hook: `provider!`, `fetch_block!`,
/// `fetch_tx!`, `fetch_receipt!`, `eth_call!`, `fetch_logs!`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_eth_api_assertions() -> eyre::Result<()> {
    use alloy_provider::Provider;
    use alloy_rpc_types::Filter;
    use world_chain_test_utils::e2e_harness::setup::encode_eip1559_params;

    reth_tracing::init_test_tracing();
    tokio::time::sleep(Duration::from_millis(100)).await;

    const NUM_BLOCKS: usize = 5;
    const BLOCK_INTERVAL: Duration = Duration::from_millis(2000);

    let (_, nodes, _tasks, mut env, tx_spammer) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let builder_context = nodes[0].ext_context.clone().unwrap();
    let block_hash = nodes[0].node.block_hash(0);
    let chain_spec = nodes[0].node.inner.chain_spec().clone();
    let rpc_url = nodes[0].node.rpc_url();

    for node in &nodes {
        node.node.update_forkchoice(block_hash, block_hash).await?;
    }

    tx_spammer.spawn(10, rpc_url);

    let builder_vk = builder_context
        .flashblocks_handle
        .builder_sk()
        .unwrap()
        .verifying_key();

    let authorization_gen =
        move |parent_hash: B256, attrs: reth_optimism_payload_builder::OpPayloadAttrs| {
            let authorizer_sk = ed25519_dalek::SigningKey::from_bytes(&[0; 32]);
            let payload_id = force_op_payload_id_v3(attrs.payload_id(&parent_hash));
            world_chain_primitives::p2p::Authorization::new(
                payload_id,
                attrs.payload_attributes.timestamp,
                &authorizer_sk,
                builder_vk,
            )
        };

    let checks_passed = Arc::new(AtomicUsize::new(0));
    let checks_passed_cb = checks_passed.clone();

    let mut driver = world_chain_test_utils::e2e_harness::actions::EngineDriver {
        builder_idx: 0,
        follower_idxs: vec![],
        initial_parent_hash: Some(block_hash),
        num_blocks: NUM_BLOCKS,
        block_interval: BLOCK_INTERVAL,
        flashblocks: true,
        authorization_gen,
        attributes_gen: Box::new({
            let chain_spec = chain_spec.clone();
            move |_block_number, timestamp| {
                let eip1559 = encode_eip1559_params(chain_spec.as_ref(), timestamp)?;
                Ok(build_payload_attributes(
                    timestamp,
                    eip1559,
                    Some(vec![TX_SET_L1_BLOCK.clone()]),
                ))
            }
        }),
        during_build: Some(Box::new({
            let url = nodes[0].node.rpc_url();
            move |block_num| {
                let url = url.clone();
                Box::pin(async move {
                    use alloy_provider::Provider;
                    let provider = ProviderBuilder::<_, _, op_alloy_network::Optimism>::default()
                        .network::<op_alloy_network::Optimism>()
                        .connect_http(url);

                    let pending = provider
                        .get_block_by_number(alloy_eips::BlockNumberOrTag::Pending)
                        .await?;

                    let latest = provider
                        .get_block_by_number(alloy_eips::BlockNumberOrTag::Latest)
                        .await?;

                    if let (Some(pending_block), Some(latest_block)) = (&pending, &latest) {
                        assert_ne!(
                            pending_block.header.hash, latest_block.header.hash,
                            "block {block_num}: pending must differ from latest during build"
                        );
                        assert!(
                            pending_block.header.number > latest_block.header.number,
                            "block {block_num}: pending number ({}) must be > latest ({})",
                            pending_block.header.number,
                            latest_block.header.number,
                        );
                        info!(
                            target: "macro_sanity",
                            block = block_num,
                            pending_number = pending_block.header.number,
                            latest_number = latest_block.header.number,
                            "pending != latest verified during build"
                        );
                    }

                    Ok(())
                })
            }
        })),
        on_block: Some(Box::new({
            let nodes_0 = nodes[0].node.rpc_url();
            move |block_num, _payload| {
                let checks_passed = checks_passed_cb.clone();
                let url = nodes_0.clone();

                Box::pin(async move {
                    let provider = ProviderBuilder::<_, _, op_alloy_network::Optimism>::default()
                        .network::<op_alloy_network::Optimism>()
                        .connect_http(url);

                    // --- fetch_block!(Pending) ---
                    let pending = provider
                        .get_block_by_number(alloy_eips::BlockNumberOrTag::Pending)
                        .await?;
                    info!(
                        target: "macro_sanity",
                        block = block_num,
                        pending = pending.is_some(),
                        "pending block query"
                    );

                    // --- fetch_block!(Latest) ---
                    let latest: Option<
                        alloy_rpc_types::Block<op_alloy_rpc_types::Transaction<OpTxEnvelope>>,
                    > = provider
                        .get_block_by_number(alloy_eips::BlockNumberOrTag::Latest)
                        .full()
                        .await?;

                    let latest = latest.unwrap();
                    let latest_number = latest.header.number;
                    let tx_count = latest.transactions.len();
                    info!(
                        target: "macro_sanity",
                        block = block_num,
                        latest_number,
                        tx_count,
                        "latest block query"
                    );

                    // --- fetch_tx! (first tx in latest block) ---
                    let tx_hashes: Vec<_> = latest.transactions.hashes().collect();
                    if let Some(&tx_hash) = tx_hashes.first() {
                        let tx: Option<op_alloy_rpc_types::Transaction<OpTxEnvelope>> =
                            provider.get_transaction_by_hash(tx_hash).await?;
                        assert!(
                            tx.is_some(),
                            "block {block_num}: fetch_tx for {tx_hash} should return a result"
                        );

                        // --- fetch_receipt! ---
                        let receipt = provider.get_transaction_receipt(tx_hash).await?;
                        assert!(
                            receipt.is_some(),
                            "block {block_num}: fetch_receipt for {tx_hash} should return a result"
                        );

                        info!(
                            target: "macro_sanity",
                            block = block_num,
                            %tx_hash,
                            "tx + receipt queries passed"
                        );
                    }

                    // --- eth_call ---
                    let call_tx = alloy_rpc_types::TransactionRequest::default()
                        .to(Address::ZERO)
                        .value(U256::ZERO);
                    let call_result = provider.call(call_tx.into()).await;
                    assert!(
                        call_result.is_ok(),
                        "block {block_num}: eth_call should succeed: {:?}",
                        call_result.err()
                    );
                    info!(target: "macro_sanity", block = block_num, "eth_call passed");

                    // --- fetch_logs ---
                    let filter = Filter::new()
                        .from_block(latest_number)
                        .to_block(latest_number);
                    let logs = provider.get_logs(&filter).await?;
                    info!(
                        target: "macro_sanity",
                        block = block_num,
                        log_count = logs.len(),
                        "fetch_logs passed"
                    );

                    // --- chain_id sanity ---
                    let chain_id = provider.get_chain_id().await?;
                    assert!(chain_id > 0, "block {block_num}: chain_id should be > 0");

                    checks_passed.fetch_add(1, Ordering::SeqCst);
                    info!(
                        target: "macro_sanity",
                        block = block_num,
                        "all checks passed"
                    );

                    Ok(())
                })
            }
        })),
    };

    driver.execute(&mut env).await?;

    let passed = checks_passed.load(Ordering::SeqCst);
    assert_eq!(
        passed, NUM_BLOCKS,
        "expected all {NUM_BLOCKS} blocks to pass macro sanity checks, got {passed}"
    );

    info!(target: "macro_sanity", passed, "all blocks verified");
    Ok(())
}

/// Assertion-driven event stream test: pre-computes expected events and
/// validates them against the live stream during block building.
///
/// Scenario:
/// - Build 3 blocks with flashblocks enabled
/// - For each block, expect: Canon(N), then Pending(0, is_base=true), then
///   at least one more Pending with increasing indices
/// - After all blocks, verify all assertions passed
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_assertion_driven_event_stream() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    tokio::time::sleep(Duration::from_millis(100)).await;

    const NUM_BLOCKS: usize = 3;
    const BLOCK_INTERVAL: Duration = Duration::from_millis(2000);

    let (_, nodes, _tasks, mut env, tx_spammer) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let builder_context = nodes[0].ext_context.clone().unwrap();
    let block_hash = nodes[0].node.block_hash(0);
    let chain_spec = nodes[0].node.inner.chain_spec().clone();
    let rpc_url = nodes[0].node.rpc_url();

    nodes[0]
        .node
        .update_forkchoice(block_hash, block_hash)
        .await?;

    tx_spammer.spawn(10, rpc_url);

    let builder_vk = builder_context
        .flashblocks_handle
        .builder_sk()
        .unwrap()
        .verifying_key();

    let authorization_gen =
        move |parent_hash: B256, attrs: reth_optimism_payload_builder::OpPayloadAttrs| {
            let authorizer_sk = ed25519_dalek::SigningKey::from_bytes(&[0; 32]);
            let payload_id = force_op_payload_id_v3(attrs.payload_id(&parent_hash));
            world_chain_primitives::p2p::Authorization::new(
                payload_id,
                attrs.payload_attributes.timestamp,
                &authorizer_sk,
                builder_vk,
            )
        };

    // Pre-compute assertions: expect the initial canon seed, then for each
    // block a base flashblock (index=0, is_base=true). Intermediate canon
    // events and delta flashblocks are skipped by the assertion checker.
    let mut assertions = Vec::new();

    // Initial canon tip seed from event_stream
    assertions.push(
        world_chain_test_utils::e2e_harness::actions::StreamAssertion::Canon { number: None },
    );

    // For each block, expect at least the base flashblock.
    // The checker skips intervening canon events automatically.
    for _ in 0..NUM_BLOCKS {
        assertions.push(
            world_chain_test_utils::e2e_harness::actions::StreamAssertion::Pending {
                index: 0,
                is_base: true,
            },
        );
    }

    // Subscribe to the event stream
    let stream = builder_context
        .flashblocks_handle
        .event_stream::<(), _, _, _>(
            nodes[0].node.inner.provider.clone(),
            |_: &WorldChainEvent<()>| None,
        );

    // Spawn assertion checker
    let assertion_handle =
        tokio::spawn(world_chain_test_utils::e2e_harness::actions::assert_stream(
            stream,
            assertions,
            Duration::from_secs(NUM_BLOCKS as u64 * 5),
        ));

    // Drive the engine
    let mut driver = world_chain_test_utils::e2e_harness::actions::EngineDriver {
        builder_idx: 0,
        follower_idxs: vec![],
        initial_parent_hash: Some(block_hash),
        num_blocks: NUM_BLOCKS,
        block_interval: BLOCK_INTERVAL,
        flashblocks: true,
        authorization_gen,
        attributes_gen: Box::new({
            let chain_spec = chain_spec.clone();
            move |_block_number, timestamp| {
                let eip1559 = encode_eip1559_params(chain_spec.as_ref(), timestamp)?;
                Ok(build_payload_attributes(
                    timestamp,
                    eip1559,
                    Some(vec![TX_SET_L1_BLOCK.clone()]),
                ))
            }
        }),
        during_build: None,
        on_block: None,
    };

    driver.execute(&mut env).await?;

    // Give the stream time to process remaining events
    tokio::time::sleep(Duration::from_millis(500)).await;

    let result = assertion_handle.await?;

    info!(
        target: "test",
        passed = result.passed,
        missed = result.missed,
        failures = ?result.failures,
        "assertion results"
    );

    result.assert_all_passed();

    Ok(())
}

#[tokio::test]
#[ignore = "Not correctly triggering payload building"]
async fn test_double_failover() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (_, nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(3)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let authorizer = SigningKey::from_bytes(&[0; 32]);

    let p2p_0 = nodes[0].ext_context.clone().unwrap().flashblocks_handle;
    let p2p_1 = nodes[1].ext_context.clone().unwrap().flashblocks_handle;
    let p2p_2 = nodes[2].ext_context.clone().unwrap().flashblocks_handle;

    let mut publish_flashblocks = p2p_0.ctx.flashblock_tx.subscribe();
    tokio::spawn(async move {
        while let Ok(payload) = publish_flashblocks.recv().await {
            println!("\n////////////////////////////////////////////////////////////////////\n");
            println!(
                "Received flashblock, payload_id: {}, index: {}",
                payload.payload_id, payload.index
            );
            println!("\n////////////////////////////////////////////////////////////////////\n");
        }
    });

    let provider = provider_from_url(nodes[0].node.rpc_url()).await;
    let latest_block = provider
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Latest)
        .await?
        .expect("latest block expected");
    assert_eq!(latest_block.number(), 0);

    let pending_block = provider
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Pending)
        .await?;
    assert_eq!(pending_block.unwrap().number(), latest_block.number());

    let payload_0 = base_payload(0, test_payload_id(10), 0, latest_block.hash(), AUTH_TS_BASE);
    let authorization_0 = Authorization::new(
        payload_0.payload_id,
        AUTH_TS_BASE,
        &authorizer,
        p2p_0.builder_sk()?.verifying_key(),
    );
    let msg = payload_0.clone();
    let authorized_0 = AuthorizedPayload::new(p2p_0.builder_sk()?, authorization_0, msg);
    p2p_0.start_publishing(authorization_0)?;
    p2p_0.publish_new(authorized_0).unwrap();
    sleep(Duration::from_millis(100)).await;

    let payload_1 = next_payload(payload_0.payload_id, 1).await;
    let authorization_1 = Authorization::new(
        payload_1.payload_id,
        AUTH_TS_BASE,
        &authorizer,
        p2p_1.builder_sk()?.verifying_key(),
    );
    let authorized_1 =
        AuthorizedPayload::new(p2p_1.builder_sk()?, authorization_1, payload_1.clone());
    p2p_1.start_publishing(authorization_1)?;
    sleep(Duration::from_millis(100)).await;
    p2p_1.publish_new(authorized_1).unwrap();
    sleep(Duration::from_millis(100)).await;

    let payload_2 = next_payload(payload_0.payload_id, 2).await;
    let msg = payload_2.clone();
    let authorization_2 = Authorization::new(
        payload_2.payload_id,
        AUTH_TS_BASE,
        &authorizer,
        p2p_2.builder_sk()?.verifying_key(),
    );
    let authorized_2 = AuthorizedPayload::new(p2p_2.builder_sk()?, authorization_2, msg.clone());
    p2p_2.start_publishing(authorization_2)?;
    sleep(Duration::from_millis(100)).await;
    p2p_2.publish_new(authorized_2).unwrap();
    sleep(Duration::from_millis(100)).await;

    Ok(())
}

#[tokio::test]
#[ignore = "Not correctly triggering payload building"]
async fn test_force_race_condition() -> eyre::Result<()> {
    let _tracing = init_tracing("warn,flashblocks=trace");

    let (_, nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(3)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let authorizer = SigningKey::from_bytes(&[0; 32]);

    let p2p_0 = nodes[0].ext_context.clone().unwrap().flashblocks_handle;
    let p2p_1 = nodes[1].ext_context.clone().unwrap().flashblocks_handle;
    let p2p_2 = nodes[2].ext_context.clone().unwrap().flashblocks_handle;

    let mut publish_flashblocks = p2p_0.ctx.flashblock_tx.subscribe();
    tokio::spawn(async move {
        while let Ok(payload) = publish_flashblocks.recv().await {
            println!("\n////////////////////////////////////////////////////////////////////\n");
            println!(
                "Received flashblock, payload_id: {}, index: {}",
                payload.payload_id, payload.index
            );
            println!("\n////////////////////////////////////////////////////////////////////\n");
        }
    });

    let provider = provider_from_url(nodes[0].node.rpc_url()).await;
    let latest_block = provider
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Latest)
        .await?
        .expect("latest block expected");
    assert_eq!(latest_block.number(), 0);
    let expected_pending_number = latest_block.number() + 1;

    let pending_block = provider
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Pending)
        .await?;
    assert_eq!(pending_block.unwrap().number(), latest_block.number());

    let payload_0 = base_payload(0, test_payload_id(20), 0, latest_block.hash(), AUTH_TS_BASE);
    info!("Sending payload 0, index 0");
    let authorization = Authorization::new(
        payload_0.payload_id,
        AUTH_TS_BASE,
        &authorizer,
        p2p_0.builder_sk()?.verifying_key(),
    );
    let msg = payload_0.clone();
    let authorized = AuthorizedPayload::new(p2p_0.builder_sk()?, authorization, msg);
    p2p_0.start_publishing(authorization)?;
    p2p_0.publish_new(authorized).unwrap();

    p2p_wait_for_pending_block(nodes[0].node.rpc_url(), expected_pending_number, 0).await?;

    info!("Sending payload 0, index 1");
    let payload_1 = next_payload(payload_0.payload_id, 1).await;
    let authorization = Authorization::new(
        payload_1.payload_id,
        AUTH_TS_BASE,
        &authorizer,
        p2p_0.builder_sk()?.verifying_key(),
    );
    let authorized = AuthorizedPayload::new(p2p_0.builder_sk()?, authorization, payload_1.clone());
    p2p_0.publish_new(authorized).unwrap();

    p2p_wait_for_pending_block(nodes[0].node.rpc_url(), expected_pending_number, 0).await?;

    let payload_2 = base_payload(1, test_payload_id(21), 0, latest_block.hash(), AUTH_TS_NEXT);
    info!("Sending payload 1, index 0");
    let authorization_1 = Authorization::new(
        payload_2.payload_id,
        AUTH_TS_NEXT,
        &authorizer,
        p2p_1.builder_sk()?.verifying_key(),
    );
    let authorization_2 = Authorization::new(
        payload_2.payload_id,
        AUTH_TS_NEXT,
        &authorizer,
        p2p_2.builder_sk()?.verifying_key(),
    );
    let msg = payload_2.clone();
    let authorized_1 = AuthorizedPayload::new(p2p_1.builder_sk()?, authorization_1, msg.clone());
    p2p_1.start_publishing(authorization_1)?;
    p2p_2.start_publishing(authorization_2)?;
    sleep(Duration::from_millis(100)).await;
    tracing::error!("{}", p2p_1.publish_new(authorized_1.clone()).unwrap_err());
    sleep(Duration::from_millis(100)).await;

    p2p_2.stop_publishing()?;
    sleep(Duration::from_millis(100)).await;

    p2p_1.publish_new(authorized_1)?;
    sleep(Duration::from_millis(100)).await;

    Ok(())
}

#[tokio::test]
async fn test_receive_peer_latency_scores_are_recorded() -> eyre::Result<()> {
    let _tracing = init_tracing("warn,flashblocks=trace");

    let (_, nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(3)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let authorizer = SigningKey::from_bytes(&[0; 32]);
    let p2p_0 = nodes[0].ext_context.clone().unwrap().flashblocks_handle;

    let (receive_peers, candidate_peers) = wait_for_flashblocks_topology(&p2p_0, 2, 2).await?;
    assert!(
        candidate_peers.is_empty(),
        "expected no spare candidate peer"
    );

    let slow_peer = receive_peers[0];
    let fast_peer = receive_peers[1];

    let peer_map: HashMap<_, _> = nodes
        .iter()
        .skip(1)
        .map(|node| {
            let peer_id = node.node.network.record().id;
            let p2p = node.ext_context.clone().unwrap().flashblocks_handle;
            let rpc_url = node.node.rpc_url();
            (peer_id, (p2p, rpc_url))
        })
        .collect();

    let (fast_p2p, fast_rpc) = peer_map
        .get(&fast_peer)
        .expect("fast peer should map to a node");
    let (slow_p2p, slow_rpc) = peer_map
        .get(&slow_peer)
        .expect("slow peer should map to a node");

    for (payload_suffix, authorization_timestamp) in [(41, 41_u64), (42, 42), (43, 43), (44, 44)] {
        publish_flashblock_with_latency(
            fast_p2p,
            fast_rpc.clone(),
            &authorizer,
            test_payload_id(payload_suffix),
            authorization_timestamp,
            Duration::from_millis(10),
        )
        .await?;
        sleep(Duration::from_millis(50)).await;

        publish_flashblock_with_latency(
            slow_p2p,
            slow_rpc.clone(),
            &authorizer,
            test_payload_id(payload_suffix + 10),
            authorization_timestamp + 10,
            Duration::from_millis(300),
        )
        .await?;
        sleep(Duration::from_millis(50)).await;
    }

    sleep(Duration::from_millis(250)).await;

    let timeout = Duration::from_secs(15);
    let poll_interval = Duration::from_millis(100);
    let start = Instant::now();

    loop {
        let fast_score = receive_peer_score(&p2p_0, fast_peer)?;
        let slow_score = receive_peer_score(&p2p_0, slow_peer)?;

        if fast_score.is_some() && slow_score.is_some() {
            break;
        }

        if start.elapsed() >= timeout {
            return Err(eyre!(
                "timed out waiting for latency scores to be recorded: fast={fast_peer} fast_score={fast_score:?}, slow={slow_peer} slow_score={slow_score:?}"
            ));
        }

        sleep(poll_interval).await;
    }

    Ok(())
}

#[tokio::test]
#[ignore = "Not correctly triggering payload building"]
async fn test_get_block_by_number_pending() -> eyre::Result<()> {
    let _tracing = init_tracing("warn,flashblocks=trace");

    let (_, nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let authorizer = SigningKey::from_bytes(&[0; 32]);
    let p2p_0 = nodes[0].ext_context.clone().unwrap().flashblocks_handle;

    let provider = provider_from_url(nodes[0].node.rpc_url()).await;

    let latest_block = provider
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Latest)
        .await?
        .expect("latest block expected");
    assert_eq!(latest_block.number(), 0);
    let expected_pending_number = latest_block.number() + 1;

    let pending_block = provider
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Pending)
        .await?;
    assert_eq!(pending_block.unwrap().number(), latest_block.number());

    let payload_id = test_payload_id(30);
    let base = base_payload(0, payload_id, 0, latest_block.hash(), AUTH_TS_BASE);
    let authorization = Authorization::new(
        base.payload_id,
        AUTH_TS_BASE,
        &authorizer,
        p2p_0.builder_sk()?.verifying_key(),
    );
    let authorized = AuthorizedPayload::new(p2p_0.builder_sk()?, authorization, base);
    p2p_0.start_publishing(authorization)?;
    p2p_0.publish_new(authorized).unwrap();

    p2p_wait_for_pending_block(nodes[0].node.rpc_url(), expected_pending_number, 0).await?;

    let next = next_payload(payload_id, 1).await;
    let authorization = Authorization::new(
        next.payload_id,
        AUTH_TS_BASE,
        &authorizer,
        p2p_0.builder_sk()?.verifying_key(),
    );
    let authorized = AuthorizedPayload::new(p2p_0.builder_sk()?, authorization, next);
    p2p_0.start_publishing(authorization)?;
    p2p_0.publish_new(authorized).unwrap();

    p2p_wait_for_pending_block(nodes[0].node.rpc_url(), expected_pending_number, 0).await?;

    Ok(())
}

#[tokio::test]
async fn test_invalid_flashblock_authorization_closes_peer_session() -> eyre::Result<()> {
    let _tracing = init_tracing("warn,flashblocks=trace");

    let (_, nodes, _tasks, _, _) = WorldChainTestBuilder::builder()
        .nodes(2)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let p2p_0 = nodes[0].ext_context.clone().unwrap().flashblocks_handle;
    let network_1 = &nodes[1].node.inner.network;

    let invalid_authorizer = SigningKey::from_bytes(&[99; 32]);
    let provider = provider_from_url(nodes[0].node.rpc_url()).await;
    let latest_block = provider
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Latest)
        .await?
        .expect("latest block expected");

    let payload_0 = base_payload(0, test_payload_id(40), 0, latest_block.hash(), AUTH_TS_BASE);
    info!("Sending bad authorization");
    let authorization = Authorization::new(
        payload_0.payload_id,
        AUTH_TS_BASE,
        &invalid_authorizer,
        p2p_0.builder_sk()?.verifying_key(),
    );

    let authorized_msg = AuthorizedMsg::StartPublish(StartPublish);
    let authorized_payload = Authorized::new(p2p_0.builder_sk()?, authorization, authorized_msg);
    let p2p_msg = FlashblocksP2PMsg::Authorized(authorized_payload);
    let bytes = p2p_msg.encode();

    assert_eq!(network_1.get_all_peers().await?.len(), 1);
    p2p_0.send_serialized_to_all_peers(bytes);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !network_1.get_all_peers().await?.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    })
    .await?
}

#[ignore]
#[tokio::test]
async fn test_peer_monitoring() -> eyre::Result<()> {
    use reth_e2e_test_utils::TmpDB;
    use reth_network_peers::TrustedPeer;
    use reth_node_api::{FullNodeTypesAdapter, NodeTypesWithDBAdapter};
    use reth_node_builder::{Node, NodeBuilder, NodeConfig, NodeHandle};
    use reth_node_core::args::{DiscoveryArgs, NetworkArgs, RpcServerArgs};
    use reth_provider::providers::BlockchainProvider;
    use reth_tasks::TaskExecutor;
    use std::{
        net::{IpAddr, SocketAddr},
        path::PathBuf,
    };
    use tracing_subscriber::layer::SubscriberExt;
    use url::Host;
    use world_chain_cli::{BuilderArgs, PbhArgs, WorldChainArgs};
    use world_chain_node::node::WorldChainNode;
    use world_chain_test_utils::{DEV_WORLD_ID, PBH_DEV_ENTRYPOINT, PBH_DEV_SIGNATURE_AGGREGATOR};

    /// Local setup for the peer monitoring test that needs per-node control
    /// over port, P2P key, and task executor.
    async fn setup_monitoring_node(
        exec: TaskExecutor,
        authorizer_sk: SigningKey,
        builder_sk: SigningKey,
        peers: Vec<(PeerId, SocketAddr)>,
        port: Option<u16>,
        p2p_secret_key: Option<PathBuf>,
    ) -> eyre::Result<(
        world_chain_p2p::protocol::handler::FlashblocksHandle,
        reth_network_peers::NodeRecord,
        reth_network::NetworkHandle<
            reth_eth_wire::BasicNetworkPrimitives<
                reth_optimism_primitives::OpPrimitives,
                op_alloy_consensus::OpPooledTransaction,
                reth_network::types::NewBlock<
                    alloy_consensus::Block<op_alloy_consensus::OpTxEnvelope>,
                >,
            >,
        >,
        reth_node_core::exit::NodeExitFuture,
        Box<dyn std::any::Any + Sync + Send>,
    )> {
        let chain_spec: Arc<world_chain_chainspec::WorldChainSpec> = Arc::new(CHAIN_SPEC.clone());

        let mut network_config = NetworkArgs {
            discovery: DiscoveryArgs {
                disable_discovery: true,
                ..DiscoveryArgs::default()
            },
            ..NetworkArgs::default()
        };

        if let Some(p) = port {
            network_config.port = p;
        }
        if let Some(key_path) = p2p_secret_key {
            network_config.p2p_secret_key = Some(key_path);
        }

        network_config.trusted_peers = peers
            .into_iter()
            .map(|(peer_id, addr)| {
                let host = match addr.ip() {
                    IpAddr::V4(ip) => Host::Ipv4(ip),
                    IpAddr::V6(ip) => Host::Ipv6(ip),
                };
                TrustedPeer::new(host, addr.port(), peer_id)
            })
            .collect();

        let mut node_config = NodeConfig::new(chain_spec.clone())
            .with_chain(chain_spec)
            .with_network(network_config)
            .with_rpc(RpcServerArgs::default().with_unused_ports().with_http());

        if port.is_none() {
            node_config = node_config.with_unused_ports();
        }

        let pbh = PbhArgs {
            verified_blockspace_capacity: 70,
            entrypoint: PBH_DEV_ENTRYPOINT,
            signature_aggregator: PBH_DEV_SIGNATURE_AGGREGATOR,
            world_id: DEV_WORLD_ID,
        };

        let builder = BuilderArgs {
            signer_config: None,
            enabled: false,
            private_key: Some(world_chain_test_utils::utils::pbh_test_signer()),
            block_uncompressed_size_limit: None,
        };

        let args = WorldChainArgs {
            rollup: Default::default(),
            builder,
            pbh,
            flashblocks: Some(test_flashblocks_args(&authorizer_sk, &builder_sk)),
            witness: Default::default(),
            tx_peers: None,
            disable_bootnodes: true,
            simulate_enabled: false,
            preconfirmed_logs: false,
            flashblock_evidence: false,
            flashblock_receipt_proofs: false,
            unsafe_block_evidence_url: None,
        };

        let wc_config = args.clone().into_config(&mut node_config)?;

        let node = WorldChainNode::<WorldChainDefaultContext>::new(wc_config);

        let ext_context = node.ext_context::<FullNodeTypesAdapter<
            WorldChainNode<WorldChainDefaultContext>,
            TmpDB,
            BlockchainProvider<
                NodeTypesWithDBAdapter<WorldChainNode<WorldChainDefaultContext>, TmpDB>,
            >,
        >>();
        let p2p_handle = ext_context.unwrap().flashblocks_handle.clone();

        let NodeHandle {
            node,
            node_exit_future,
        } = NodeBuilder::new(node_config)
            .testing_node(exec)
            .with_types_and_provider::<WorldChainNode<WorldChainDefaultContext>, BlockchainProvider<_>>()
            .with_components(node.components_builder())
            .with_add_ons(node.add_ons())
            .launch()
            .await?;

        let network_handle = node.network.clone();
        let local_node_record = network_handle.local_node_record();

        Ok((
            p2p_handle,
            local_node_record,
            network_handle,
            node_exit_future,
            Box::new(node),
        ))
    }

    let log_buffer = SharedLogBuffer::default();
    let subscriber = tracing_subscriber::registry().with(log_buffer.clone());
    tracing::subscriber::set_global_default(subscriber).expect("failed to set global subscriber");

    let authorizer = SigningKey::from_bytes(&[0; 32]);

    let mut p2p_key_file = NamedTempFile::new()?;
    p2p_key_file.write_all(b"0101010101010101010101010101010101010101010101010101010101010101")?;
    p2p_key_file.flush()?;
    let p2p_key_path = p2p_key_file.path().to_path_buf();

    let exec1 = Runtime::test();

    let builder1 = SigningKey::from_bytes(&[1; 32]);
    let (p2p_1, record_1, network_1, _exit_1, _node_1) = setup_monitoring_node(
        exec1.clone(),
        authorizer.clone(),
        builder1,
        vec![],
        None,
        Some(p2p_key_path.clone()),
    )
    .await?;

    let exec2 = Runtime::test();

    let peer1_id = record_1.id;
    let peer1_addr = record_1.tcp_addr();
    let peer1_port = peer1_addr.port();

    let builder2 = SigningKey::from_bytes(&[2; 32]);
    let (_p2p_2, record_2, network_2, _exit_2, _node_2) = setup_monitoring_node(
        exec2.clone(),
        authorizer.clone(),
        builder2,
        vec![(peer1_id, peer1_addr)],
        None,
        None,
    )
    .await?;

    let start = Instant::now();
    loop {
        let trusted_peers = network_2.get_trusted_peers().await?;
        if trusted_peers.len() == 1 {
            info!(
                "Connection established in {:.2}s",
                start.elapsed().as_secs_f64()
            );
            break;
        }
        if start.elapsed() > Duration::from_secs(10) {
            panic!("Timeout waiting for connection to establish");
        }
        sleep(Duration::from_millis(100)).await;
    }

    sleep(monitor::PEER_MONITOR_INTERVAL + Duration::from_secs(1)).await;

    info!("Simulating node 1 crash (dropping node and TaskManager)");
    drop(_node_1);
    drop(_exit_1);
    drop(p2p_1);
    drop(network_1);

    sleep(Duration::from_millis(500)).await;

    {
        let logs = log_buffer.logs();
        let disconnect_log_exists = logs.iter().any(|log| {
            log.contains("trusted peer disconnected") && log.contains(&peer1_id.to_string())
        });
        assert!(
            disconnect_log_exists,
            "Should have logged 'trusted peer disconnected' for peer {} from event listener",
            peer1_id
        );
    }

    sleep(monitor::PEER_MONITOR_INTERVAL * 2 + Duration::from_secs(1)).await;

    let trusted_peers_after = network_2.get_trusted_peers().await?;
    assert_eq!(
        trusted_peers_after.len(),
        0,
        "Node 1 should have disconnected"
    );

    sleep(Duration::from_secs(2)).await;

    info!("Testing peer reconnection after restart");
    info!("Restarting node 1 with the same port and P2P key");

    let (_, record_1_new, _, _exit_1_new, _node_1_new) = setup_monitoring_node(
        exec2.clone(),
        authorizer.clone(),
        SigningKey::from_bytes(&[1; 32]),
        vec![(record_2.id, record_2.tcp_addr())],
        Some(peer1_port),
        Some(p2p_key_path.clone()),
    )
    .await?;
    let peer1_id_new = record_1_new.id;
    let peer1_addr_new = record_1_new.tcp_addr();

    assert_eq!(
        peer1_addr, peer1_addr_new,
        "Peer address should remain the same after restart (fixed port)"
    );
    assert_eq!(
        peer1_id, peer1_id_new,
        "Peer ID should remain the same after restart (reused P2P key)"
    );

    info!(
        "Restarted peer with same ID and address: peer_id={}, addr={}",
        peer1_id_new, peer1_addr_new
    );

    let connection_timeout = Duration::from_secs(10);
    let poll_interval = Duration::from_millis(100);
    let start = Instant::now();

    loop {
        let trusted_peers = network_2.get_trusted_peers().await?;
        if trusted_peers.len() == 1 {
            info!(
                "Reconnection established in {:.2}s",
                start.elapsed().as_secs_f64()
            );
            break;
        }
        if start.elapsed() > connection_timeout {
            panic!("Timeout waiting for reconnection to establish");
        }
        sleep(poll_interval).await;
    }

    {
        let logs = log_buffer.logs();
        let reconnection_log_exists = logs.iter().any(|log| {
            log.contains("connection to trusted peer established")
                && log.contains(&peer1_id.to_string())
        });
        assert!(
            reconnection_log_exists,
            "Should have logged 'connection to trusted peer established' for peer {} after restart",
            peer1_id
        );
    }

    sleep(monitor::PEER_MONITOR_INTERVAL + Duration::from_secs(1)).await;

    {
        let logs = log_buffer.logs();
        let reconnection_log_idx = logs
            .iter()
            .rposition(|log| log.contains("connection to trusted peer established"))
            .expect("Could not find 'connection to trusted peer established' log");

        let (logs_before_reconnect, logs_after_reconnect) = logs.split_at(reconnection_log_idx);

        let warnings_before_reconnect: Vec<&String> = logs_before_reconnect
            .iter()
            .filter(|log| {
                log.contains(&peer1_id.to_string())
                    && log.contains("WARN")
                    && log.contains("trusted peer disconnected")
            })
            .collect();

        assert!(
            warnings_before_reconnect.len() >= 2,
            "Should have had at least 2 warnings before reconnection, found {}",
            warnings_before_reconnect.len()
        );

        let warnings_after_reconnect: Vec<&String> = logs_after_reconnect
            .iter()
            .filter(|log| {
                log.contains(&peer1_id.to_string())
                    && log.contains("WARN")
                    && log.contains("trusted peer disconnected")
            })
            .collect();

        assert!(
            warnings_after_reconnect.is_empty(),
            "Should have no warnings after reconnection, found {}: {:?}",
            warnings_after_reconnect.len(),
            warnings_after_reconnect
        );
    }

    Ok(())
}

/// Thread-safe log buffer for capturing tracing output across threads.
#[derive(Clone, Default)]
struct SharedLogBuffer(Arc<std::sync::Mutex<Vec<String>>>);

impl SharedLogBuffer {
    fn logs(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SharedLogBuffer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = LogVisitor(String::new());
        visitor
            .0
            .push_str(&format!("{} ", event.metadata().level()));
        visitor
            .0
            .push_str(&format!("{}: ", event.metadata().target()));
        event.record(&mut visitor);
        self.0.lock().unwrap().push(visitor.0);
    }
}

struct LogVisitor(String);

impl tracing::field::Visit for LogVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0.push_str(&format!("{:?}", value));
        } else {
            self.0.push_str(&format!(" {}={:?}", field.name(), value));
        }
    }
}

const AUTH_TS_BASE: u64 = 1;
const AUTH_TS_NEXT: u64 = 2;

fn test_payload_id(id: u8) -> PayloadId {
    PayloadId::new([id; 8])
}

fn init_tracing(filter: &str) -> tracing::subscriber::DefaultGuard {
    let sub = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_target(false)
        .without_time()
        .finish();

    Dispatch::new(sub).set_default()
}

fn test_flashblocks_args(authorizer_sk: &SigningKey, builder_sk: &SigningKey) -> FlashblocksArgs {
    FlashblocksArgs {
        signer_config: None,
        authorizer_signer_config: None,
        enabled: true,
        authorizer_vk: Some(authorizer_sk.verifying_key()),
        builder_sk: Some(builder_sk.clone()),
        force_publish: false,
        override_authorizer_sk: None,
        flashblocks_interval: 200,
        recommit_interval: 200,
        access_list: true,
        store: false,
        store_path: None,
        sentry_peers: Vec::new(),
        max_sentry_connections: world_chain_cli::cli::builder::DEFAULT_MAX_SENTRY_CONNECTIONS,
        fanout: Default::default(),
    }
}

async fn wait_for_flashblocks_topology(
    p2p_handle: &world_chain_p2p::protocol::handler::FlashblocksHandle,
    expected_connections: usize,
    expected_receive_peers: usize,
) -> eyre::Result<(Vec<PeerId>, Vec<PeerId>)> {
    let timeout = Duration::from_secs(10);
    let poll_interval = Duration::from_millis(100);
    let start = Instant::now();

    loop {
        {
            let state = p2p_handle.state.lock();
            if state.peers.len() == expected_connections {
                let receive_peers: Vec<_> = state
                    .peers
                    .iter()
                    .filter_map(|(peer_id, conn)| {
                        matches!(conn.receive_status, ReceiveStatus::Receiving { .. })
                            .then_some(*peer_id)
                    })
                    .collect();
                let candidate_peers: Vec<_> = state
                    .peers
                    .iter()
                    .filter_map(|(peer_id, conn)| {
                        (conn.receive_status == ReceiveStatus::NotReceiving).then_some(*peer_id)
                    })
                    .collect();
                drop(state);

                if receive_peers.len() == expected_receive_peers
                    && receive_peers.len() + candidate_peers.len() == expected_connections
                {
                    return Ok((receive_peers, candidate_peers));
                }
            } else {
                drop(state);
            }

            if start.elapsed() >= timeout {
                return Err(eyre!(
                    "timed out waiting for flashblocks topology: expected {expected_connections} connections with {expected_receive_peers} receive peers"
                ));
            }
        }

        sleep(poll_interval).await;
    }
}

fn receive_peer_score(
    p2p_handle: &world_chain_p2p::protocol::handler::FlashblocksHandle,
    peer_id: PeerId,
) -> eyre::Result<Option<i64>> {
    let state = p2p_handle.state.lock();
    let peer = state
        .peers
        .get(&peer_id)
        .ok_or_else(|| eyre!("peer {peer_id} not found"))?;

    let ReceiveStatus::Receiving { score } = &peer.receive_status else {
        return Ok(None);
    };

    let debug = format!("{score:?}");
    let value = debug
        .split("value: ")
        .nth(1)
        .and_then(|rest| rest.strip_prefix("Some("))
        .and_then(|rest| rest.split(')').next())
        .ok_or_else(|| eyre!("failed to parse score from {debug}"))?
        .parse::<i64>()?;

    Ok(Some(value))
}

fn base_payload(
    block_number: u64,
    payload_id: PayloadId,
    index: u64,
    hash: B256,
    timestamp: u64,
) -> FlashblocksPayloadV1 {
    FlashblocksPayloadV1 {
        payload_id,
        index,
        base: Some(ExecutionPayloadBaseV1 {
            parent_beacon_block_root: B256::default(),
            parent_hash: hash,
            fee_recipient: Address::ZERO,
            prev_randao: B256::default(),
            block_number,
            gas_limit: 0,
            timestamp,
            extra_data: Bytes::new(),
            base_fee_per_gas: U256::ZERO,
        }),
        metadata: FlashblockMetadata::default(),
        diff: ExecutionPayloadFlashblockDeltaV1::default(),
    }
}

async fn next_payload(payload_id: PayloadId, index: u64) -> FlashblocksPayloadV1 {
    let tx1 = raw_tx(
        0,
        eip1559()
            .chain_id(8453)
            .nonce(0)
            .max_fee_per_gas(2_000_000_000u128)
            .max_priority_fee_per_gas(100_000_000u128)
            .to(account(1))
            .call(),
    )
    .await;
    let tx2 = raw_tx(
        0,
        eip1559()
            .chain_id(8453)
            .nonce(1)
            .max_fee_per_gas(2_000_000_000u128)
            .max_priority_fee_per_gas(100_000_000u128)
            .to(account(2))
            .call(),
    )
    .await;

    FlashblocksPayloadV1 {
        payload_id,
        index,
        base: None,
        diff: ExecutionPayloadFlashblockDeltaV1 {
            state_root: B256::default(),
            receipts_root: B256::default(),
            gas_used: 0,
            block_hash: B256::default(),
            transactions: vec![tx1, tx2],
            withdrawals: Vec::new(),
            logs_bloom: Default::default(),
            withdrawals_root: Default::default(),
            access_list_data: Default::default(),
        },
        metadata: FlashblockMetadata::default(),
    }
}

async fn publish_flashblock_with_latency(
    p2p_handle: &world_chain_p2p::protocol::handler::FlashblocksHandle,
    rpc_url: url::Url,
    authorizer: &SigningKey,
    payload_id: PayloadId,
    authorization_timestamp: u64,
    simulated_latency: Duration,
) -> eyre::Result<()> {
    let provider = provider_from_url(rpc_url).await;
    let latest_block = provider
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Latest)
        .await?
        .expect("latest block expected");
    let mut payload = base_payload(
        0,
        payload_id,
        0,
        latest_block.hash(),
        authorization_timestamp,
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards")
        .as_nanos() as i64;
    payload.metadata.flashblock_timestamp = Some(now - simulated_latency.as_nanos() as i64);
    let authorization = Authorization::new(
        payload.payload_id,
        authorization_timestamp,
        authorizer,
        p2p_handle.builder_sk()?.verifying_key(),
    );
    let authorized = AuthorizedPayload::new(p2p_handle.builder_sk()?, authorization, payload);

    {
        let state = p2p_handle.state.lock();
        state
            .publishing_status
            .send_replace(PublishingStatus::Publishing { authorization });
    }
    p2p_handle.publish_new(authorized)?;
    {
        let state = p2p_handle.state.lock();
        state
            .publishing_status
            .send_replace(PublishingStatus::NotPublishing {
                active_publishers: Vec::new(),
            });
    }

    Ok(())
}

async fn provider_from_url(url: url::Url) -> RootProvider {
    let client = RpcClient::builder().http(url);
    RootProvider::new(client)
}

async fn p2p_wait_for_pending_block(
    rpc_url: url::Url,
    expected_number: u64,
    expected_txs: usize,
) -> eyre::Result<()> {
    let provider = provider_from_url(rpc_url).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = String::new();

    loop {
        let pending = provider
            .get_block_by_number(alloy_eips::BlockNumberOrTag::Pending)
            .await?;

        if let Some(ref block) = pending {
            if block.number() == expected_number
                && block.transactions.hashes().len() == expected_txs
            {
                return Ok(());
            }
            last = format!(
                "number={}, txs={}",
                block.number(),
                block.transactions.hashes().len()
            );
        }

        if Instant::now() >= deadline {
            return Err(eyre!(
                "timed out waiting for pending block: expected number={expected_number} txs={expected_txs}, last observed: {last}"
            ));
        }

        sleep(Duration::from_millis(50)).await;
    }
}
/// Test that the `OpBuiltPayload` produced by the coordinator (consuming flashblocks)
/// matches the payload built by the payload builder on the builder node.
///
/// Flow:
/// 1. Builder mines a block with flashblocks enabled, producing flashblocks over P2P
/// 2. Follower processes flashblocks through the coordinator (`validate_flashblock_with_state`)
/// 3. After mining, the builder's `get_payload_v4` result and the follower's coordinator
///    pending block should agree on block_hash, state_root, receipts_root, and gas_used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_coordinator_payload_matches_builder() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const TRANSACTIONS_PER_FLASHBLOCK: u64 = 10;

    // Builder (node 0) and Follower (node 1) with flashblocks enabled
    let (_, mut nodes, _tasks, mut env, tx_spammer) = WorldChainTestBuilder::builder()
        .nodes(2)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let [builder_node, follower_node] = &mut nodes[..] else {
        unreachable!()
    };

    let builder_context = builder_node.ext_context.clone().unwrap();
    let follower_context = follower_node.ext_context.clone().unwrap();

    let rpc_url = builder_node.node.rpc_url();
    tx_spammer.spawn(TRANSACTIONS_PER_FLASHBLOCK, rpc_url);

    let block_hash = builder_node.node.block_hash(0);

    let authorization_generator =
        world_chain_test_utils::e2e_harness::setup::create_authorization_generator(
            block_hash,
            builder_context
                .flashblocks_handle
                .builder_sk()
                .unwrap()
                .verifying_key(),
        );

    let timestamp = world_chain_test_utils::e2e_harness::setup::current_timestamp();
    let eip1559_params = world_chain_test_utils::e2e_harness::setup::encode_eip1559_params(
        builder_node.node.inner.chain_spec().as_ref(),
        timestamp,
    )?;

    let attributes = world_chain_test_utils::e2e_harness::setup::build_payload_attributes(
        timestamp,
        eip1559_params,
        Some(vec![
            world_chain_test_utils::e2e_harness::setup::TX_SET_L1_BLOCK.clone(),
        ]),
    );

    // Mine a block on the builder — this produces flashblocks that the follower processes
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);

    let mine_block = world_chain_test_utils::e2e_harness::actions::AssertMineBlock::new(
        0,
        None,
        attributes,
        authorization_generator,
        Duration::from_millis(3000),
        true,
        tx,
    )
    .await;

    tokio::spawn(async move {
        let mut mine_action = mine_block;
        mine_action.execute(&mut env).await
    });

    // Wait for mining to complete and get the builder's payload envelope
    let builder_envelope = rx
        .recv()
        .await
        .ok_or(eyre!("failed to receive mined block from builder"))?;

    let builder_block_hash = builder_envelope
        .execution_payload
        .payload_inner
        .payload_inner
        .payload_inner
        .block_hash;
    let builder_state_root = builder_envelope
        .execution_payload
        .payload_inner
        .payload_inner
        .payload_inner
        .state_root;
    let builder_receipts_root = builder_envelope
        .execution_payload
        .payload_inner
        .payload_inner
        .payload_inner
        .receipts_root;
    let builder_gas_used = builder_envelope
        .execution_payload
        .payload_inner
        .payload_inner
        .payload_inner
        .gas_used;
    let builder_tx_count = builder_envelope
        .execution_payload
        .payload_inner
        .payload_inner
        .payload_inner
        .transactions
        .len();

    info!(
        target: "test",
        ?builder_block_hash,
        ?builder_state_root,
        ?builder_receipts_root,
        builder_gas_used,
        builder_tx_count,
        "Builder produced final payload"
    );

    // Give the follower time to process the final flashblock
    tokio::time::sleep(Duration::from_millis(1000)).await;

    // Get the follower's coordinator-built pending block
    let pending_block = follower_context.flashblocks_state.pending_block();
    let coordinator_block = pending_block
        .borrow()
        .clone()
        .ok_or(eyre!("Follower has no pending block from coordinator"))?;

    let coord_block = coordinator_block.recovered_block();
    let coord_block_hash = coord_block.hash();
    let coord_state_root = coord_block.state_root();
    let coord_receipts_root = coord_block.receipts_root();
    let coord_gas_used = coord_block.gas_used();
    let coord_tx_count = coord_block.body().transactions.len();

    info!(
        target: "test",
        ?coord_block_hash,
        ?coord_state_root,
        ?coord_receipts_root,
        coord_gas_used,
        coord_tx_count,
        "Coordinator produced pending block"
    );

    // Assert the coordinator's payload matches the builder's payload
    assert_eq!(
        builder_block_hash, coord_block_hash,
        "Block hash mismatch between builder and coordinator"
    );
    assert_eq!(
        builder_state_root, coord_state_root,
        "State root mismatch between builder and coordinator"
    );
    assert_eq!(
        builder_receipts_root, coord_receipts_root,
        "Receipts root mismatch between builder and coordinator"
    );
    assert_eq!(
        builder_gas_used, coord_gas_used,
        "Gas used mismatch between builder and coordinator"
    );
    assert_eq!(
        builder_tx_count, coord_tx_count,
        "Transaction count mismatch between builder and coordinator"
    );

    Ok(())
}
