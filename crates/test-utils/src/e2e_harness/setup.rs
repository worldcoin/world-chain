use crate::{
    DEV_WORLD_ID, ERC1967_IMPLEMENTATION_SLOT, GENESIS, L1_BLOCK_PREDEPLOY, PBH_DEV_ENTRYPOINT,
    SET_L1_BLOCK_SELECTOR, SYSTEM_DEPOSITOR, WORLD_ID_ACCOUNT_MANAGER,
    WORLD_ID_ACCOUNT_MANAGER_IMPL_V1, WORLD_ID_ACCOUNT_MANAGER_IMPL_V1_RUNTIME_BYTECODE,
    WORLD_ID_ACCOUNT_MANAGER_RUNTIME_BYTECODE,
    node::{test_config_with_peers_and_gossip, tx},
    utils::{account, signer, tree_root},
};
use alloy_eips::{eip2718::Encodable2718, eip7685::EMPTY_REQUESTS_HASH};
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_network::{Ethereum, EthereumWallet, NetworkTransactionBuilder};
use alloy_primitives::{Address, B64, Sealed, hex};
use alloy_provider::RootProvider;
use alloy_rpc_types::TransactionRequest;
use alloy_rpc_types_engine::{
    CancunPayloadFields, ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3,
    PraguePayloadFields,
};
use bon::Builder;
use ed25519_dalek::SigningKey;
use eyre::eyre::eyre;
use op_alloy_consensus::{OpTxEnvelope, TxDeposit, encode_holocene_extra_data};
use op_alloy_rpc_types_engine::{
    OpExecutionData, OpExecutionPayload, OpExecutionPayloadSidecar, OpExecutionPayloadV4,
};
use reth_chainspec::{EthChainSpec, EthereumHardforks};
use reth_e2e_test_utils::{
    Adapter, NodeHelperType, TmpDB,
    testsuite::{BlockInfo, Environment, NodeClient, NodeState},
};
use reth_engine_tree::tree::TreeConfig;
use reth_network_api::test_utils::PeersHandleProvider;
use reth_node_api::{
    ConsensusEngineHandle, EngineTypes, FullNodeTypesAdapter, NodeAddOns, NodeTypes,
    NodeTypesWithDBAdapter, PayloadAttributes, PayloadTypes,
};
use reth_node_builder::{
    EngineNodeLauncher, Node, NodeBuilder, NodeComponents, NodeComponentsBuilder, NodeConfig,
    NodeHandle,
    rpc::{EngineValidatorAddOn, RethRpcAddOns},
};
use reth_node_core::args::{PayloadBuilderArgs, RpcServerArgs, TxPoolArgs};
use reth_optimism_forks::OpHardfork;
use reth_optimism_node::OpPayloadAttributes;
use reth_optimism_payload_builder::OpPayloadAttrs;
use reth_provider::providers::{BlockchainProvider, ChainStorage};
use reth_rpc_server_types::RpcModuleSelection;
use reth_tasks::{Runtime, TaskExecutor};
use revm_primitives::{B256, Bytes, TxKind, U256};
use std::{
    collections::BTreeMap,
    net::TcpListener,
    ops::Range,
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tracing::{info, span};
use world_chain_chainspec::{WorldChainSpec, WorldChainSpecBuilder};
use world_chain_node::{
    engine_transport::LocalEngine,
    node::{WorldChainNode, WorldChainNodeContext, WorldChainNodePrimitiveTypes},
};
use world_chain_primitives::{
    flashblocks::Flashblock, p2p::Authorization, payload_id::force_op_payload_id_v3,
};

use world_chain_pool::{
    root::LATEST_ROOT_SLOT,
    validator::{MAX_U16, PBH_GAS_LIMIT_SLOT, PBH_NONCE_LIMIT_SLOT},
};
use world_chain_rpc::{EthApiExtServer, SequencerClient, WorldChainEthApiExt};

use super::spammer::{TxSpammer, TxType};

/// Decode a static hex constant into raw bytecode for genesis allocation.
///
/// The bytecode constants are formatted with `concat!` for readability, so this
/// helper accepts whitespace and an optional `0x` prefix while still failing
/// fast if the checked-in constant is malformed.
fn bytes_from_hex(hex_str: &str) -> Bytes {
    let normalized: String = hex_str
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    Bytes::from(hex::decode(normalized.trim_start_matches("0x")).expect("valid bytecode hex"))
}

/// Encode an address as a 32-byte storage word.
///
/// Solidity stores `address` values right-aligned in a full EVM word. The
/// ERC-1967 implementation slot therefore needs the proxy implementation
/// address left-padded with zeros.
fn address_word(address: Address) -> B256 {
    let mut word = [0u8; 32];
    word[12..32].copy_from_slice(address.as_slice());
    B256::from(word)
}

/// Decode a fixed 32-byte hex constant used as a storage key.
fn b256_from_hex(hex_str: &str) -> B256 {
    B256::from_slice(&hex::decode(hex_str).expect("valid B256 hex"))
}

/// Build the storage injected into the preloaded account-manager proxy.
///
/// Genesis preloading installs runtime bytecode directly, so the proxy
/// constructor never gets a chance to set its implementation. This storage map
/// performs exactly that constructor side effect by writing the ERC-1967
/// implementation slot. Initialization data is intentionally not modeled here.
fn world_id_account_manager_proxy_storage() -> BTreeMap<B256, B256> {
    BTreeMap::from_iter([(
        b256_from_hex(ERC1967_IMPLEMENTATION_SLOT),
        address_word(WORLD_ID_ACCOUNT_MANAGER_IMPL_V1),
    )])
}

fn create_l1_attributes_deposit_tx() -> Bytes {
    let mut calldata = SET_L1_BLOCK_SELECTOR.to_vec();
    calldata.extend_from_slice(&[0u8; 32]);
    calldata.extend_from_slice(&[0u8; 32]);
    calldata.extend_from_slice(&[0u8; 32]);
    calldata.extend_from_slice(&[0u8; 32]);
    calldata.extend_from_slice(&[0u8; 32]);

    let deposit = TxDeposit {
        source_hash: revm_primitives::B256::ZERO,
        from: SYSTEM_DEPOSITOR,
        to: TxKind::Call(L1_BLOCK_PREDEPLOY),
        mint: U256::ZERO,
        value: U256::ZERO,
        gas_limit: 1_000_000,
        is_system_transaction: true,
        input: calldata.into(),
    };

    let sealed_deposit = Sealed::new_unchecked(deposit, revm_primitives::B256::ZERO);
    let envelope = OpTxEnvelope::Deposit(sealed_deposit);
    let mut buf = Vec::new();
    envelope.encode_2718(&mut buf);
    buf.into()
}

/// Encoded Optimism L1 attributes deposit transaction.
///
/// Optimism payloads require this system transaction as the first transaction in
/// every block. The harness uses a single zero-valued fixture because tests only
/// need the transaction to satisfy block-shape rules.
pub static TX_SET_L1_BLOCK: LazyLock<Bytes> = LazyLock::new(create_l1_attributes_deposit_tx);

pub struct WorldChainTestingNodeContext<T: WorldChainTestContextBounds>
where
    WorldChainNode<T>: WorldChainNodeTestBounds<T>,
{
    pub node: WorldChainNodeTestContext<T>,
    pub ext_context: WorldChainNodeExtContext<T>,
    pub beacon_engine_handle: ConsensusEngineHandle<<WorldChainNode<T> as NodeTypes>::Payload>,
    pub local_engine: Option<RootProvider>,
}

type WorldChainNodeExtContext<T> = <T as WorldChainNodeContext<
    FullNodeTypesAdapter<
        WorldChainNode<T>,
        TmpDB,
        BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
    >,
>>::ExtContext;

type WorldChainNodeTestContext<T> = NodeHelperType<
    WorldChainNode<T>,
    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
>;

/// Builder for in-process World Chain test swarms.
///
/// The defaults match the historical `setup` helper: one node, default chain
/// spec, transaction gossip enabled, flashblocks disabled, and no block-size
/// override.
#[derive(Clone, Debug, Builder)]
pub struct WorldChainTestBuilder {
    #[builder(default = 1)]
    nodes: u8,
    #[builder(default)]
    flashblocks: bool,
    #[builder(default)]
    local_engine: bool,
    #[builder(default = true)]
    access_list: bool,
    #[builder(default)]
    tx_peers: bool,
    #[builder(default)]
    disable_gossip: bool,
    #[builder(default)]
    disable_tx_gossip: bool,
    /// Enables the `admin` RPC namespace on the HTTP server (off by default).
    #[builder(default)]
    admin_rpc: bool,
    /// Overrides the HTTP namespaces, including the `admin_rpc` default selection.
    http_api: Option<RpcModuleSelection>,
    /// Enables WebSocket RPC on an unused port (off by default).
    #[builder(default)]
    ws_rpc: bool,
    /// Combines HTTP and WebSocket RPC on one listener instead of separate ports.
    #[builder(default)]
    shared_rpc_port: bool,
    /// Enables the preconfirmed log API (off by default; requires Flashblocks).
    #[builder(default)]
    preconfirmed_logs: bool,
    #[builder(default)]
    flashblock_evidence: bool,
    #[builder(default)]
    flashblock_receipt_proofs: bool,
    verified_blockspace_capacity: Option<u8>,
    unsafe_block_evidence_url: Option<String>,
    block_uncompressed_size_limit: Option<u64>,
    builder_gas_limit: Option<u64>,
    data_dir: Option<PathBuf>,
    tx_pool_args: Option<TxPoolArgs>,
    rpc_tx_fee_cap: Option<u128>,
    sequencer_url: Option<String>,
    #[builder(default = Arc::new(CHAIN_SPEC.clone()))]
    chain_spec: Arc<WorldChainSpec>,
}

impl WorldChainTestBuilder {
    pub async fn setup<T>(
        self,
    ) -> eyre::Result<(
        Range<u8>,
        Vec<WorldChainTestingNodeContext<T>>,
        TaskExecutor,
        Environment<<WorldChainNode<T> as NodeTypes>::Payload>,
        TxSpammer<<WorldChainNode<T> as NodeTypes>::Payload>,
    )>
    where
        T: WorldChainTestContextBounds<ChainSpec = WorldChainSpec>,
        <WorldChainNode<T> as NodeTypes>::Payload: PayloadTypes<PayloadAttributes = OpPayloadAttrs>,
        WorldChainNode<T>: WorldChainNodeTestBounds<T>,
    {
        self.setup_with::<T, _>(world_chain_payload_attributes)
            .await
    }

    pub async fn setup_with<T, G>(
        self,
        attributes_generator: G,
    ) -> eyre::Result<(
        Range<u8>,
        Vec<WorldChainTestingNodeContext<T>>,
        TaskExecutor,
        Environment<<WorldChainNode<T> as NodeTypes>::Payload>,
        TxSpammer<<WorldChainNode<T> as NodeTypes>::Payload>,
    )>
    where
        T: WorldChainTestContextBounds<ChainSpec = WorldChainSpec>,
        WorldChainNode<T>: WorldChainNodeTestBounds<T>,
        G: Fn(
                u64,
            )
                -> <<WorldChainNode<T> as NodeTypes>::Payload as PayloadTypes>::PayloadAttributes
            + Send
            + Sync
            + Copy
            + 'static,
    {
        setup_inner::<T, G>(self, attributes_generator).await
    }
}

pub async fn setup<T>(
    num_nodes: u8,
    attributes_generator: impl Fn(u64) -> <<WorldChainNode<T> as NodeTypes>::Payload as PayloadTypes>::PayloadAttributes + Send + Sync + Copy + 'static,
    flashblocks_enabled: bool,
) -> eyre::Result<(
    Range<u8>,
    Vec<WorldChainTestingNodeContext<T>>,
    TaskExecutor,
    Environment<<WorldChainNode<T> as NodeTypes>::Payload>,
    TxSpammer<<WorldChainNode<T> as NodeTypes>::Payload>,
)>
where
    T: WorldChainTestContextBounds<ChainSpec = WorldChainSpec>,
    WorldChainNode<T>: WorldChainNodeTestBounds<T>,
{
    WorldChainTestBuilder::builder()
        .nodes(num_nodes)
        .flashblocks(flashblocks_enabled)
        .build()
        .setup_with::<T, _>(attributes_generator)
        .await
}

pub async fn setup_with_block_uncompressed_size_limit<T>(
    num_nodes: u8,
    attributes_generator: impl Fn(u64) -> <<WorldChainNode<T> as NodeTypes>::Payload as PayloadTypes>::PayloadAttributes + Send + Sync + Copy + 'static,
    flashblocks_enabled: bool,
    block_uncompressed_size_limit: Option<u64>,
    chain_spec: Arc<WorldChainSpec>,
) -> eyre::Result<(
    Range<u8>,
    Vec<WorldChainTestingNodeContext<T>>,
    TaskExecutor,
    Environment<<WorldChainNode<T> as NodeTypes>::Payload>,
    TxSpammer<<WorldChainNode<T> as NodeTypes>::Payload>,
)>
where
    T: WorldChainTestContextBounds<ChainSpec = WorldChainSpec>,
    WorldChainNode<T>: WorldChainNodeTestBounds<T>,
{
    WorldChainTestBuilder::builder()
        .nodes(num_nodes)
        .flashblocks(flashblocks_enabled)
        .maybe_block_uncompressed_size_limit(block_uncompressed_size_limit)
        .chain_spec(chain_spec)
        .build()
        .setup_with::<T, _>(attributes_generator)
        .await
}

/// Setup multiple nodes with optional transaction propagation peer configuration
pub async fn setup_with_tx_peers<T>(
    num_nodes: u8,
    attributes_generator: impl Fn(u64) -> <<WorldChainNode<T> as NodeTypes>::Payload as PayloadTypes>::PayloadAttributes + Send + Sync + Copy + 'static,
    enable_tx_peers: bool,
    disable_gossip: bool,
    flashblocks_enabled: bool,
    chain_spec: Arc<WorldChainSpec>,
) -> eyre::Result<(
    Range<u8>,
    Vec<WorldChainTestingNodeContext<T>>,
    TaskExecutor,
    Environment<<WorldChainNode<T> as NodeTypes>::Payload>,
    TxSpammer<<WorldChainNode<T> as NodeTypes>::Payload>,
)>
where
    T: WorldChainTestContextBounds<ChainSpec = WorldChainSpec>,
    WorldChainNode<T>: WorldChainNodeTestBounds<T>,
{
    WorldChainTestBuilder::builder()
        .nodes(num_nodes)
        .flashblocks(flashblocks_enabled)
        .tx_peers(enable_tx_peers)
        .disable_gossip(disable_gossip)
        .chain_spec(chain_spec)
        .build()
        .setup_with::<T, _>(attributes_generator)
        .await
}

async fn setup_inner<T, G>(
    config: WorldChainTestBuilder,
    attributes_generator: G,
) -> eyre::Result<(
    Range<u8>,
    Vec<WorldChainTestingNodeContext<T>>,
    TaskExecutor,
    Environment<<WorldChainNode<T> as NodeTypes>::Payload>,
    TxSpammer<<WorldChainNode<T> as NodeTypes>::Payload>,
)>
where
    T: WorldChainTestContextBounds<ChainSpec = WorldChainSpec>,
    WorldChainNode<T>: WorldChainNodeTestBounds<T>,
    G: Fn(u64) -> <<WorldChainNode<T> as NodeTypes>::Payload as PayloadTypes>::PayloadAttributes
        + Send
        + Sync
        + Copy
        + 'static,
{
    let WorldChainTestBuilder {
        nodes: num_nodes,
        tx_peers: enable_tx_peers,
        disable_gossip,
        disable_tx_gossip,
        flashblocks: flashblocks_enabled,
        local_engine,
        access_list,
        admin_rpc,
        http_api,
        ws_rpc,
        shared_rpc_port,
        preconfirmed_logs,
        flashblock_evidence,
        flashblock_receipt_proofs,
        verified_blockspace_capacity,
        unsafe_block_evidence_url,
        block_uncompressed_size_limit,
        builder_gas_limit,
        data_dir,
        tx_pool_args,
        rpc_tx_fee_cap,
        sequencer_url,
        chain_spec,
    } = config;
    unsafe {
        std::env::set_var("PRIVATE_KEY", DEV_WORLD_ID.to_string());
    }

    let exec = Runtime::test();

    let mut rpc_args = RpcServerArgs::default()
        .with_unused_ports()
        .with_auth_unused_port()
        .with_http_unused_port()
        .with_http();
    if ws_rpc {
        rpc_args = rpc_args.with_ws().with_ws_unused_port();
    }
    if admin_rpc {
        // Expose all standard namespaces (incl. `admin`) so the
        // `admin_tracingDirectives` endpoint is reachable in tests.
        rpc_args = rpc_args.with_http_api(RpcModuleSelection::All);
    }
    if let Some(http_api) = http_api {
        rpc_args = rpc_args.with_http_api(http_api);
    }
    if let Some(fee_cap) = rpc_tx_fee_cap {
        rpc_args.rpc_tx_fee_cap = fee_cap;
    }

    let mut node_config: NodeConfig<WorldChainSpec> = NodeConfig::new(chain_spec.clone())
        .with_chain(chain_spec)
        .with_rpc(rpc_args)
        .with_payload_builder(PayloadBuilderArgs {
            deadline: Duration::from_secs(12),
            max_payload_tasks: 20,
            gas_limit: Some(200_000_000), // 200MGas
            interval: Duration::from_millis(200),
            ..Default::default()
        })
        .with_unused_ports();
    if let Some(tx_pool_args) = tx_pool_args {
        node_config = node_config.with_txpool(tx_pool_args);
    }

    // discv5 ports seem to be clashing
    node_config.network.discovery.disable_discovery = true;
    node_config.network.discovery.addr = [127, 0, 0, 1].into();

    // is 0.0.0.0 by default
    node_config.network.addr = [127, 0, 0, 1].into();

    let mut environment = Environment::<<WorldChainNode<T> as NodeTypes>::Payload>::default();
    environment.block_timestamp_increment = 12;

    let mut node_contexts =
        Vec::<WorldChainTestingNodeContext<T>>::with_capacity(num_nodes as usize);

    let mut spammer = TxSpammer::<<WorldChainNode<T> as NodeTypes>::Payload> {
        rpc: Vec::new(),
        sequence: vec![TxType::Sstore, TxType::Deploy, TxType::DeployAndDestruct],
    };

    for idx in 0..num_nodes {
        let span = span!(tracing::Level::INFO, "test_node", idx);
        let _enter = span.enter();

        // Configure tx_peers if enabled and this is not the first node
        let config = if enable_tx_peers && idx > 0 {
            // Collect peer IDs from all previously created nodes
            let previous_peer_ids: Vec<reth_network_peers::PeerId> = node_contexts
                .iter()
                .map(|n| n.node.network.record().id)
                .collect();

            test_config_with_peers_and_gossip(
                Some(previous_peer_ids),
                disable_gossip,
                flashblocks_enabled,
                access_list,
            )
        } else {
            test_config_with_peers_and_gossip(
                None,
                disable_gossip,
                flashblocks_enabled,
                access_list,
            )
        };
        let mut config = config;
        config.args.rollup.sequencer.clone_from(&sequencer_url);
        config.args.preconfirmed_logs = preconfirmed_logs;
        config.args.flashblock_evidence = flashblock_evidence;
        config.args.flashblock_receipt_proofs = flashblock_receipt_proofs;
        if let Some(capacity) = verified_blockspace_capacity {
            config.args.pbh.verified_blockspace_capacity = capacity;
        }
        config.args.unsafe_block_evidence_url = unsafe_block_evidence_url.clone();
        config.args.builder.block_uncompressed_size_limit = block_uncompressed_size_limit;
        if ws_rpc && !shared_rpc_port {
            // Reth combines HTTP and WS when both configured socket addresses use port zero.
            let listener = TcpListener::bind((node_config.rpc.ws_addr, 0))?;
            node_config.rpc.ws_port = listener.local_addr()?.port();
        }

        node_config.network.disable_tx_gossip = disable_tx_gossip;
        if let Some(gas_limit) = builder_gas_limit {
            node_config.builder.gas_limit = Some(gas_limit);
        }
        let node = WorldChainNode::<T>::new(config.args.clone().into_config(&mut node_config)?);

        let ext_context = node.ext_context::<FullNodeTypesAdapter<
            WorldChainNode<T>,
            TmpDB,
            BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
        >>();
        let (local_tx, local_rx) = if local_engine {
            let (send, recv) = tokio::sync::oneshot::channel();
            (Some(send), Some(recv))
        } else {
            (None, None)
        };

        let builder = NodeBuilder::new(node_config.clone());
        let builder = match &data_dir {
            Some(root) => {
                builder.testing_node_with_datadir(exec.clone(), root.join(idx.to_string()))
            }
            None => builder.testing_node(exec.clone()),
        };
        let NodeHandle {
            node,
            node_exit_future: _,
        } =
            builder
                .with_types_and_provider::<WorldChainNode<T>, BlockchainProvider<
                    NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>,
                >>()
                .with_components(node.components_builder())
                .with_add_ons(node.add_ons())
                .extend_rpc_modules(move |ctx| {
                    let provider = ctx.provider().clone();
                    let pool = ctx.pool().clone();
                    let sequencer_client = config.args.rollup.sequencer.map(SequencerClient::new);
                    let eth_api_ext = WorldChainEthApiExt::new(pool, provider, sequencer_client);
                    ctx.modules.replace_configured(eth_api_ext.into_rpc())?;
                    Ok(())
                })
                .on_rpc_started(move |ctx, _| {
                    if let Some(tx) = local_tx {
                        let client = LocalEngine::client(
                            ctx.auth_module.module_mut().clone().into(),
                            Duration::from_secs(2),
                        );
                        tx.send(RootProvider::new(client))
                            .map_err(|_| eyre!("local test Engine client receiver closed"))?;
                    }
                    Ok(())
                })
                .launch_with_fn(|builder| {
                    let launcher = EngineNodeLauncher::new(
                        builder.task_executor().clone(),
                        builder.config().datadir(),
                        TreeConfig::default(),
                    );
                    builder.launch_with(launcher)
                })
                .await?;

        let beacon_engine_handle = node.add_ons_handle.beacon_engine_handle.clone();
        let mut node = WorldChainNodeTestContext::new(node, attributes_generator).await?;
        let genesis = node.inner.chain_spec().sealed_genesis_header();

        node.update_forkchoice(genesis.hash(), genesis.hash())
            .await?;

        // Connect each node in a chain.
        if let Some(previous_node) = node_contexts.last_mut() {
            previous_node.node.connect(&mut node).await;
        }

        // Connect last node with the first if there are more than two
        if idx + 1 == num_nodes
            && num_nodes > 2
            && let Some(first_node) = node_contexts.first_mut()
        {
            node.connect(&mut first_node.node).await;
        }

        let world_chain_test_node = WorldChainTestingNodeContext {
            node,
            ext_context,
            beacon_engine_handle,
            local_engine: match local_rx {
                Some(recv) => Some(recv.await?),
                None => None,
            },
        };

        node_contexts.push(world_chain_test_node);
    }

    for n in &node_contexts {
        let node = &n.node;
        let rpc = node
            .rpc_client()
            .ok_or_else(|| eyre!("Failed to create HTTP RPC client for node"))?;

        let auth = node.auth_server_handle();
        let url = node.rpc_url();
        let client: NodeClient<<WorldChainNode<T> as NodeTypes>::Payload> =
            NodeClient::new_with_beacon_engine(rpc, auth, url, n.beacon_engine_handle.clone());

        environment.node_clients.push(client.clone());

        let node_state = NodeState {
            current_block_info: Some(BlockInfo {
                hash: node.inner.chain_spec().sealed_genesis_header().hash(),
                timestamp: node.inner.chain_spec().sealed_genesis_header().timestamp,
                number: node.inner.chain_spec().sealed_genesis_header().number,
            }),
            ..Default::default()
        };
        environment.node_states.push(node_state);
        spammer.rpc.push(client);
    }

    Ok((0..5, node_contexts, exec, environment, spammer))
}

pub static CHAIN_SPEC: LazyLock<WorldChainSpec> = LazyLock::new(|| {
    let spec: Genesis = serde_json::from_str(GENESIS).expect("genesis should parse");
    WorldChainSpecBuilder::default()
        .chain(spec.config.chain_id.into())
        .genesis(
            spec.extend_accounts(vec![(
                DEV_WORLD_ID,
                GenesisAccount::default().with_storage(Some(BTreeMap::from_iter(vec![(
                    LATEST_ROOT_SLOT.into(),
                    tree_root().into(),
                )]))),
            )])
            .extend_accounts(vec![(
                PBH_DEV_ENTRYPOINT,
                GenesisAccount::default().with_storage(Some(BTreeMap::from_iter(vec![
                    (PBH_GAS_LIMIT_SLOT.into(), U256::from(15000000).into()),
                    (
                        PBH_NONCE_LIMIT_SLOT.into(),
                        (MAX_U16 << U256::from(160)).into(),
                    ),
                ]))),
            )])
            .extend_accounts(vec![
                (
                    WORLD_ID_ACCOUNT_MANAGER_IMPL_V1,
                    GenesisAccount::default().with_code(Some(bytes_from_hex(
                        WORLD_ID_ACCOUNT_MANAGER_IMPL_V1_RUNTIME_BYTECODE,
                    ))),
                ),
                (
                    WORLD_ID_ACCOUNT_MANAGER,
                    GenesisAccount::default()
                        .with_code(Some(bytes_from_hex(
                            WORLD_ID_ACCOUNT_MANAGER_RUNTIME_BYTECODE,
                        )))
                        .with_storage(Some(world_id_account_manager_proxy_storage())),
                ),
            ])
            .extend_accounts(vec![(
                account(0),
                GenesisAccount::default().with_balance(U256::from(100_000_000_000_000_000u64)),
            )]),
        )
        .karst_activated()
        .build()
});

// ============================================================================
// Test Helpers
// ============================================================================

/// Get the current Unix timestamp in seconds
pub fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Create an authorization generator closure for flashblocks tests
pub fn create_authorization_generator(
    block_hash: B256,
    builder_verifying_key: ed25519_dalek::VerifyingKey,
) -> impl Fn(OpPayloadAttrs) -> Authorization + Clone {
    move |attrs: OpPayloadAttrs| {
        let authorizer_sk = SigningKey::from_bytes(&[0; 32]);
        let payload_id = force_op_payload_id_v3(attrs.payload_id(&block_hash));
        Authorization::new(
            payload_id,
            attrs.payload_attributes.timestamp,
            &authorizer_sk,
            builder_verifying_key,
        )
    }
}

/// Build OpPayloadAttributes with common defaults
pub fn build_payload_attributes(
    timestamp: u64,
    eip1559_params: B64,
    transactions: Option<Vec<Bytes>>,
) -> OpPayloadAttrs {
    OpPayloadAttributes {
        payload_attributes: alloy_rpc_types_engine::PayloadAttributes {
            timestamp,
            prev_randao: B256::random(),
            suggested_fee_recipient: Address::random(),
            withdrawals: Some(vec![]),
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: None,
            target_gas_limit: None,
        },
        transactions,
        no_tx_pool: Some(false),
        eip_1559_params: Some(eip1559_params),
        gas_limit: Some(200_000_000), // 200MGas
        min_base_fee: CHAIN_SPEC
            .is_fork_active_at_timestamp(OpHardfork::Jovian, timestamp)
            .then_some(0),
    }
    .into()
}

/// Build default World Chain payload attributes for e2e block production.
pub fn world_chain_payload_attributes(timestamp: u64) -> OpPayloadAttrs {
    let eip1559_params =
        encode_eip1559_params(&*CHAIN_SPEC, timestamp).expect("eip1559 params should encode");
    build_payload_attributes(timestamp, eip1559_params, None)
}

/// Encode EIP-1559 parameters for Holocene from a chain spec at a given timestamp
pub fn encode_eip1559_params<C: EthChainSpec>(chain_spec: &C, timestamp: u64) -> eyre::Result<B64> {
    let eip1559 = encode_holocene_extra_data(
        Default::default(),
        chain_spec.base_fee_params_at_timestamp(timestamp),
    )?;
    let arr: [u8; 8] = eip1559[1..=8].try_into()?;
    Ok(B64::from(arr))
}

/// Sign a transaction request and return the raw encoded bytes
pub async fn sign_transaction(tx_request: TransactionRequest, wallet: &EthereumWallet) -> Bytes {
    let signed =
        <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(tx_request, wallet)
            .await
            .unwrap();
    signed.encoded_2718().into()
}

/// Create and sign a test transaction, returning both raw bytes and tx hash
pub async fn create_test_transaction(signer_index: u32, nonce: u64) -> (Bytes, B256) {
    let tx_request = tx(
        CHAIN_SPEC.chain.id(),
        None,
        nonce,
        Address::default(),
        210_000,
    );
    let wallet = EthereumWallet::from(signer(signer_index));
    let signed =
        <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(tx_request, &wallet)
            .await
            .unwrap();
    (signed.encoded_2718().into(), *signed.tx_hash())
}

pub fn execution_data_from_from_reduced_flashblock(
    flashblock: Flashblock,
    spec: Arc<WorldChainSpec>,
) -> OpExecutionData {
    let base = flashblock.base().unwrap();
    let delta = flashblock.diff();

    let mut op_execution_payload = OpExecutionPayload::v3(ExecutionPayloadV3 {
        payload_inner: ExecutionPayloadV2 {
            payload_inner: ExecutionPayloadV1 {
                parent_hash: base.parent_hash,
                fee_recipient: base.fee_recipient,
                state_root: delta.state_root,
                receipts_root: delta.receipts_root,
                logs_bloom: delta.logs_bloom,
                prev_randao: base.prev_randao,
                block_number: base.block_number,
                gas_limit: base.gas_limit,
                gas_used: delta.gas_used,
                block_hash: delta.block_hash,
                transactions: flashblock.diff().transactions.clone(),
                timestamp: base.timestamp,
                extra_data: base.extra_data.clone(),
                base_fee_per_gas: base.base_fee_per_gas,
            },
            withdrawals: delta.withdrawals.clone(),
        },
        blob_gas_used: 0,
        excess_blob_gas: 0,
    });

    if spec.is_fork_active_at_timestamp(OpHardfork::Isthmus, base.timestamp) {
        info!(
            target: "flashblocks",
            "Upgrading execution payload to V4 for Isthmus fork"
        );
        op_execution_payload =
            OpExecutionPayload::V4(OpExecutionPayloadV4::from_v3_with_withdrawals_root(
                op_execution_payload.as_v3().unwrap().clone(),
                delta.withdrawals_root,
            ))
    }

    let sidecar = match op_execution_payload {
        OpExecutionPayload::V3(_) => OpExecutionPayloadSidecar::v3(CancunPayloadFields::new(
            base.parent_beacon_block_root,
            vec![],
        )),
        OpExecutionPayload::V4(_) => OpExecutionPayloadSidecar::v4(
            CancunPayloadFields::new(base.parent_beacon_block_root, vec![]),
            PraguePayloadFields::new(EMPTY_REQUESTS_HASH),
        ),
        _ => unreachable!(),
    };

    OpExecutionData {
        payload: op_execution_payload.clone(),
        sidecar,
    }
}

/// Consolidated trait bound for a World Chain testing context.
pub trait WorldChainTestContextBounds:
    WorldChainNodePrimitiveTypes<Payload: EngineTypes, ChainSpec: EthereumHardforks>
    + WorldChainNodeContext<
        FullNodeTypesAdapter<
            WorldChainNode<Self>,
            TmpDB,
            BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
        >,
        AddOns: NodeAddOns<
            Adapter<
                WorldChainNode<Self>,
                BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
            >,
        > + RethRpcAddOns<
            Adapter<
                WorldChainNode<Self>,
                BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
            >,
        > + EngineValidatorAddOn<
            Adapter<
                WorldChainNode<Self>,
                BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
            >,
        >,
        ComponentsBuilder: NodeComponentsBuilder<
            FullNodeTypesAdapter<
                WorldChainNode<Self>,
                TmpDB,
                BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
            >,
            Components: NodeComponents<
                FullNodeTypesAdapter<
                    WorldChainNode<Self>,
                    TmpDB,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
                >,
                Network: PeersHandleProvider,
            >,
        >,
    > + Send
    + Sync
    + 'static
where
    WorldChainNode<Self>: NodeTypes<
            Primitives = <Self as WorldChainNodePrimitiveTypes>::Primitives,
            ChainSpec = <Self as WorldChainNodePrimitiveTypes>::ChainSpec,
            Payload = <Self as WorldChainNodePrimitiveTypes>::Payload,
            Storage: ChainStorage<<Self as WorldChainNodePrimitiveTypes>::Primitives>,
        > + Node<
            FullNodeTypesAdapter<
                WorldChainNode<Self>,
                TmpDB,
                BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
            >,
            AddOns = <Self as WorldChainNodeContext<
                FullNodeTypesAdapter<
                    WorldChainNode<Self>,
                    TmpDB,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
                >,
            >>::AddOns,
            ComponentsBuilder: NodeComponentsBuilder<
                FullNodeTypesAdapter<
                    WorldChainNode<Self>,
                    TmpDB,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
                >,
                Components: NodeComponents<
                    FullNodeTypesAdapter<
                        WorldChainNode<Self>,
                        TmpDB,
                        BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<Self>, TmpDB>>,
                    >,
                    Network: PeersHandleProvider,
                >,
            >,
        >,
{
}

impl<T> WorldChainTestContextBounds for T
where
    T: WorldChainNodePrimitiveTypes<Payload: EngineTypes, ChainSpec: EthereumHardforks>
        + WorldChainNodeContext<
            FullNodeTypesAdapter<
                WorldChainNode<T>,
                TmpDB,
                BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
            >,
            AddOns: NodeAddOns<
                Adapter<
                    WorldChainNode<T>,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
                >,
            > + RethRpcAddOns<
                Adapter<
                    WorldChainNode<T>,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
                >,
            > + EngineValidatorAddOn<
                Adapter<
                    WorldChainNode<T>,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
                >,
            >,
            ComponentsBuilder: NodeComponentsBuilder<
                FullNodeTypesAdapter<
                    WorldChainNode<T>,
                    TmpDB,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
                >,
                Components: NodeComponents<
                    FullNodeTypesAdapter<
                        WorldChainNode<T>,
                        TmpDB,
                        BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
                    >,
                    Network: PeersHandleProvider,
                >,
            >,
        >,
    WorldChainNode<T>: NodeTypes<
            Primitives = <T as WorldChainNodePrimitiveTypes>::Primitives,
            ChainSpec = <T as WorldChainNodePrimitiveTypes>::ChainSpec,
            Payload = <T as WorldChainNodePrimitiveTypes>::Payload,
            Storage: ChainStorage<<T as WorldChainNodePrimitiveTypes>::Primitives>,
        > + Node<
            FullNodeTypesAdapter<
                WorldChainNode<T>,
                TmpDB,
                BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
            >,
            AddOns = <T as WorldChainNodeContext<
                FullNodeTypesAdapter<
                    WorldChainNode<T>,
                    TmpDB,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
                >,
            >>::AddOns,
            ComponentsBuilder: NodeComponentsBuilder<
                FullNodeTypesAdapter<
                    WorldChainNode<T>,
                    TmpDB,
                    BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
                >,
                Components: NodeComponents<
                    FullNodeTypesAdapter<
                        WorldChainNode<T>,
                        TmpDB,
                        BlockchainProvider<NodeTypesWithDBAdapter<WorldChainNode<T>, TmpDB>>,
                    >,
                    Network: PeersHandleProvider,
                >,
            >,
        >,
{
}

/// Wrapper trait that consolidates all trait bounds for `WorldChainNode<T>` in testing.
pub trait WorldChainNodeTestBounds<T>:
    NodeTypes<
        Primitives = <T as WorldChainNodePrimitiveTypes>::Primitives,
        ChainSpec = <T as WorldChainNodePrimitiveTypes>::ChainSpec,
        Payload = <T as WorldChainNodePrimitiveTypes>::Payload,
        Storage: ChainStorage<<T as WorldChainNodePrimitiveTypes>::Primitives>,
    > + Node<
        FullNodeTypesAdapter<Self, TmpDB, BlockchainProvider<NodeTypesWithDBAdapter<Self, TmpDB>>>,
        AddOns = T::AddOns,
        ComponentsBuilder = T::ComponentsBuilder,
    >
where
    T: WorldChainTestContextBounds,
{
}

impl<T, Ctx> WorldChainNodeTestBounds<Ctx> for T
where
    T: NodeTypes<
            Primitives = <Ctx as WorldChainNodePrimitiveTypes>::Primitives,
            ChainSpec = <Ctx as WorldChainNodePrimitiveTypes>::ChainSpec,
            Payload = <Ctx as WorldChainNodePrimitiveTypes>::Payload,
            Storage: ChainStorage<<Ctx as WorldChainNodePrimitiveTypes>::Primitives>,
        > + Node<
            FullNodeTypesAdapter<T, TmpDB, BlockchainProvider<NodeTypesWithDBAdapter<T, TmpDB>>>,
            AddOns = Ctx::AddOns,
            ComponentsBuilder = Ctx::ComponentsBuilder,
        >,
    Ctx: WorldChainTestContextBounds,
{
}
