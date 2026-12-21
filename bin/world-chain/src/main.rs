mod embedded;
mod embedded_batcher;
mod embedded_ha;

use eyre::config::HookBuilder;
use reth_optimism_consensus::OpBeaconConsensus;
use reth_tracing::tracing::info;
use std::sync::Arc;
use world_chain_chainspec::WorldChainSpec;
use world_chain_cli::{
    Cli, WorldChainArgs, WorldChainNodeConfig, WorldChainRpcModuleValidator, WorldChainSpecParser,
};
use world_chain_evm::WorldChainEvmConfig;
use world_chain_node::{context::WorldChainDefaultContext, node::WorldChainNode, proof_history};

#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Debug, clap::Args)]
struct Arguments {
    #[command(flatten)]
    execution: WorldChainArgs,
    /// Run Kona in-process with the execution client using the given rollup configuration.
    #[arg(long = "experimental-kona")]
    kona: Option<std::path::PathBuf>,
}

fn main() {
    dotenvy::dotenv().ok();

    reth_cli_util::sigsegv_handler::install();

    HookBuilder::default()
        .theme(eyre::config::Theme::new())
        .install()
        .expect("failed to install error handler");

    // Enable backtraces unless a RUST_BACKTRACE value has already been explicitly provided.
    if std::env::var_os("RUST_BACKTRACE").is_none() {
        unsafe {
            std::env::set_var("RUST_BACKTRACE", "1");
        }
    }

    world_chain_node::init_version_metadata();

    let result = Cli::<WorldChainSpecParser, Arguments, WorldChainRpcModuleValidator>::parse_args()
        .run::<WorldChainNode<WorldChainDefaultContext>, _, _, _>(
            |mut builder, args| async move {
                info!(target: "reth::cli", "Launching node");
                let config: WorldChainNodeConfig =
                    args.execution.into_config(builder.config_mut())?;
                if let Some(path) = args.kona {
                    return embedded::launch(builder, config, &path).await;
                }

                info!(target: "reth::cli", "Starting in Flashblocks mode");
                proof_history::launch_node(builder, config).await
            },
            |chain_spec: Arc<WorldChainSpec>| {
                (
                    WorldChainEvmConfig::optimism(chain_spec.clone()),
                    Arc::new(OpBeaconConsensus::new(chain_spec)),
                )
            },
        );

    if let Err(err) = result {
        eprintln!("Error: {err:?}");
        std::process::exit(1);
    }
}
