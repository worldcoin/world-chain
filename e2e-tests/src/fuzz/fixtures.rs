use std::collections::HashMap;

use alloy_primitives::{Address, U256};
use alloy_signer_local::PrivateKeySigner;
use proptest::prelude::*;
use world_chain_test_utils::builder::{ALICE, BOB, CHARLIE, ChaosTarget, TxOp};

fn sender() -> impl Strategy<Value = PrivateKeySigner> {
    prop_oneof![
        Just(ALICE.clone()),
        Just(BOB.clone()),
        Just(CHARLIE.clone())
    ]
}

fn operation() -> impl Strategy<Value = TxOp> {
    prop_oneof![
        3 => (sender(), any::<[u8; 20]>()).prop_map(|(from, to)| TxOp::Transfer {
            from,
            to: Address::from(to),
            value: U256::from(1_000_000_000u64),
        }),
        2 => (sender(), 2u64..15, prop_oneof![Just(ChaosTarget::Direct), Just(ChaosTarget::Proxy)])
            .prop_map(|(from, n, target)| TxOp::Fib { from, n, target }),
        1 => sender().prop_map(|from| TxOp::DeployNewImplementation { from }),
    ]
}

/// Derive the addresses, gas headroom and transaction order from the saved test seed.
pub fn transaction_sequence(max_ops: usize) -> impl Strategy<Value = Vec<(TxOp, u64, u64)>> {
    prop::collection::vec((operation(), 0u64..1_000_000), 2..=max_ops).prop_map(|ops| {
        let mut next_nonce = HashMap::new();
        ops.into_iter()
            .map(|(op, extra_gas)| {
                let nonce = next_nonce.entry(op.sender().address()).or_insert(0);
                let gas_limit = op.gas_limit() + extra_gas;
                let tx = (op, *nonce, gas_limit);
                *nonce += 1;
                tx
            })
            .collect()
    })
}
