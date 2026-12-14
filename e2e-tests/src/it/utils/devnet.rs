use std::time::Duration;

use world_chain_devnet::{
    HaSequencerConfig, ObservabilityConfig, WorldDevnet, WorldDevnetBuilder, WorldDevnetPreset,
    is_docker_unavailable,
};

pub async fn try_build_ha_devnet_with_custom_block_time(
    skip_label: &str,
    block_time: Duration,
) -> eyre::Result<Option<WorldDevnet>> {
    let ha_config = HaSequencerConfig::default()
        .with_sequencer_count(2)
        .with_observability(ObservabilityConfig::default());

    match WorldDevnetBuilder::new()
        .preset(WorldDevnetPreset::HaSequencer)
        .ha_sequencer(ha_config)
        .block_time(block_time)
        .build()
        .await
    {
        Ok(devnet) => Ok(Some(devnet)),
        Err(err) if is_docker_unavailable(&err) => {
            eprintln!("skipping {skip_label} because Docker is unavailable: {err:#}");
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// Builds the HA-sequencer full stack for devnet tests.
///
/// `Ok(None)` means Docker is unavailable — the caller should skip, not fail.
pub async fn try_build_ha_devnet(skip_label: &str) -> eyre::Result<Option<WorldDevnet>> {
    try_build_ha_devnet_with_custom_block_time(skip_label, Duration::from_secs(1)).await
}
