use std::{
    fs::File,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    num::NonZeroUsize,
    path::Path,
    sync::Arc,
    time::Duration,
};

use crate::{
    embedded_batcher::{Batcher, Config as BatcherConfig},
    embedded_ha::{Config as HaConfig, Quorum},
};
use alloy_primitives::{Address, B256};
use alloy_provider::{Provider, RootProvider};
use alloy_signer_local::PrivateKeySigner;
use enr::k256;
use eyre::eyre::{Context, ensure, eyre};
use kona_disc::LocalNode;
use kona_genesis::{L1ChainConfig, RollupConfig};
use kona_gossip::{GaterConfig, PeerAddr};
use kona_node_service::{
    EmbeddedConductor, EngineConfig, L1ConfigBuilder, NetworkConfig, NodeMode, RollupNodeBuilder,
    SequencerConfig,
};
use kona_providers_alloy::{AlloyChainProvider, BlockLabel, OnlineBeaconClient};
use kona_rpc::RpcBuilder;
use kona_sources::{BlockSigner, RemoteSigner};
use libp2p::{
    Multiaddr,
    identity::{Keypair, secp256k1},
    multiaddr::Protocol,
};
use op_alloy_network::Optimism;
use reth_chainspec::EthChainSpec;
use reth_db::DatabaseEnv;
use reth_node_builder::{NodeBuilder, WithLaunchContext};
use serde::Deserialize;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use url::Url;
use world_chain_chainspec::WorldChainSpec;
use world_chain_cli::WorldChainNodeConfig;
use world_chain_node::{
    engine_transport::{LocalEngine, LocalFlashblockAuthorizer, LocalPublicationFence},
    proof_history::start_node_with_local_engine,
    version::WORLD_CHAIN_CLIENT_VERSION,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmbeddedConfig {
    rollup: RollupConfig,
    l1: L1ChainConfig,
    l1_rpc: Url,
    l1_beacon: Url,
    #[serde(default)]
    trust_l1_rpc: bool,
    #[serde(default)]
    static_peers: Vec<String>,
    #[serde(default)]
    slot_duration: Option<u64>,
    rpc_port: u16,
    sequencer: Option<DevnetSequencer>,
    batcher: Option<BatcherConfig>,
    ha: Option<HaConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DevnetSequencer {
    p2p_listen: SocketAddrV4,
    p2p_key_file: std::path::PathBuf,
    signer: UnsafeBlockSigner,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum UnsafeBlockSigner {
    Local { key_file: std::path::PathBuf },
    Remote { endpoint: Url },
}

impl UnsafeBlockSigner {
    fn configure(&self, expected: Address) -> eyre::Result<BlockSigner> {
        ensure!(
            expected != Address::ZERO,
            "L1 SystemConfig has no unsafe block signer"
        );
        match self {
            Self::Local { key_file } => {
                let key = std::fs::read_to_string(key_file)
                    .map_err(|_| eyre!("failed to read the unsafe block signer key file"))?;
                let key: B256 = key
                    .trim()
                    .parse()
                    .map_err(|_| eyre!("invalid unsafe block signer key"))?;
                let signer = PrivateKeySigner::from_bytes(&key)
                    .map_err(|_| eyre!("invalid unsafe block signer key"))?;
                ensure!(
                    signer.address() == expected,
                    "unsafe block signer does not match L1 SystemConfig"
                );
                Ok(BlockSigner::Local(signer))
            }
            Self::Remote { endpoint } => {
                ensure!(
                    matches!(endpoint.scheme(), "http" | "https")
                        && endpoint.host_str().is_some()
                        && endpoint.username().is_empty()
                        && endpoint.password().is_none()
                        && endpoint.query().is_none()
                        && endpoint.fragment().is_none(),
                    "remote unsafe block signer requires an HTTP(S) URL without credentials or URL parameters"
                );
                Ok(BlockSigner::Remote(RemoteSigner {
                    endpoint: endpoint.clone(),
                    address: expected,
                    client_cert: None,
                    ca_cert: None,
                    headers: Default::default(),
                }))
            }
        }
    }
}

fn static_network(config: &EmbeddedConfig, signer: Address) -> eyre::Result<NetworkConfig> {
    let listen = config.sequencer.as_ref().map_or_else(
        || SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        |sequencer| sequencer.p2p_listen,
    );
    let bind = (*listen.ip()).into();
    let peer = if let Some(sequencer) = &config.sequencer {
        let text = std::fs::read_to_string(&sequencer.p2p_key_file)
            .map_err(|_| eyre!("failed to read the sequencer P2P identity key file"))?;
        let mut bytes = text
            .trim()
            .parse::<B256>()
            .map_err(|_| eyre!("invalid sequencer P2P identity key"))?
            .0;
        let secret = secp256k1::SecretKey::try_from_bytes(&mut bytes)
            .map_err(|_| eyre!("invalid sequencer P2P identity key"))?;
        Keypair::from(secp256k1::Keypair::from(secret))
    } else {
        Keypair::generate_secp256k1()
    };
    let secret = peer
        .clone()
        .try_into_secp256k1()
        .map_err(|_| eyre!("expected a secp256k1 peer key"))?
        .secret()
        .to_bytes();
    let key = k256::ecdsa::SigningKey::from_bytes(&secret.into())
        .map_err(|_| eyre!("invalid peer key"))?;
    let mut address = Multiaddr::from(bind);
    address.push(Protocol::Tcp(listen.port()));
    let static_peers = config
        .static_peers
        .iter()
        .map(|value| value.parse::<PeerAddr>())
        .collect::<Result<_, _>>()
        .map_err(|_| eyre!("invalid static peer in the rollup configuration"))?;
    Ok(NetworkConfig {
        discovery_config: NetworkConfig::discv5_config(SocketAddr::new(bind, 0).into(), None),
        discovery_address: LocalNode::new(key, bind, 0, 0),
        discovery_interval: Duration::from_secs(5),
        discovery_randomize: None,
        discovery_enabled: false,
        gossip_address: address,
        unsafe_block_signer: signer,
        keypair: peer,
        gossip_config: kona_gossip::default_config_builder()
            .build()
            .map_err(|error| eyre!("invalid gossip configuration: {error}"))?,
        scoring: Default::default(),
        topic_scoring: false,
        monitor_peers: None,
        bootstore: None,
        gater_config: GaterConfig {
            peer_redialing: Some(12),
            dial_period: Duration::from_secs(60),
        },
        bootnodes: Default::default(),
        static_peers,
        allowed_subnets: Default::default(),
        rollup_config: config.rollup.clone(),
        gossip_signer: config
            .sequencer
            .as_ref()
            .map(|sequencer| sequencer.signer.configure(signer))
            .transpose()?,
    })
}

pub async fn launch(
    mut builder: WithLaunchContext<NodeBuilder<DatabaseEnv, WorldChainSpec>>,
    execution: WorldChainNodeConfig,
    path: &Path,
) -> eyre::Result<()> {
    let file = File::open(path).wrap_err_with(|| {
        format!(
            "open rollup configuration {} (override the path with --rollup.config)",
            path.display()
        )
    })?;
    let mut options: EmbeddedConfig = serde_json::from_reader(file).map_err(|error| {
        eyre!(
            "invalid embedded rollup configuration at line {} column {}",
            error.line(),
            error.column()
        )
    })?;
    let chain = &builder.config().chain;
    let sequencer = options.sequencer.is_some();
    ensure!(
        options.batcher.is_none() || sequencer,
        "embedded batcher requires devnet sequencer mode"
    );
    ensure!(
        options.ha.is_none() || (sequencer && options.batcher.is_some()),
        "embedded HA requires a sequencer and batcher on each member"
    );
    let signing_deadline = sequencer.then(|| Duration::from_secs(options.rollup.block_time.max(1)));
    ensure!(
        chain.chain().id() == options.rollup.l2_chain_id.id(),
        "rollup chain ID does not match execution"
    );
    ensure!(
        chain.chain().id() != 480,
        "experimental embedded rollup cannot run World Chain mainnet"
    );
    ensure!(
        !sequencer || chain.chain().id() != 4801,
        "experimental sequencing is restricted to local devnets"
    );
    ensure!(
        chain.genesis_hash() == options.rollup.genesis.l2.hash,
        "rollup genesis does not match execution"
    );
    ensure!(
        options.rollup.hardforks.lagoon_time.is_none() && !options.rollup.is_alt_da_enabled(),
        "unsupported rollup configuration"
    );
    ensure!(
        !execution.args.builder.enabled
            && execution.pbh_wallet.is_none()
            && execution.publication_signer.is_none()
            && execution.grant_signer.is_none()
            && execution
                .args
                .flashblocks
                .as_ref()
                .is_none_or(|flashblocks| {
                    !flashblocks.force_publish
                        && (sequencer
                            || (flashblocks.builder_sk.is_none()
                                && flashblocks.override_authorizer_sk.is_none()))
                }),
        "embedded mode requires PBH, remote Flashblock signing, and force publication disabled"
    );
    let authorizer = match execution.args.flashblocks.as_ref() {
        Some(config) if sequencer && config.enabled => config
            .builder_sk
            .as_ref()
            .map(|builder| {
                let authorizer = config.override_authorizer_sk.clone().ok_or_else(|| {
                    eyre!("local Flashblock publication requires an authorizer key")
                })?;
                Ok::<_, eyre::Report>(LocalFlashblockAuthorizer::new(
                    authorizer,
                    builder.verifying_key(),
                ))
            })
            .transpose()?,
        _ => None,
    };
    ensure!(
        execution.args.rollup.sequencer.is_none(),
        "embedded rollup requires transaction forwarding disabled"
    );
    ensure!(
        execution.args.unsafe_block_evidence_url.is_none(),
        "embedded rollup requires external unsafe evidence forwarding disabled"
    );
    ensure!(
        options.l1_rpc.scheme() == "http" || options.l1_rpc.scheme() == "https",
        "expected an HTTP L1 execution endpoint"
    );
    ensure!(
        options.l1_beacon.scheme() == "http" || options.l1_beacon.scheme() == "https",
        "expected an HTTP L1 beacon endpoint"
    );
    ensure!(
        builder.config().engine.num_state_masking_blocks() == 0,
        "state masking is unsupported"
    );
    let l1_rpc = kona_sources::rpc::l1(options.l1_rpc.clone());
    let l1_chain = l1_rpc
        .get_chain_id()
        .await
        .map_err(|_| eyre!("failed to read the L1 chain ID"))?;
    ensure!(
        l1_chain == options.rollup.l1_chain_id,
        "rollup configuration L1 chain ID does not match the endpoint"
    );
    let l1 = AlloyChainProvider::new(
        l1_rpc,
        NonZeroUsize::new(1024).ok_or_else(|| eyre!("invalid L1 cache capacity"))?,
        options.trust_l1_rpc,
    );
    let anchor = l1
        .block_info_by_number_for_reset(options.rollup.genesis.l1.number)
        .await
        .map_err(|_| eyre!("failed to read the configured L1 genesis origin"))?;
    ensure!(
        anchor.hash == options.rollup.genesis.l1.hash,
        "rollup genesis L1 origin does not match the endpoint"
    );
    let head = l1
        .block_info_by_label(BlockLabel::Latest)
        .await
        .map_err(|_| eyre!("failed to read the L1 head"))?;
    let signer = l1
        .unsafe_block_signer(options.rollup.l1_system_config_address, head.hash)
        .await
        .map_err(|_| eyre!("failed to read the unsafe block signer from L1"))?;
    let network = static_network(&options, signer)?;
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let (quorum, quorum_runtime) = if let Some(config) = options.ha.take() {
        let fleet = Quorum::fleet_id(
            &config,
            options.rollup.genesis.l1.hash,
            options.rollup.genesis.l2.hash,
            alloy_primitives::keccak256(serde_json::to_vec(&options.rollup)?),
        );
        let (quorum, runtime) = Quorum::prepare(config, directory, fleet)
            .await
            .wrap_err("initialize HA quorum")?;
        (Some(quorum), Some(runtime))
    } else {
        (None, None)
    };
    let fence = quorum
        .as_ref()
        .map(|quorum| LocalPublicationFence::new(Arc::new(quorum.clone())));
    let authorizer = authorizer.map(|authorizer| authorizer.with_publication_fence(fence.clone()));
    let rpc = RpcBuilder {
        socket: SocketAddr::new(Ipv4Addr::LOCALHOST.into(), options.rpc_port),
    };
    let beacon = OnlineBeaconClient {
        base: options.l1_beacon.as_str().trim_end_matches('/').to_owned(),
        inner: kona_reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .wrap_err("initialize L1 beacon client")?,
        l1_slot_duration: options.slot_duration,
    };
    let node_config = builder.config_mut();
    node_config.network.addr = options.sequencer.as_ref().map_or_else(
        || Ipv4Addr::LOCALHOST.into(),
        |config| (*config.p2p_listen.ip()).into(),
    );
    node_config.network.discovery.disable_discovery = true;
    let executor = builder.task_executor().clone();
    let (module, node_exit_future) =
        start_node_with_local_engine(builder, execution, fence).await?;
    let local_engine =
        LocalEngine::client_with_authorizer(module.into(), Duration::from_secs(10), authorizer);
    let l2 = RootProvider::<Optimism>::new(local_engine.clone());
    if let Some(quorum) = &quorum {
        quorum.attach_execution(l2.clone())?;
    }
    let rollup_config = Arc::new(options.rollup.clone());
    let (batcher, pause) = if let Some(config) = options.batcher {
        let (batcher, pause) = Batcher::prepare(
            config,
            directory,
            options.l1_rpc.clone(),
            l2.clone(),
            rollup_config.clone(),
            quorum.clone(),
        )
        .await
        .wrap_err("initialize embedded L1 batcher")?;
        (Some(batcher), Some(pause))
    } else {
        (None, None)
    };
    let engine = EngineConfig {
        config: rollup_config,
        mode: if sequencer {
            NodeMode::Sequencer
        } else {
            NodeMode::Validator
        },
        provider: l2,
    };
    let l1 = L1ConfigBuilder {
        chain_config: options.l1,
        provider: l1,
        beacon: options.l1_beacon,
        slot_duration_override: options.slot_duration,
        epoch_poll_interval: Duration::from_secs(12),
    };
    let mut rollup = RollupNodeBuilder::new(
        WORLD_CHAIN_CLIENT_VERSION.to_owned(),
        options.rollup,
        l1,
        engine,
        network,
        Some(rpc),
    )
    .with_l1_sync(!sequencer || quorum.is_some());
    if sequencer {
        rollup = rollup.with_sequencer_config(SequencerConfig {
            sequencer_start: quorum.is_none(),
            ..Default::default()
        });
    }
    let rollup = rollup
        .build()
        .with_beacon_client(beacon)
        .with_signing_deadline(signing_deadline)
        .with_discard_client(sequencer.then_some(local_engine))
        .with_batcher_backpressure(pause)
        .with_embedded_conductor(
            quorum.map(|quorum| Arc::new(quorum) as Arc<dyn EmbeddedConductor>),
        );
    let (finished_tx, finished_rx) = oneshot::channel();
    executor.spawn_with_graceful_shutdown_signal(|shutdown| async move {
        let cancellation = CancellationToken::new();
        let running = rollup.run(cancellation.clone());
        let batching = async {
            match batcher {
                Some(batcher) => batcher.run(cancellation.clone()).await,
                None => {
                    cancellation.cancelled().await;
                    Ok(())
                }
            }
            .map_err(|error| format!("embedded L1 batcher: {error:#}"))
        };
        let consensus = async {
            match quorum_runtime {
                Some(runtime) => runtime.run(cancellation.clone()).await,
                None => {
                    cancellation.cancelled().await;
                    Ok(())
                }
            }
            .map_err(|error| format!("embedded quorum: {error:#}"))
        };
        tokio::pin!(running, batching, consensus);
        let result = tokio::select! {
            result = &mut running => {
                cancellation.cancel();
                let (batch, raft) = tokio::join!(batching, consensus);
                result.and(batch).and(raft)
            },
            result = &mut batching => {
                cancellation.cancel();
                let (rollup, raft) = tokio::join!(running, consensus);
                result.and(rollup).and(raft)
            },
            result = &mut consensus => {
                cancellation.cancel();
                let (rollup, batch) = tokio::join!(running, batching);
                result.and(rollup).and(batch)
            },
            guard = shutdown => {
                cancellation.cancel();
                let (rollup, batch, raft) = tokio::join!(running, batching, consensus);
                drop(guard);
                rollup.and(batch).and(raft)
            },
        };
        // The node exit future can finish first during an orderly shutdown.
        let _ = finished_tx.send(result);
    });
    tokio::select! {
        result = node_exit_future => result,
        result = finished_rx => result?.map_err(|error| eyre!("embedded Kona: {error}")),
    }
}
