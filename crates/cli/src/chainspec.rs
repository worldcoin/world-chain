use std::sync::Arc;

use reth_cli::chainspec::{ChainSpecParser, parse_genesis};
use world_chain_chainspec::{WorldChainSpec, WorldChainSpecExt};

/// World Chain chain specification parser.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct WorldChainSpecParser;

impl ChainSpecParser for WorldChainSpecParser {
    type ChainSpec = WorldChainSpec;

    const SUPPORTED_CHAINS: &'static [&'static str] = world_chain_chainspec::SUPPORTED_CHAINS;

    fn default_value() -> Option<&'static str> {
        // The upstream default was Optimism. Never silently switch an existing node to chain 480.
        None
    }

    fn parse(s: &str) -> eyre::Result<Arc<Self::ChainSpec>> {
        chain_value_parser(s)
    }
}

/// Clap value parser for [`WorldChainSpec`]s.
///
/// Matches either a World Chain preset, a path to a genesis JSON file, or an in-memory genesis
/// JSON string.
pub fn chain_value_parser(s: &str) -> eyre::Result<Arc<WorldChainSpec>> {
    if let Some(world_chain_spec) = WorldChainSpec::parse_chain(s) {
        Ok(world_chain_spec)
    } else if reth_optimism_chainspec::SUPPORTED_CHAINS.contains(&s) {
        eyre::eyre::bail!(
            "unsupported chain preset '{s}': use worldchain, worldchain-sepolia, dev or a genesis file"
        );
    } else {
        Ok(Arc::new(WorldChainSpec::from_world_genesis(parse_genesis(
            s,
        )?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_known_chain_spec() {
        for &chain in WorldChainSpecParser::SUPPORTED_CHAINS {
            assert!(
                <WorldChainSpecParser as ChainSpecParser>::parse(chain).is_ok(),
                "Failed to parse {chain}"
            );
        }
    }

    #[test]
    fn custom_genesis_is_still_supported() {
        let json = r#"{"config":{"chainId":12345}}"#;
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("genesis.json");
        std::fs::write(&path, json).expect("write genesis");
        for input in [json, path.to_str().expect("genesis path")] {
            let spec = chain_value_parser(input).expect("custom genesis");
            assert_eq!(spec.inner.chain.id(), 12345);
        }
    }

    #[test]
    fn unsupported_op_presets_are_rejected() {
        for &name in reth_optimism_chainspec::SUPPORTED_CHAINS {
            if !matches!(name, "worldchain" | "worldchain-sepolia" | "dev") {
                assert!(WorldChainSpec::parse_chain(name).is_none());
                let err = chain_value_parser(name).expect_err("unsupported OP preset");
                assert!(
                    err.to_string().contains("unsupported chain preset"),
                    "{name}"
                );
            }
        }
    }
}
