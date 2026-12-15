#![warn(unused_crate_dependencies)]

mod builder;
mod hardfork;
mod spec;

pub use builder::WorldChainSpecBuilder;
pub use hardfork::{WorldChainHardfork, WorldChainHardforks};
pub use spec::{
    JOVIAN_UPGRADE_TIMESTAMP_MAINNET, JOVIAN_UPGRADE_TIMESTAMP_SEPOLIA,
    KARST_UPGRADE_TIMESTAMP_MAINNET, KARST_UPGRADE_TIMESTAMP_SEPOLIA, WorldChainSpec,
    WorldChainSpecExt,
};

/// Presets compatible with World Chain's fork schedule.
pub const SUPPORTED_CHAINS: &[&str] = &["worldchain", "worldchain-sepolia", "dev"];
