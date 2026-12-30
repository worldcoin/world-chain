use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, Sealed, TxKind, U256, keccak256};
use alloy_rpc_types_engine::{ForkchoiceState, PayloadStatus, PayloadStatusEnum};
use eyre::eyre::{WrapErr, eyre};
use jsonrpsee::{
    core::client::{ClientT, Error as RpcError, SubscriptionClientT},
    rpc_params,
};
use op_alloy_consensus::{OpTxEnvelope, TxDeposit};
use reth_optimism_node::OpEngineTypes;
use reth_rpc_api::{EngineApiClient, Web3ApiClient};
use reth_rpc_server_types::{RethRpcModule, RpcModuleSelection};
use serde_json::{Value, json};
use std::time::Duration;
use world_chain_node::{
    context::WorldChainDefaultContext,
    version::{WORLD_CHAIN_CLIENT_NAME, WORLD_CHAIN_CLIENT_VERSION_SHA, version_metadata},
};
use world_chain_p2p::protocol::handler::PublishingStatus;
use world_chain_primitives::{
    evidence::{FlashblockEvidence, FlashblockEvidenceId},
    receipt_proof::{FlashblockReceiptProof, FlashblockReceipts, verify_log},
};
use world_chain_rpc::engine::FlashblocksEngineApiExtClient;
use world_chain_test_utils::{
    e2e_harness::setup::{
        TX_SET_L1_BLOCK, WorldChainTestBuilder, build_payload_attributes,
        create_authorization_generator, current_timestamp, encode_eip1559_params,
    },
    utils::{eip1559, raw_tx},
};

const PRECONFIRMED_LOGS_CAPABILITY: &str = "worldchain_preconfirmed_logs_v1";

fn assert_rpc_error(error: RpcError, expected_code: i32) {
    match error {
        RpcError::Call(error) => assert_eq!(error.code(), expected_code, "{error}"),
        error => panic!("expected JSON-RPC error {expected_code}, got {error}"),
    }
}

fn registered_event_deployment() -> (Bytes, Address, [B256; 4]) {
    let from = Address::with_last_byte(0x42);
    let topics = [
        keccak256("Registered(uint64,uint64,uint256)"),
        U256::from(7).into(),
        U256::from(1_800_000_000u64).into(),
        U256::from(42).into(),
    ];
    let mut runtime = Vec::new();
    for _ in 0..2 {
        for topic in topics.iter().rev() {
            runtime.push(0x7f); // PUSH32
            runtime.extend_from_slice(topic.as_slice());
        }
        runtime.extend_from_slice(&[0x60, 0x00, 0x60, 0x00, 0xa4]);
    }
    // Identical logs test transaction-local identity; nonempty calldata reverts both emissions.
    let success = u16::try_from(runtime.len() + 11)
        .expect("test jump offset fits PUSH2")
        .to_be_bytes();
    runtime.extend_from_slice(&[
        0x36, 0x15, 0x61, success[0], success[1], 0x57, 0x60, 0, 0x60, 0, 0xfd, 0x5b, 0,
    ]);
    let length = u16::try_from(runtime.len())
        .expect("test runtime fits PUSH2")
        .to_be_bytes();
    let mut initcode = vec![
        0x61, length[0], length[1], 0x60, 14, 0x60, 0, 0x39, 0x61, length[0], length[1], 0x60, 0,
        0xf3,
    ];
    initcode.extend_from_slice(&runtime);
    let deposit = TxDeposit {
        source_hash: B256::with_last_byte(1),
        from,
        to: TxKind::Create,
        mint: U256::ZERO,
        value: U256::ZERO,
        gas_limit: 200_000,
        is_system_transaction: false,
        input: initcode.into(),
    };
    let envelope = OpTxEnvelope::Deposit(Sealed::new_unchecked(deposit, B256::ZERO));
    (envelope.encoded_2718().into(), from.create(0), topics)
}

fn response_logs(result: &Value) -> Vec<&Value> {
    result["events"]
        .as_array()
        .expect("response events must be an array")
        .iter()
        .flat_map(|event| {
            event["logs"]
                .as_array()
                .expect("event logs must be an array")
        })
        .collect()
}

#[tokio::test]
async fn web3_client_version_reports_world_chain_build_identity() -> eyre::Result<()> {
    world_chain_node::init_version_metadata();

    let (_, nodes, _exec, _env, _spammer) = WorldChainTestBuilder::builder()
        .flashblocks(false)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;

    let client = nodes[0]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("expected HTTP RPC client"))?;

    let version = Web3ApiClient::client_version(&client).await?;

    let tag = option_env!("WORLD_CHAIN_RELEASE_VERSION")
        .filter(|tag| !tag.is_empty())
        .unwrap_or(concat!("v", env!("CARGO_PKG_VERSION")));
    let target = version_metadata().vergen_cargo_target_triple;
    assert_eq!(
        version,
        format!("{WORLD_CHAIN_CLIENT_NAME}/{tag}-{WORLD_CHAIN_CLIENT_VERSION_SHA}/{target}")
    );

    Ok(())
}

#[tokio::test]
async fn preconfirmed_logs_are_unavailable_without_opt_in() -> eyre::Result<()> {
    let (_, nodes, _exec, _env, _spammer) = WorldChainTestBuilder::builder()
        .flashblocks(true)
        .ws_rpc(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let http = nodes[0]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("expected HTTP RPC client"))?;
    let ws = nodes[0]
        .node
        .inner
        .rpc_server_handle()
        .ws_client()
        .await
        .ok_or_else(|| eyre!("expected WebSocket RPC client"))?;

    let capabilities: Vec<String> = http
        .request("op_supportedCapabilities", rpc_params![])
        .await?;
    assert_rpc_error(
        http.request::<Value, _>("optimism_unsafeBlockEvidenceCapabilities", rpc_params![])
            .await
            .expect_err("unsafe evidence requires explicit opt-in"),
        -32601,
    );
    assert!(
        !capabilities
            .iter()
            .any(|capability| capability == PRECONFIRMED_LOGS_CAPABILITY)
    );
    assert_rpc_error(
        http.request::<Value, _>("worldchain_getPreconfirmedLogs", rpc_params![json!({})])
            .await
            .expect_err("disabled feed must not return an empty successful snapshot"),
        -32601,
    );
    assert_rpc_error(
        ws.subscribe::<Value, _>(
            "worldchain_subscribe",
            rpc_params!["preconfirmedLogs", json!({})],
            "worldchain_unsubscribe",
        )
        .await
        .expect_err("disabled feed must not register subscriptions"),
        -32601,
    );
    Ok(())
}

#[tokio::test]
async fn unsafe_evidence_uses_the_paired_op_node_on_enabled_eth_transports() -> eyre::Result<()> {
    let upstream = jsonrpsee::server::ServerBuilder::default()
        .build("127.0.0.1:0")
        .await?;
    let endpoint = format!("http://{}", upstream.local_addr()?);
    let mut module = jsonrpsee::RpcModule::new(());
    module.register_method("optimism_unsafeBlockEvidenceCapabilities", |_, _, _| {
        vec!["optimism_unsafe_block_evidence_v1"]
    })?;
    module.register_method(
        "optimism_getUnsafeBlockEvidence",
        |params, _, _| -> jsonrpsee::core::RpcResult<Value> {
            let hash: B256 = params.one()?;
            Err(jsonrpsee::types::ErrorObjectOwned::owned(
                -32080,
                "unsafe-block signing evidence unavailable",
                Some(json!({"blockHash": hash, "reason": "notRetained"})),
            ))
        },
    )?;
    let upstream = upstream.start(module);
    let (_, nodes, _exec, _env, _spammer) = WorldChainTestBuilder::builder()
        .unsafe_block_evidence_url(endpoint)
        .ws_rpc(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let http = nodes[0]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("HTTP client"))?;
    let ws = nodes[0]
        .node
        .inner
        .rpc_server_handle()
        .ws_client()
        .await
        .ok_or_else(|| eyre!("WS client"))?;
    for capabilities in [
        http.request::<Value, _>("optimism_unsafeBlockEvidenceCapabilities", rpc_params![])
            .await?,
        ws.request::<Value, _>("optimism_unsafeBlockEvidenceCapabilities", rpc_params![])
            .await?,
    ] {
        assert_eq!(capabilities, json!(["optimism_unsafe_block_evidence_v1"]));
    }
    for error in [
        http.request::<Value, _>("optimism_getUnsafeBlockEvidence", rpc_params![B256::ZERO])
            .await
            .expect_err("missing evidence"),
        ws.request::<Value, _>("optimism_getUnsafeBlockEvidence", rpc_params![B256::ZERO])
            .await
            .expect_err("missing evidence"),
    ] {
        let RpcError::Call(error) = error else {
            return Err(eyre!("expected RPC error"));
        };
        assert_eq!(error.code(), -32080);
        assert_eq!(
            serde_json::from_str::<Value>(error.data().ok_or_else(|| eyre!("error data"))?.get())?,
            json!({"blockHash": B256::ZERO, "reason":"notRetained"})
        );
    }
    assert_rpc_error(
        http.request::<Value, _>("optimism_rollupConfig", rpc_params![])
            .await
            .expect_err("no generic op-node proxy"),
        -32601,
    );
    upstream.stop()?;
    upstream.stopped().await;
    assert_rpc_error(
        http.request::<Value, _>("optimism_getUnsafeBlockEvidence", rpc_params![B256::ZERO])
            .await
            .expect_err("paired node unavailable"),
        -32081,
    );
    Ok(())
}

#[tokio::test]
async fn preconfirmed_logs_report_initializing_and_reject_unknown_subscriptions() -> eyre::Result<()>
{
    let (_, nodes, _exec, _env, _spammer) = WorldChainTestBuilder::builder()
        .flashblocks(true)
        .preconfirmed_logs(true)
        .ws_rpc(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let http = nodes[0]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("expected HTTP RPC client"))?;
    let ws = nodes[0]
        .node
        .inner
        .rpc_server_handle()
        .ws_client()
        .await
        .ok_or_else(|| eyre!("expected WebSocket RPC client"))?;

    for capabilities in [
        http.request::<Vec<String>, _>("op_supportedCapabilities", rpc_params![])
            .await?,
        ws.request::<Vec<String>, _>("op_supportedCapabilities", rpc_params![])
            .await?,
    ] {
        assert!(
            capabilities
                .iter()
                .any(|capability| capability == PRECONFIRMED_LOGS_CAPABILITY)
        );
    }
    for error in [
        http.request::<Value, _>("worldchain_getPreconfirmedLogs", rpc_params![json!({})])
            .await
            .expect_err("feed must fail explicitly before the first validated view"),
        ws.request::<Value, _>("worldchain_getPreconfirmedLogs", rpc_params![json!({})])
            .await
            .expect_err("WebSocket queries must use the same feed state"),
    ] {
        assert_rpc_error(error, -32050);
    }
    assert_rpc_error(
        http.request::<Value, _>(
            "worldchain_subscribe",
            rpc_params!["preconfirmedLogs", json!({})],
        )
        .await
        .expect_err("subscriptions must only be exposed over WebSocket"),
        -32601,
    );
    assert_rpc_error(
        ws.subscribe::<Value, _>(
            "worldchain_subscribe",
            rpc_params!["logs", json!({})],
            "worldchain_unsubscribe",
        )
        .await
        .expect_err("only the documented subscription kind is supported"),
        -32602,
    );
    Ok(())
}

#[tokio::test]
async fn preconfirmed_capability_matches_each_transport_namespace() -> eyre::Result<()> {
    let (_, nodes, _exec, _env, _spammer) = WorldChainTestBuilder::builder()
        .flashblocks(true)
        .preconfirmed_logs(true)
        .http_api(RpcModuleSelection::Selection([RethRpcModule::Net].into()))
        .ws_rpc(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let http = nodes[0]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("expected HTTP RPC client"))?;
    let ws = nodes[0]
        .node
        .inner
        .rpc_server_handle()
        .ws_client()
        .await
        .ok_or_else(|| eyre!("expected WebSocket RPC client"))?;
    let http_capabilities: Vec<String> = http
        .request("op_supportedCapabilities", rpc_params![])
        .await?;
    assert!(
        !http_capabilities
            .iter()
            .any(|capability| capability == PRECONFIRMED_LOGS_CAPABILITY)
    );
    assert_rpc_error(
        http.request::<Value, _>("worldchain_getPreconfirmedLogs", rpc_params![json!({})])
            .await
            .expect_err("net-only HTTP must not expose the custom Eth API"),
        -32601,
    );
    let ws_capabilities: Vec<String> = ws
        .request("op_supportedCapabilities", rpc_params![])
        .await?;
    assert!(
        ws_capabilities
            .iter()
            .any(|capability| capability == PRECONFIRMED_LOGS_CAPABILITY)
    );
    assert_rpc_error(
        ws.request::<Value, _>("worldchain_getPreconfirmedLogs", rpc_params![json!({})])
            .await
            .expect_err("Eth WebSocket must expose the configured, initializing feed"),
        -32050,
    );
    Ok(())
}

#[tokio::test]
async fn preconfirmed_shared_listener_keeps_subscriptions_websocket_only() -> eyre::Result<()> {
    let (_, nodes, _exec, _env, _spammer) = WorldChainTestBuilder::builder()
        .flashblocks(true)
        .preconfirmed_logs(true)
        .ws_rpc(true)
        .shared_rpc_port(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let handle = nodes[0].node.inner.rpc_server_handle();
    assert_eq!(handle.http_local_addr(), handle.ws_local_addr());
    let http = nodes[0]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("expected HTTP RPC client"))?;
    let ws = handle
        .ws_client()
        .await
        .ok_or_else(|| eyre!("expected WebSocket RPC client"))?;
    let capabilities: Vec<String> = ws
        .request("op_supportedCapabilities", rpc_params![])
        .await?;
    assert!(
        capabilities
            .iter()
            .any(|capability| capability == PRECONFIRMED_LOGS_CAPABILITY)
    );
    assert_rpc_error(
        ws.request::<Value, _>("worldchain_getPreconfirmedLogs", rpc_params![json!({})])
            .await
            .expect_err("shared WebSocket query must reach the initializing feed"),
        -32050,
    );
    assert_rpc_error(
        ws.subscribe::<Value, _>(
            "worldchain_subscribe",
            rpc_params!["logs", json!({})],
            "worldchain_unsubscribe",
        )
        .await
        .expect_err("shared WebSocket subscription must validate its kind"),
        -32602,
    );
    assert_rpc_error(
        ws.subscribe::<Value, _>(
            "worldchain_subscribe",
            rpc_params!["preconfirmedLogs", json!({})],
            "worldchain_unsubscribe",
        )
        .await
        .expect_err("shared WebSocket subscription must reach the initializing feed"),
        -32050,
    );
    for error in [
        http.request::<Value, _>(
            "worldchain_subscribe",
            rpc_params!["preconfirmedLogs", json!({})],
        )
        .await
        .expect_err("HTTP must reject subscriptions before dispatch"),
        http.request::<Value, _>(
            "worldchain_unsubscribe",
            rpc_params!["unknown-subscription"],
        )
        .await
        .expect_err("HTTP must reject unsubscribe before dispatch"),
    ] {
        assert_rpc_error(error, -32603);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forkchoice_with_an_unrelated_grant_does_not_block_payload_builds() -> eyre::Result<()> {
    let (_, nodes, _exec, env, _spammer) = WorldChainTestBuilder::builder()
        .nodes(1)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let parent = nodes[0].node.block_hash(0);
    let chain_spec = nodes[0].node.inner.chain_spec();
    let timestamp = current_timestamp() + 10;
    let attributes = build_payload_attributes(
        timestamp,
        encode_eip1559_params(chain_spec.as_ref(), timestamp)?,
        Some(vec![TX_SET_L1_BLOCK.clone()]),
    );
    let mut other_attributes = attributes.clone();
    other_attributes.0.payload_attributes.timestamp += 2;
    let handle = &nodes[0]
        .ext_context
        .as_ref()
        .expect("Flashblocks context")
        .flashblocks_handle;
    let unrelated_grant = create_authorization_generator(
        parent,
        handle.builder_sk()?.verifying_key(),
    )(other_attributes.clone());
    let engine = env.node_clients[0].engine.http_client();
    let fcu = ForkchoiceState {
        head_block_hash: parent,
        safe_block_hash: parent,
        finalized_block_hash: parent,
    };

    let response = tokio::time::timeout(
        Duration::from_secs(3),
        FlashblocksEngineApiExtClient::<OpEngineTypes>::flashblocks_fork_choice_updated_v3(
            &engine,
            fcu,
            Some(attributes),
            Some(unrelated_grant),
        ),
    )
    .await
    .wrap_err("forkchoice stalled for an unrelated grant")??;
    assert!(matches!(
        response.payload_status.status,
        PayloadStatusEnum::Valid
    ));
    let first = response.payload_id.expect("first payload ID");

    let response = tokio::time::timeout(
        Duration::from_secs(3),
        EngineApiClient::<OpEngineTypes>::fork_choice_updated_v3(
            &engine,
            fcu,
            Some(other_attributes),
        ),
    )
    .await
    .wrap_err("ordinary forkchoice stalled after the unrelated grant")??;
    assert!(matches!(
        response.payload_status.status,
        PayloadStatusEnum::Valid
    ));
    let second = response.payload_id.expect("second payload ID");
    assert_ne!(first, second);
    for id in [first, second] {
        tokio::time::timeout(
            Duration::from_secs(3),
            EngineApiClient::<OpEngineTypes>::get_payload_v5(&engine, id),
        )
        .await??;
    }
    assert!(matches!(
        handle.publishing_status(),
        PublishingStatus::NotPublishing { .. }
    ));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preconfirmed_registered_logs_stream_and_resume() -> eyre::Result<()> {
    let (_, nodes, _exec, env, _spammer) = WorldChainTestBuilder::builder()
        .nodes(2)
        .flashblocks(true)
        .preconfirmed_logs(true)
        .flashblock_evidence(true)
        .flashblock_receipt_proofs(true)
        .ws_rpc(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let follower = &nodes[1].node;
    let http = follower
        .rpc_client()
        .ok_or_else(|| eyre!("expected HTTP RPC client"))?;
    let rpc = follower.inner.rpc_server_handle();
    assert_ne!(rpc.http_local_addr(), rpc.ws_local_addr());
    let ws = rpc
        .ws_client()
        .await
        .ok_or_else(|| eyre!("expected WebSocket RPC client"))?;
    let (deployment_tx, emitter, topics) = registered_event_deployment();
    let filter = json!({"address": emitter, "topics": [topics[0]]});

    let parent_hash = nodes[0].node.block_hash(0);
    let chain_spec = nodes[0].node.inner.chain_spec();
    let timestamp = current_timestamp() + 2;
    let attributes = build_payload_attributes(
        timestamp,
        encode_eip1559_params(chain_spec.as_ref(), timestamp)?,
        Some(vec![TX_SET_L1_BLOCK.clone(), deployment_tx]),
    );
    let builder = nodes[0]
        .ext_context
        .as_ref()
        .ok_or_else(|| eyre!("expected Flashblocks context"))?;
    let builder_key = builder.flashblocks_handle.builder_sk()?.verifying_key();
    let authorization =
        create_authorization_generator(parent_hash, builder_key)(attributes.clone());
    let engine = env.node_clients[0].engine.http_client();
    let fcu = FlashblocksEngineApiExtClient::<OpEngineTypes>::flashblocks_fork_choice_updated_v3(
        &engine,
        ForkchoiceState {
            head_block_hash: parent_hash,
            safe_block_hash: parent_hash,
            finalized_block_hash: parent_hash,
        },
        Some(attributes),
        Some(authorization),
    )
    .await?;
    assert!(matches!(
        fcu.payload_status.status,
        PayloadStatusEnum::Valid
    ));
    let payload_id = fcu.payload_id.ok_or_else(|| eyre!("missing payload ID"))?;

    // Poll an actual follower's validated receipt feed rather than injecting RPC-store state.
    let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match http
                .request::<Value, _>(
                    "worldchain_getPreconfirmedLogs",
                    rpc_params![filter.clone()],
                )
                .await
            {
                Ok(snapshot) => break Ok::<_, eyre::Report>(snapshot),
                Err(RpcError::Call(error)) if error.code() == -32050 => {}
                Err(error) => return Err(error.into()),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .wrap_err("timed out waiting for the follower's initial validated view")??;
    assert_eq!(snapshot["version"], 1);
    assert_eq!(snapshot["chainId"], json!(chain_spec.chain.id()));
    assert_eq!(snapshot["status"], "ready");
    assert_eq!(snapshot["canonical"]["number"], 0);
    assert_eq!(snapshot["canonical"]["hash"], json!(parent_hash));
    assert_eq!(snapshot["view"]["parentHash"], json!(parent_hash));
    assert_eq!(snapshot["view"]["blockNumber"], 1);
    assert_eq!(snapshot["hasMore"], false);
    assert!(response_logs(&snapshot).is_empty());

    let mut subscription = ws
        .subscribe::<Value, _>(
            "worldchain_subscribe",
            rpc_params!["preconfirmedLogs", filter.clone()],
            "worldchain_unsubscribe",
        )
        .await?;
    let notification = tokio::time::timeout(Duration::from_secs(2), subscription.next())
        .await?
        .ok_or_else(|| eyre!("subscription closed before its snapshot"))??;
    assert_eq!(notification["type"], "update");
    assert!(response_logs(&notification["result"]).is_empty());

    // Positive tips ensure each transaction improves the warmed payload's fee total.
    let event_tx = raw_tx(
        0,
        eip1559()
            .chain_id(chain_spec.chain.id())
            .to(emitter)
            .gas_limit(100_000)
            .max_fee_per_gas(200_000_000_000)
            .max_priority_fee_per_gas(1_000_000_000)
            .call(),
    )
    .await;
    let tx_hash: B256 = env.node_clients[0]
        .rpc
        .request("eth_sendRawTransaction", rpc_params![event_tx])
        .await?;
    let notification = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let notification = subscription
                .next()
                .await
                .ok_or_else(|| eyre!("subscription closed before the Registered event"))??;
            assert_eq!(notification["type"], "update");
            if !response_logs(&notification["result"]).is_empty() {
                break Ok::<_, eyre::Report>(notification);
            }
        }
    })
    .await
    .wrap_err("timed out waiting for the follower's Registered log notification")??;
    let view = &notification["result"]["view"];
    let id = FlashblockEvidenceId {
        payload_id: serde_json::from_value(view["payloadId"].clone())?,
        index: serde_json::from_value(view["flashblockIndex"].clone())?,
        block_hash: serde_json::from_value(view["blockHash"].clone())?,
    };
    let local = nodes[0]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("builder RPC unavailable"))?;
    let evidence: FlashblockEvidence = http
        .request("worldchain_getFlashblockEvidence", rpc_params![id])
        .await?;
    for original in [
        ws.request::<FlashblockEvidence, _>("worldchain_getFlashblockEvidence", rpc_params![id])
            .await?,
        local
            .request::<FlashblockEvidence, _>("worldchain_getFlashblockEvidence", rpc_params![id])
            .await?,
    ] {
        assert_eq!(original, evidence);
    }

    let head: Value = http
        .request("eth_getBlockByNumber", rpc_params!["latest", false])
        .await?;
    assert_eq!(head["hash"], json!(parent_hash));
    let capabilities: Vec<String> = ws
        .request("op_supportedCapabilities", rpc_params![])
        .await?;
    assert!(
        capabilities
            .iter()
            .any(|item| item == world_chain_primitives::receipt_proof::CAPABILITY)
    );
    let proof = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match http
                .request::<FlashblockReceiptProof, _>(
                    "worldchain_getFlashblockReceiptProof",
                    rpc_params![id, tx_hash],
                )
                .await
            {
                Ok(proof) => return Ok(proof),
                Err(RpcError::Call(err))
                    if err.code() == -32082
                        && err
                            .data()
                            .is_some_and(|data| data.get().contains("\"notRetained\"")) => {}
                Err(err) => return Err(err),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .wrap_err("waiting for the exact executed receipt proof")??;
    let receipt = proof.verify_receipt(
        &evidence,
        chain_spec.chain.id(),
        builder.authorizer_vk,
        id,
        tx_hash,
    )?;
    let registered = alloy_primitives::Log {
        address: emitter,
        data: alloy_primitives::LogData::new(topics.to_vec(), Bytes::new())
            .ok_or_else(|| eyre!("too many event topics"))?,
    };
    verify_log(&receipt, 0, &registered)?;
    verify_log(&receipt, 1, &registered)?;
    let complete: FlashblockReceipts = ws
        .request("worldchain_getFlashblockReceipts", rpc_params![id])
        .await?;
    let receipts = complete.verify(&evidence, chain_spec.chain.id(), builder.authorizer_vk, id)?;
    assert!(matches!(
        receipts.first(),
        Some(op_alloy_consensus::OpReceiptEnvelope::Deposit(_))
    ));
    assert_eq!(receipts[usize::try_from(proof.transaction_index)?], receipt);
    let streamed_logs = response_logs(&notification["result"]);
    assert_eq!(streamed_logs.len(), 2);
    assert_ne!(streamed_logs[0]["eventId"], streamed_logs[1]["eventId"]);
    for (index, log) in streamed_logs.iter().enumerate() {
        assert_eq!(log["address"], json!(emitter));
        assert_eq!(log["topics"], json!(topics));
        assert_eq!(log["data"], "0x");
        assert_eq!(log["transactionHash"], json!(tx_hash));
        assert_eq!(log["logIndex"], json!(format!("0x{index:x}")));
        assert_eq!(log["removed"], false);
        assert!(log["eventId"].as_str().is_some());
    }
    let reverted_tx = raw_tx(
        0,
        eip1559()
            .chain_id(chain_spec.chain.id())
            .nonce(1)
            .to(emitter)
            .input(Bytes::from_static(&[1]))
            .gas_limit(100_000)
            .max_fee_per_gas(200_000_000_000)
            .max_priority_fee_per_gas(1_000_000_000)
            .call(),
    )
    .await;
    let reverted_hash: B256 = env.node_clients[0]
        .rpc
        .request("eth_sendRawTransaction", rpc_params![reverted_tx])
        .await?;
    let reverted_receipt = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let receipt: Option<Value> = http
                .request("eth_getTransactionReceipt", rpc_params![reverted_hash])
                .await?;
            if let Some(receipt) = receipt {
                break Ok::<_, eyre::Report>(receipt);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .wrap_err("timed out waiting for the follower's reverted transaction receipt")??;
    assert_eq!(reverted_receipt["status"], "0x0");
    assert_eq!(reverted_receipt["logs"], json!([]));

    let replay: Value = http
        .request(
            "worldchain_getPreconfirmedLogs",
            rpc_params![filter.clone(), json!({"cursor": snapshot["cursor"]})],
        )
        .await?;
    let replayed_logs = response_logs(&replay);
    assert_eq!(replayed_logs.len(), 2);
    for (replayed, streamed) in replayed_logs.iter().zip(&streamed_logs) {
        assert_eq!(replayed["eventId"], streamed["eventId"]);
    }
    // Wait for the feed to consume the exact validated view containing the failed transaction.
    let snapshot = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let snapshot: Value = http
                .request(
                    "worldchain_getPreconfirmedLogs",
                    rpc_params![filter.clone()],
                )
                .await?;
            if snapshot["view"]["blockHash"] == reverted_receipt["blockHash"] {
                break Ok::<_, eyre::Report>(snapshot);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .wrap_err("timed out waiting for the feed view containing the reverted transaction")??;
    let logs = response_logs(&snapshot);
    assert_eq!(logs.len(), 2, "reverted LOG4s must not reach the feed");
    for (log, streamed) in logs.iter().zip(&streamed_logs) {
        assert_eq!(log["transactionHash"], json!(tx_hash));
        assert_eq!(log["eventId"], streamed["eventId"]);
    }
    let replay: Value = http
        .request(
            "worldchain_getPreconfirmedLogs",
            rpc_params![filter, json!({"cursor": replay["cursor"]})],
        )
        .await?;
    assert!(
        response_logs(&replay).is_empty(),
        "cumulative Flashblocks must not repeat the event"
    );
    let new_id = FlashblockEvidenceId {
        payload_id: serde_json::from_value(snapshot["view"]["payloadId"].clone())?,
        index: serde_json::from_value(snapshot["view"]["flashblockIndex"].clone())?,
        block_hash: serde_json::from_value(snapshot["view"]["blockHash"].clone())?,
    };
    assert!(new_id.index > id.index);
    let (original, newer) = tokio::try_join!(
        http.request::<FlashblockReceiptProof, _>(
            "worldchain_getFlashblockReceiptProof",
            rpc_params![id, tx_hash],
        ),
        ws.request::<FlashblockReceiptProof, _>(
            "worldchain_getFlashblockReceiptProof",
            rpc_params![new_id, tx_hash],
        ),
    )?;
    assert_eq!(original, proof);
    assert_eq!(newer.id, new_id);

    let payload = EngineApiClient::<OpEngineTypes>::get_payload_v5(&engine, payload_id).await?;
    let full_hash = payload
        .execution_payload
        .payload_inner
        .payload_inner
        .payload_inner
        .block_hash;
    let follower_engine = env.node_clients[1].engine.http_client();
    let status: PayloadStatus = follower_engine
        .request(
            "engine_newPayloadV4",
            rpc_params![
                payload.execution_payload,
                Vec::<B256>::new(),
                payload.parent_beacon_block_root,
                Vec::<Bytes>::new()
            ],
        )
        .await?;
    assert!(matches!(status.status, PayloadStatusEnum::Valid));
    let fcu = EngineApiClient::<OpEngineTypes>::fork_choice_updated_v3(
        &follower_engine,
        ForkchoiceState {
            head_block_hash: full_hash,
            safe_block_hash: parent_hash,
            finalized_block_hash: parent_hash,
        },
        None,
    )
    .await?;
    assert!(matches!(
        fcu.payload_status.status,
        PayloadStatusEnum::Valid
    ));
    let head: Value = http
        .request("eth_getBlockByNumber", rpc_params!["latest", false])
        .await?;
    assert_eq!(head["hash"], json!(full_hash));
    let canonical_receipt: Value = http
        .request("eth_getTransactionReceipt", rpc_params![tx_hash])
        .await?;
    assert_eq!(canonical_receipt["blockHash"], json!(full_hash));
    assert_eq!(
        canonical_receipt["logs"]
            .as_array()
            .expect("canonical logs")
            .len(),
        receipt.logs().len()
    );
    for (canonical, signed) in canonical_receipt["logs"]
        .as_array()
        .expect("canonical logs")
        .iter()
        .zip(receipt.logs())
    {
        assert_eq!(canonical["address"], json!(signed.address));
        assert_eq!(canonical["topics"], json!(signed.data.topics()));
        assert_eq!(canonical["data"], json!(signed.data.data));
    }
    assert_rpc_error(
        http.request::<FlashblockReceiptProof, _>(
            "worldchain_getFlashblockReceiptProof",
            rpc_params![id, tx_hash],
        )
        .await
        .expect_err("advanced canonical head must fence the old proof view"),
        -32082,
    );
    tokio::time::timeout(Duration::from_secs(2), subscription.unsubscribe()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_rpc_uses_executed_state_on_follower() -> eyre::Result<()> {
    let (_, nodes, _tasks, env, _spammer) = WorldChainTestBuilder::builder()
        .nodes(2)
        .flashblocks(true)
        .build()
        .setup::<WorldChainDefaultContext>()
        .await?;
    let http = nodes[1]
        .node
        .rpc_client()
        .ok_or_else(|| eyre!("expected follower HTTP RPC"))?;
    let from = Address::with_last_byte(0x42);
    let contract = from.create(0);
    // Store the deployment's NUMBER, then return storage, NUMBER and TIMESTAMP on each call.
    let runtime = alloy_primitives::hex::decode("600054600052436020524260405260606000f3")?;
    let length = u8::try_from(runtime.len())?;
    let mut initcode = vec![
        0x43, 0x60, 0, 0x55, 0x60, length, 0x60, 16, 0x60, 0, 0x39, 0x60, length, 0x60, 0, 0xf3,
    ];
    initcode.extend_from_slice(&runtime);
    let deposit = TxDeposit {
        source_hash: B256::with_last_byte(0x23),
        from,
        to: TxKind::Create,
        mint: U256::from(1),
        value: U256::from(1),
        gas_limit: 200_000,
        is_system_transaction: false,
        input: initcode.into(),
    };
    let deployment: Bytes = OpTxEnvelope::Deposit(Sealed::new_unchecked(deposit, B256::ZERO))
        .encoded_2718()
        .into();
    let before: U256 = http
        .request("eth_getTransactionCount", rpc_params![from, "pending"])
        .await?;
    assert_eq!(before, U256::ZERO);
    let parent_hash = nodes[0].node.block_hash(0);
    let chain_spec = nodes[0].node.inner.chain_spec();
    let timestamp = current_timestamp() + 2;
    let attributes = build_payload_attributes(
        timestamp,
        encode_eip1559_params(chain_spec.as_ref(), timestamp)?,
        Some(vec![TX_SET_L1_BLOCK.clone(), deployment]),
    );
    let builder = nodes[0]
        .ext_context
        .as_ref()
        .ok_or_else(|| eyre!("expected builder context"))?;
    let authorization = create_authorization_generator(
        parent_hash,
        builder.flashblocks_handle.builder_sk()?.verifying_key(),
    )(attributes.clone());
    let engine = env.node_clients[0].engine.http_client();
    let response =
        FlashblocksEngineApiExtClient::<OpEngineTypes>::flashblocks_fork_choice_updated_v3(
            &engine,
            ForkchoiceState {
                head_block_hash: parent_hash,
                safe_block_hash: parent_hash,
                finalized_block_hash: parent_hash,
            },
            Some(attributes),
            Some(authorization),
        )
        .await?;
    assert!(matches!(
        response.payload_status.status,
        PayloadStatusEnum::Valid
    ));
    let code: Bytes = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let code: Bytes = http
                .request("eth_getCode", rpc_params![contract, "pending"])
                .await?;
            if !code.is_empty() {
                break Ok::<_, eyre::Report>(code);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .wrap_err("follower did not execute the deployment Flashblock")??;
    assert_eq!(code.as_ref(), runtime.as_slice());
    let balance: U256 = http
        .request("eth_getBalance", rpc_params![contract, "pending"])
        .await?;
    assert_eq!(balance, U256::from(1));
    let nonce: U256 = http
        .request("eth_getTransactionCount", rpc_params![from, "pending"])
        .await?;
    assert_eq!(nonce, U256::from(1));
    let storage: B256 = http
        .request("eth_getStorageAt", rpc_params![contract, "0x0", "pending"])
        .await?;
    assert_eq!(U256::from_be_slice(storage.as_slice()), U256::from(1));
    for tag in ["latest", "safe", "finalized"] {
        let canonical: Bytes = http
            .request("eth_getCode", rpc_params![contract, tag])
            .await?;
        assert!(
            canonical.is_empty(),
            "{tag} must not include the pending deployment"
        );
    }
    let pending: Value = http
        .request("eth_getBlockByNumber", rpc_params!["pending", false])
        .await?;
    let pending_hash: B256 = serde_json::from_value(pending["hash"].clone())?;
    let selectors = [
        json!("pending"),
        json!(pending_hash),
        json!({"blockHash": pending_hash, "requireCanonical": false}),
    ];
    let call = json!({"to": contract, "gas": "0x186a0"});
    let simulation = json!({"blockStateCalls": [{"calls": [call.clone()]}], "validation": false});
    for selector in &selectors {
        let simulated: Value = http
            .request("eth_simulateV1", rpc_params![simulation.clone(), selector])
            .await?;
        let output: Bytes = serde_json::from_value(simulated[0]["calls"][0]["returnData"].clone())?;
        assert_eq!(output.len(), 96);
        assert_eq!(U256::from_be_slice(&output[..32]), U256::from(1));
        assert_eq!(U256::from_be_slice(&output[32..64]), U256::from(2));
        assert!(U256::from_be_slice(&output[64..]) > U256::from(timestamp));
    }
    for selector in &selectors {
        let (output, gas, access_list, bundled) = tokio::join!(
            http.request::<Bytes, _>("eth_call", rpc_params![call.clone(), selector]),
            http.request::<U256, _>("eth_estimateGas", rpc_params![call.clone(), selector]),
            http.request::<Value, _>("eth_createAccessList", rpc_params![call.clone(), selector]),
            http.request::<Value, _>(
                "eth_callMany",
                rpc_params![
                    json!([{"transactions": [call.clone()]}]),
                    json!({"blockNumber": selector})
                ]
            ),
        );
        assert!(
            output.is_ok() && gas.is_ok() && access_list.is_ok() && bundled.is_ok(),
            "selector {selector}: call={output:?}, estimate={gas:?}, access_list={access_list:?}, bundled={bundled:?}"
        );
        let output = output?;
        assert_eq!(output.len(), 96);
        assert_eq!(U256::from_be_slice(&output[..32]), U256::from(1));
        assert_eq!(U256::from_be_slice(&output[32..64]), U256::from(1));
        assert_eq!(U256::from_be_slice(&output[64..]), U256::from(timestamp));
        let bundled_output: Bytes = serde_json::from_value(bundled?[0][0]["value"].clone())?;
        assert_eq!(bundled_output, output);
        assert!(gas? > U256::from(21_000));
        assert!(
            access_list?["accessList"]
                .as_array()
                .expect("access list")
                .iter()
                .any(|entry| entry["address"] == json!(contract)
                    && entry["storageKeys"]
                        .as_array()
                        .is_some_and(|keys| keys.contains(&json!(B256::ZERO))))
        );
    }
    let canonical_hash = json!({"blockHash": pending_hash, "requireCanonical": true});
    for method in ["eth_call", "eth_estimateGas", "eth_createAccessList"] {
        assert_rpc_error(
            http.request::<Value, _>(method, rpc_params![call.clone(), canonical_hash.clone()])
                .await
                .expect_err("preconfirmed hash is not canonical"),
            -32001,
        );
    }
    assert_rpc_error(
        http.request::<Value, _>("eth_simulateV1", rpc_params![simulation, canonical_hash])
            .await
            .expect_err("simulation requires canonical hash"),
        -32000,
    );
    assert_rpc_error(
        http.request::<Value, _>(
            "eth_callMany",
            rpc_params![
                json!([{"transactions": [call.clone()]}]),
                json!({"blockNumber": {"blockHash": pending_hash, "requireCanonical": true}})
            ],
        )
        .await
        .expect_err("bundled call requires canonical hash"),
        -32001,
    );
    let canonical_output: Bytes = http
        .request("eth_call", rpc_params![call, "latest"])
        .await?;
    assert!(canonical_output.is_empty());
    let latest: U256 = http.request("eth_blockNumber", rpc_params![]).await?;
    assert_eq!(
        latest,
        U256::ZERO,
        "assertions must run before canonicalization"
    );
    Ok(())
}
