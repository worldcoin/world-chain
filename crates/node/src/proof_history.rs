//! World Chain node launcher with proof-history support.

use crate::{
    context::WorldChainDefaultContext, engine_transport::register_payload_discard,
    node::WorldChainNode,
};
use eyre::eyre::{ensure, eyre};
use futures_util::FutureExt;
use jsonrpsee::RpcModule;
use reth_db::DatabaseEnv;
use reth_db_api::database_metrics::DatabaseMetrics;
use reth_node_builder::{FullNodeComponents, NodeBuilder, WithLaunchContext};
use reth_node_core::exit::NodeExitFuture;
use reth_optimism_exex::OpProofsExEx;
use reth_optimism_node::OpEngineTypes;
use reth_optimism_rpc::{
    debug::{DebugApiExt, DebugApiOverrideServer},
    eth::proofs::{EthApiExt, EthApiOverrideServer},
};
use reth_optimism_trie::{OpProofsStorage, OpProofsStore, db::MdbxProofsStorage};
use reth_payload_builder::PayloadBuilderHandle;
use reth_rpc_server_types::RethRpcModule;
use reth_tasks::TaskExecutor;
use std::{sync::Arc, time::Duration};
use tokio::{sync::oneshot, time::sleep};
use tracing::info;
use world_chain_chainspec::WorldChainSpec;
use world_chain_cli::WorldChainNodeConfig;
use world_chain_p2p::protocol::handler::FlashblocksHandle;
use world_chain_payload::derived_retry::DerivedPayloadControls;

/// Launches a World Chain node, enabling proof history when requested by
/// `--proofs-history`.
pub async fn launch_node(
    builder: WithLaunchContext<NodeBuilder<DatabaseEnv, WorldChainSpec>>,
    config: WorldChainNodeConfig,
) -> eyre::Result<()> {
    start_node(builder, config, None, None).await?.await
}

/// Starts execution with the authenticated Engine handlers available only in process.
/// The modules are captured after the configured proof-history overrides are installed.
pub async fn start_node_with_local_engine(
    mut builder: WithLaunchContext<NodeBuilder<DatabaseEnv, WorldChainSpec>>,
    config: WorldChainNodeConfig,
    fence: Option<crate::engine_transport::LocalPublicationFence>,
) -> eyre::Result<(RpcModule<()>, NodeExitFuture)> {
    builder.config_mut().rpc.disable_auth_server = true;
    builder.config_mut().rpc.auth_ipc = false;
    let (sender, receiver) = oneshot::channel();
    let exit = start_node(builder, config, Some(sender), fence).await?;
    Ok((receiver.await?, exit))
}

async fn start_node(
    builder: WithLaunchContext<NodeBuilder<DatabaseEnv, WorldChainSpec>>,
    config: WorldChainNodeConfig,
    local_engine: Option<oneshot::Sender<RpcModule<()>>>,
    fence: Option<crate::engine_transport::LocalPublicationFence>,
) -> eyre::Result<NodeExitFuture> {
    ensure!(
        builder.config().engine.num_state_masking_blocks() == 0,
        "--engine.num-state-masking-blocks must be 0 on world-chain: state masking is not supported"
    );
    if !config.args.rollup.proofs_history {
        let context = WorldChainDefaultContext::with_local_publication_fence(config, fence);
        let flashblocks = context.flashblocks_handle();
        let derived_payloads = context.derived_payloads();
        let handle = builder
            .node(WorldChainNode::from_context(context))
            .on_rpc_started(move |ctx, _| {
                let payloads = ctx.node().payload_builder_handle().clone();
                export_local_engine(
                    local_engine,
                    ctx.auth_module.module_mut(),
                    payloads,
                    flashblocks,
                    derived_payloads,
                )
            })
            .launch()
            .await?;
        return Ok(NodeExitFuture::new(handle.wait_for_node_exit()));
    }

    // Defaults to `<reth-data-dir>/historical-proofs` when no explicit storage path is supplied.
    let path = config
        .args
        .rollup
        .history
        .resolve_storage_path(builder.config().datadir().as_ref());

    info!(target: "reth::cli", "Using on-disk storage for proofs history (v2)");
    let storage = Arc::new(
        MdbxProofsStorage::new(&path)
            .map_err(|err| eyre!("failed to open proofs-history storage v2: {err}"))?,
    );
    if storage.holds_only_legacy_v1_data()? {
        return Err(eyre!(
            "Proofs storage at {} only holds legacy v1 data. Use a fresh \
             --proofs-history.storage-path and run 'world-chain proofs init' with that path.",
            path.display()
        ));
    }
    start_with_proof_history(builder, config, storage, local_engine, fence).await
}

/// Installs the proof-history ExEx, RPC overrides, and storage metrics before launching the node.
pub async fn launch_with_proof_history<S>(
    builder: WithLaunchContext<NodeBuilder<DatabaseEnv, WorldChainSpec>>,
    config: WorldChainNodeConfig,
    storage: Arc<S>,
) -> eyre::Result<()>
where
    S: OpProofsStore + DatabaseMetrics + Send + Sync + 'static,
{
    start_with_proof_history(builder, config, storage, None, None)
        .await?
        .await
}

async fn start_with_proof_history<S>(
    builder: WithLaunchContext<NodeBuilder<DatabaseEnv, WorldChainSpec>>,
    config: WorldChainNodeConfig,
    storage: Arc<S>,
    local_engine: Option<oneshot::Sender<RpcModule<()>>>,
    fence: Option<crate::engine_transport::LocalPublicationFence>,
) -> eyre::Result<NodeExitFuture>
where
    S: OpProofsStore + DatabaseMetrics + Send + Sync + 'static,
{
    ensure!(
        builder.config().engine.num_state_masking_blocks() == 0,
        "--engine.num-state-masking-blocks must be 0 on world-chain: state masking is not supported"
    );
    let proofs_storage: OpProofsStorage<Arc<S>> = storage.clone().into();
    let exex_storage = proofs_storage.clone();

    let proofs_history_window = config.args.rollup.proofs_history_window.window;
    let proofs_history_verification_interval =
        config.args.rollup.proofs_history_verification_interval;

    let prefetch_threads = config.args.rollup.proofs_history_prefetch_threads as usize;

    let context = WorldChainDefaultContext::with_local_publication_fence(config, fence);
    let flashblocks = context.flashblocks_handle();
    let derived_payloads = context.derived_payloads();
    let handle = builder
        .node(WorldChainNode::from_context(context))
        .on_node_started(move |node| {
            spawn_proofs_db_metrics(
                node.task_executor,
                storage,
                node.config.metrics.push_gateway_interval,
            );
            Ok(())
        })
        .install_exex("proofs-history", async move |exex_context| {
            Ok(OpProofsExEx::builder(exex_context, exex_storage)
                .with_proofs_history_window(proofs_history_window)
                .with_verification_interval(proofs_history_verification_interval)
                .with_prefetch_threads(prefetch_threads)
                .build()
                .run()
                .boxed())
        })
        .extend_rpc_modules(move |ctx| {
            info!(target: "reth::cli", "Installing namespace-scoped proofs-history RPC overrides");

            let eth_api = EthApiExt::new(ctx.registry.eth_api().clone(), proofs_storage.clone());
            let auth_eth_api =
                EthApiExt::new(ctx.registry.eth_api().clone(), proofs_storage.clone());
            let debug_api = DebugApiExt::new(
                ctx.node().provider().clone(),
                ctx.registry.eth_api().clone(),
                proofs_storage,
                ctx.node().task_executor().clone(),
                ctx.node().evm_config().clone(),
            );

            ctx.modules
                .add_or_replace_if_module_configured(RethRpcModule::Eth, eth_api.into_rpc())?;
            ctx.auth_module
                .replace_auth_methods(auth_eth_api.into_rpc())?;
            ctx.modules
                .add_or_replace_if_module_configured(RethRpcModule::Debug, debug_api.into_rpc())?;
            Ok(())
        })
        .on_rpc_started(move |ctx, _| {
            let payloads = ctx.node().payload_builder_handle().clone();
            export_local_engine(
                local_engine,
                ctx.auth_module.module_mut(),
                payloads,
                flashblocks,
                derived_payloads,
            )
        })
        .launch_with_debug_capabilities()
        .await?;

    Ok(NodeExitFuture::new(handle.wait_for_node_exit()))
}

fn export_local_engine(
    sender: Option<oneshot::Sender<RpcModule<()>>>,
    module: &RpcModule<()>,
    payloads: PayloadBuilderHandle<OpEngineTypes>,
    flashblocks: Option<FlashblocksHandle>,
    derived_payloads: DerivedPayloadControls,
) -> eyre::Result<()> {
    if let Some(sender) = sender {
        let mut internal = module.clone();
        register_payload_discard(&mut internal, payloads, flashblocks, derived_payloads)?;
        sender
            .send(internal)
            .map_err(|_| eyre!("local Engine API receiver closed"))?;
    }
    Ok(())
}

/// Spawns a task that periodically reports metrics for the proofs database.
fn spawn_proofs_db_metrics<S>(
    executor: TaskExecutor,
    storage: Arc<S>,
    metrics_report_interval: Duration,
) where
    S: DatabaseMetrics + Send + Sync + 'static,
{
    executor.spawn_critical_task("op-proofs-storage-metrics", async move {
        info!(
            target: "reth::cli",
            ?metrics_report_interval,
            "Starting op-proofs-storage metrics task"
        );

        loop {
            sleep(metrics_report_interval).await;
            storage.report_metrics();
        }
    });
}
