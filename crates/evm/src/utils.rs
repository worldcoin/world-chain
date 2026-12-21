use alloy_eips::Encodable2718;
use evm2::{
    block::{
        BundleSource,
        bundle_state::{AccountInfoRevert, BundleState, RevertToSlot, Reverts},
    },
    evm::CacheDB,
};
use op_evm2::transaction::estimate_tx_compressed_size;
use reth_optimism_payload_builder::config::OpBuilderConfig;
use std::collections::{HashMap, hash_map::Entry};

/// Flattens a multi-transition [`Reverts`] into a single transition, merging per-account data.
///
/// Merge rules (iterate earliest -> latest):
/// - For each account, keep the **earliest** `previous_status`.
/// - For each account, keep the **earliest non-`DoNothing`** account-info revert.
/// - For each account+slot, keep the **earliest** `RevertToSlot`.
/// - For each account, OR `wipe_storage`.
pub fn flatten_reverts(reverts: &Reverts) -> Reverts {
    let mut per_account = HashMap::new();

    for (addr, acc_revert) in reverts.iter().flatten() {
        match per_account.entry(*addr) {
            Entry::Vacant(v) => {
                v.insert(acc_revert.clone());
            }
            Entry::Occupied(mut o) => {
                let entry = o.get_mut();

                // A slot first written after a wipe has no known value in the parent state.
                for (slot, revert_to) in &acc_revert.storage {
                    entry.storage.entry(*slot).or_insert(if entry.wipe_storage {
                        RevertToSlot::Destroyed
                    } else {
                        *revert_to
                    });
                }
                entry.wipe_storage |= acc_revert.wipe_storage;

                // Merge account-info revert: keep earliest non-DoNothing.
                if matches!(entry.account, AccountInfoRevert::DoNothing)
                    && !matches!(acc_revert.account, AccountInfoRevert::DoNothing)
                {
                    entry.account = acc_revert.account.clone();
                }

                // Keep earliest previous_status: do not overwrite.
            }
        }
    }

    // Transform the map into a vec
    let flattened = per_account.into_iter().collect();
    Reverts::new(vec![flattened])
}

/// Applies a previously committed Flashblock bundle as the fragment's starting state.
pub fn cache_prestate_from_bundle<DB>(db: DB, bundle: &BundleState) -> CacheDB<DB> {
    let mut db = CacheDB::new(db);
    db.commit_source(&BundleSource(bundle));
    db
}

/// Appends a newly executed flashblock bundle to the already committed bundle.
pub fn extend_flashblock_bundle(
    committed_bundle: &BundleState,
    next_bundle: BundleState,
) -> BundleState {
    let mut bundle = committed_bundle.clone();
    bundle.extend(next_bundle);
    bundle.reverts = flatten_reverts(&bundle.reverts);
    for (address, revert) in bundle.reverts.iter_mut().flatten() {
        if revert.wipe_storage
            && let Some(account) = bundle.state.get(address)
        {
            // A wiped parent slot with no final write is restored from the database.
            revert.storage.retain(|slot, value| {
                *value != RevertToSlot::Destroyed || account.storage.contains_key(slot)
            });
        }
    }
    bundle
}

/// Returns the local tx-selection gas limit for a payload build.
///
/// This applies the optional `--builder.gaslimit` cap without changing the protocol gas limit in
/// the block header.
pub fn effective_gas_limit(protocol_gas_limit: u64, builder_config: &OpBuilderConfig) -> u64 {
    builder_config
        .gas_limit_config
        .gas_limit()
        .map_or(protocol_gas_limit, |configured_gas_limit| {
            configured_gas_limit.min(protocol_gas_limit)
        })
}

/// Returns the Fjord estimated compressed transaction size in DA bytes.
pub fn estimated_da_size_bytes(tx: &impl Encodable2718) -> u64 {
    estimate_tx_compressed_size(tx.encoded_2718().as_ref()).saturating_div(1_000_000)
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, U256};
    use evm2::{
        block::{
            BlockState, TransactionChanges,
            bundle_state::{
                AccountInfoRevert, AccountRevert, AccountStatus, RevertToSlot, Reverts,
            },
        },
        evm::{
            AccountChangeRef, AccountInfo, DynDatabase, EmptyDB, StateChangeSink, StorageChange,
        },
    };
    use reth_trie_common::{HashedPostState, KeccakKeyHasher};

    use crate::utils::{
        cache_prestate_from_bundle, effective_gas_limit, extend_flashblock_bundle, flatten_reverts,
    };
    use reth_optimism_payload_builder::config::OpBuilderConfig;

    /// Fragment composition must preserve recreated storage and still honor a new destruction.
    #[test]
    fn recreated_account_across_flashblocks_matches_serial_state() {
        let address = Address::with_last_byte(1);
        let original = AccountInfo {
            balance: U256::from(1),
            ..Default::default()
        };
        let recreated = AccountInfo {
            nonce: 1,
            ..Default::default()
        };
        let mut destroyed = TransactionChanges::default();
        destroyed
            .account(AccountChangeRef {
                address,
                original: Some(&original),
                current: None,
                created: false,
                selfdestructed: true,
            })
            .unwrap();
        let mut created = TransactionChanges::default();
        created.storage_wipe(address).unwrap();
        created
            .storage(StorageChange {
                address,
                key: U256::ZERO,
                original: U256::ZERO,
                current: U256::from(1),
            })
            .unwrap();
        created
            .account(AccountChangeRef {
                address,
                original: None,
                current: Some(&recreated),
                created: true,
                selfdestructed: false,
            })
            .unwrap();
        let mut prefix = BlockState::new();
        prefix.commit(&destroyed);
        prefix.commit(&created);
        let committed = prefix.into_bundle();
        assert_eq!(
            committed.state[&address].status,
            AccountStatus::DestroyedChanged
        );

        let mut parent = evm2::evm::CacheDB::new(EmptyDB::default());
        parent.insert_account_storage(&address, &U256::from(2), &U256::from(99));
        let mut fragment_db = cache_prestate_from_bundle(parent, &committed);
        assert_eq!(
            fragment_db.get_storage(&address, &U256::from(2)).unwrap(),
            U256::ZERO
        );

        let mut sparse_write = TransactionChanges::default();
        sparse_write
            .account(AccountChangeRef {
                address,
                original: Some(&recreated),
                current: Some(&recreated),
                created: false,
                selfdestructed: false,
            })
            .unwrap();
        sparse_write
            .storage(StorageChange {
                address,
                key: U256::from(1),
                original: U256::ZERO,
                current: U256::from(7),
            })
            .unwrap();
        let mut balance_only = TransactionChanges::default();
        let paid = AccountInfo {
            balance: U256::from(2),
            ..recreated.clone()
        };
        balance_only
            .account(AccountChangeRef {
                address,
                original: Some(&recreated),
                current: Some(&paid),
                created: false,
                selfdestructed: false,
            })
            .unwrap();
        let mut destroyed_again = TransactionChanges::default();
        destroyed_again
            .account(AccountChangeRef {
                address,
                original: Some(&recreated),
                current: None,
                created: false,
                selfdestructed: true,
            })
            .unwrap();
        for (update, expected_slot) in [
            (sparse_write, U256::from(1)),
            (balance_only, U256::from(1)),
            (destroyed_again, U256::ZERO),
        ] {
            let mut fragment = BlockState::new();
            fragment.commit(&update);
            let composed = extend_flashblock_bundle(&committed, fragment.into_bundle());
            let mut serial = BlockState::new();
            serial.commit(&destroyed);
            serial.commit(&created);
            serial.commit(&update);
            let expected = serial.into_bundle();
            assert_eq!(composed.storage(&address, U256::ZERO), Some(expected_slot));
            assert_eq!(
                HashedPostState::from_bundle_state::<KeccakKeyHasher>(composed.state.iter()),
                HashedPostState::from_bundle_state::<KeccakKeyHasher>(expected.state.iter()),
            );
            assert_eq!(composed.reverts, expected.reverts);
        }
    }

    #[bon::builder]
    fn revert(
        #[builder(start_fn)] status: AccountStatus,
        account: Option<AccountInfoRevert>,
        #[builder(into, default)] slots: Vec<(U256, U256)>,
        #[builder(default)] wipe_storage: bool,
    ) -> AccountRevert {
        AccountRevert {
            account: account.unwrap_or(AccountInfoRevert::DoNothing),
            storage: slots
                .iter()
                .map(|(k, v)| (*k, RevertToSlot::Some(*v)))
                .collect(),
            previous_status: status,
            wipe_storage,
        }
    }

    #[test]
    fn test_flatten_reverts_different_storage_slots() {
        let addr = Address::with_last_byte(1);
        let slot_0 = U256::ZERO;
        let slot_1 = U256::from(1);

        // Frame 1: slot_0 reverts to 1
        let first = vec![(
            addr,
            revert(AccountStatus::Loaded)
                .slots([(slot_0, U256::from(1))])
                .call(),
        )];

        // Frame 2: slot_0 reverts to 2 (should be ignored), slot_1 reverts to 1 (new, kept)
        let second = vec![(
            addr,
            revert(AccountStatus::InMemoryChange)
                .slots([(slot_0, U256::from(2)), (slot_1, U256::from(1))])
                .call(),
        )];

        let reverts = Reverts::new(vec![first, second]);
        let flattened = flatten_reverts(&reverts);

        assert_eq!(flattened.len(), 1);
        let (actual_addr, actual_revert) = flattened[0][0].clone();

        assert_eq!(actual_addr, addr);
        // slot_0 keeps first frame's value (1), slot_1 added from second frame
        let expected = revert(AccountStatus::Loaded)
            .slots([(slot_0, U256::from(1)), (slot_1, U256::from(1))])
            .call();
        assert_eq!(actual_revert, expected);
    }

    #[test]
    fn test_flatten_reverts_different_account_info() {
        let addr = Address::with_last_byte(1);
        let prev_acc_info = AccountInfo::default();

        // Frame 1: DoNothing
        let first = vec![(addr, revert(AccountStatus::Loaded).call())];

        // Frame 2: RevertTo (first non-DoNothing, should be kept)
        let second = vec![(
            addr,
            revert(AccountStatus::Loaded)
                .account(AccountInfoRevert::RevertTo(prev_acc_info.clone()))
                .call(),
        )];

        // Frame 3: DeleteIt (should be ignored, already have non-DoNothing)
        let third = vec![(
            addr,
            revert(AccountStatus::Loaded)
                .account(AccountInfoRevert::DeleteIt)
                .call(),
        )];

        let reverts = Reverts::new(vec![first, second, third]);
        let flattened = flatten_reverts(&reverts);

        assert_eq!(flattened.len(), 1);
        let (actual_addr, actual_revert) = flattened[0][0].clone();

        assert_eq!(actual_addr, addr);
        // Should keep RevertTo from frame 2 (first non-DoNothing)
        let expected = revert(AccountStatus::Loaded)
            .account(AccountInfoRevert::RevertTo(prev_acc_info))
            .call();
        assert_eq!(actual_revert, expected);
    }

    #[test]
    fn test_flatten_reverts_wipe_storage() {
        let addr = Address::with_last_byte(1);
        let prev_acc_info = AccountInfo::default();

        // Frame 1: wipe_storage = false (default)
        let first = vec![(addr, revert(AccountStatus::Loaded).call())];

        // Frame 2: wipe_storage = true (should be kept - sticky)
        let second = vec![(
            addr,
            revert(AccountStatus::Loaded)
                .account(AccountInfoRevert::RevertTo(prev_acc_info.clone()))
                .wipe_storage(true)
                .call(),
        )];

        // Frame 3: wipe_storage = false (should be ignored, already true)
        let third = vec![(
            addr,
            revert(AccountStatus::Loaded)
                .account(AccountInfoRevert::DeleteIt)
                .call(),
        )];

        let reverts = Reverts::new(vec![first, second, third]);
        let flattened = flatten_reverts(&reverts);

        assert_eq!(flattened.len(), 1);
        let (actual_addr, actual_revert) = flattened[0][0].clone();

        assert_eq!(actual_addr, addr);
        // wipe_storage should remain true (sticky once set)
        let expected = revert(AccountStatus::Loaded)
            .account(AccountInfoRevert::RevertTo(prev_acc_info))
            .wipe_storage(true)
            .call();
        assert_eq!(actual_revert, expected);
    }

    #[test]
    fn test_effective_gas_limit_uses_protocol_gas_limit_without_override() {
        let config = OpBuilderConfig::default();

        assert_eq!(effective_gas_limit(28_000_000, &config), 28_000_000);
        assert_eq!(effective_gas_limit(30_000_000, &config), 30_000_000);
    }

    #[test]
    fn test_effective_gas_limit_clamps_to_cli_override() {
        let config = OpBuilderConfig::default();
        config.gas_limit_config.set_gas_limit(25_000_000);

        assert_eq!(effective_gas_limit(28_000_000, &config), 25_000_000);
        assert_eq!(effective_gas_limit(20_000_000, &config), 20_000_000);
    }
}
