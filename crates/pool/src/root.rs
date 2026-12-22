use std::collections::HashSet;

use alloy_consensus::BlockHeader;
use alloy_primitives::{Address, B256, U256, keccak256};
use reth_provider::{BlockReaderIdExt, ProviderError, StateProviderFactory};
use semaphore_rs::Field;

/// Solidity storage in the supported bridged World ID contract.
const ROOT_HISTORY_EXPIRY_SLOT: U256 = U256::ZERO;
pub const LATEST_ROOT_SLOT: U256 = U256::from_limbs([1, 0, 0, 0]);
const ROOT_HISTORY_SLOT: U256 = U256::from_limbs([2, 0, 0, 0]);

fn root_history_key(root: Field) -> B256 {
    let mut slot = [0; 64];
    slot[..32].copy_from_slice(&root.to_be_bytes::<32>());
    slot[32..].copy_from_slice(&ROOT_HISTORY_SLOT.to_be_bytes::<32>());
    keccak256(slot)
}

/// Validates roots against a single canonical state snapshot for each PBH bundle.
#[derive(Debug, Clone)]
pub struct WorldChainRootValidator<Client> {
    client: Client,
    world_id: Address,
}

impl<Client> WorldChainRootValidator<Client>
where
    Client: StateProviderFactory + BlockReaderIdExt,
{
    pub const fn new(client: Client, world_id: Address) -> Self {
        Self { client, world_id }
    }

    pub(crate) fn valid_roots(
        &self,
        roots: impl IntoIterator<Item = Field>,
    ) -> Result<Vec<Field>, ProviderError> {
        let hash = self.client.chain_info()?.best_hash;
        let header = self
            .client
            .header(hash)?
            .ok_or(ProviderError::BestBlockNotFound)?;
        let state = self.client.state_by_block_hash(hash)?;
        let latest_root = state.storage(self.world_id, LATEST_ROOT_SLOT.into())?;
        let expiry = state
            .storage(self.world_id, ROOT_HISTORY_EXPIRY_SLOT.into())?
            .unwrap_or_default();
        let now = U256::from(header.timestamp());
        let mut valid = Vec::new();
        // One storage lookup per distinct requested root. Canonical state handles restarts and reorgs.
        for root in roots.into_iter().collect::<HashSet<_>>() {
            if Some(root) == latest_root {
                valid.push(root);
            } else if let Some(timestamp) = state.storage(self.world_id, root_history_key(root))?
                && !timestamp.is_zero()
                && now.checked_sub(timestamp).is_some_and(|age| age <= expiry)
            {
                valid.push(root);
            }
        }
        Ok(valid)
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{Block, Header};
    use alloy_primitives::address;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};

    use super::*;

    const WORLD_ID: Address = address!("5FbDB2315678afecb367f032d93F642f64180aa3");
    const EXPIRY: u64 = 7 * 24 * 60 * 60;

    #[test]
    fn canonical_root_history_survives_restart_and_rejects_removed_or_expired_roots()
    -> eyre::Result<()> {
        let client: MockEthProvider = MockEthProvider::default();
        let now = 1_000_000_000;
        let latest = Field::from(1u64);
        let recent = Field::from(2u64);
        let expired = Field::from(3u64);
        let future = Field::from(4u64);
        let block = Block {
            header: Header {
                number: 1,
                timestamp: now,
                ..Default::default()
            },
            ..Default::default()
        };
        client.add_block(block.header.hash_slow(), block);
        let base_storage = vec![
            (LATEST_ROOT_SLOT.into(), latest),
            (ROOT_HISTORY_EXPIRY_SLOT.into(), U256::from(EXPIRY)),
        ];
        let mut storage = base_storage.clone();
        storage.extend([
            (root_history_key(recent), U256::from(now - EXPIRY)),
            (root_history_key(expired), U256::from(now - EXPIRY - 1)),
            (root_history_key(future), U256::from(now + 1)),
        ]);
        client.add_account(
            WORLD_ID,
            ExtendedAccount::new(0, U256::ZERO).extend_storage(storage),
        );
        let running = WorldChainRootValidator::new(client.clone(), WORLD_ID);
        let restarted = WorldChainRootValidator::new(client.clone(), WORLD_ID);
        let roots = [latest, recent, recent, expired, future, U256::ZERO];
        let expected = HashSet::from([latest, recent]);
        for validator in [&running, &restarted] {
            assert_eq!(
                validator
                    .valid_roots(roots)?
                    .into_iter()
                    .collect::<HashSet<_>>(),
                expected
            );
        }
        client.add_account(
            WORLD_ID,
            ExtendedAccount::new(0, U256::ZERO).extend_storage(base_storage),
        );
        assert_eq!(running.valid_roots(roots)?, vec![latest]);
        Ok(())
    }
}
