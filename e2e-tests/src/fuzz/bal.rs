//! Compare complete serial execution with parallel validation of different Flashblock partitions.

use std::{env, sync::Arc};

use alloy_consensus::BlockHeader;
use alloy_primitives::{Address, B256, U256};
use alloy_rpc_types_engine::PayloadId;
use proptest::{
    prelude::*,
    test_runner::{RngSeed, TestCaseError, TestCaseResult},
};
use reth_optimism_node::OpBuiltPayload;
use world_chain_evm::execution::bal::{BalExecutorError, BalValidationError, CommittedState};
use world_chain_primitives::primitives::ExecutionPayloadFlashblockDeltaV1;
use world_chain_test_utils::builder::{
    ALICE, BLOCK_EXECUTION_CTX, BOB, CHAIN_SPEC, ChaosTarget, EVM_ENV, SEALED_HEADER,
    TestStateProvider, TxOp, build_chained_payloads_with_gas_limits, create_test_state_provider,
    execute_serial_with_provider,
};
use world_chain_validator::{
    execution_strategy::{ExecutionStrategy, FlashblocksBalExecutionStrategy, ValidationCtx},
    flashblock_validation_metrics::FlashblockValidationAttemptMetrics,
    state_root_strategy::AsyncStateRootStrategy,
};

use super::fixtures::transaction_sequence;

fn execute(
    provider: Arc<TestStateProvider>,
    diff: ExecutionPayloadFlashblockDeltaV1,
    previous: Option<&OpBuiltPayload>,
) -> Result<OpBuiltPayload, BalExecutorError> {
    FlashblocksBalExecutionStrategy.execute(
        ValidationCtx {
            parent: &SEALED_HEADER,
            attempt_metrics: &mut FlashblockValidationAttemptMetrics::default(),
            chain_spec: CHAIN_SPEC.clone(),
            evm_env: *EVM_ENV,
            execution_context: BLOCK_EXECUTION_CTX.clone(),
            state_root_strategy: AsyncStateRootStrategy,
        },
        provider,
        diff,
        CommittedState::try_from(previous)?,
        PayloadId::default(),
    )
}

fn compare_partitions(sequence: Vec<(TxOp, u64, u64)>, partitions: &[usize]) -> TestCaseResult {
    let provider = create_test_state_provider();
    let transactions = sequence
        .iter()
        .map(|(op, nonce, gas_limit)| op.to_signed_tx_with_gas_limit(*nonce, *gas_limit))
        .collect::<Vec<_>>();
    let (serial, _, _) = execute_serial_with_provider(provider.as_ref(), None, &transactions)
        .map_err(|error| TestCaseError::fail(format!("serial reference: {error}")))?;

    for &partition in partitions {
        let frames = build_chained_payloads_with_gas_limits(sequence.clone(), partition, true)
            .map_err(|error| {
                TestCaseError::fail(format!("build {partition} partitions: {error}"))
            })?;
        if partition > 1 {
            prop_assert!(frames.len() > 1, "the continuation path must run");
        }
        let mut executed = None;
        for (index, (delta, _)) in frames.into_iter().enumerate() {
            executed = Some(execute(provider.clone(), delta, executed.as_ref()).map_err(
                |error| {
                    TestCaseError::fail(format!(
                        "parallel partition {partition}, frame {index}: {error}"
                    ))
                },
            )?);
        }
        let result = executed.ok_or_else(|| TestCaseError::fail("no frames executed"))?;
        let block = result.block();
        let state = CommittedState::try_from(Some(&result))
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
        prop_assert_eq!(block.state_root(), serial.block.state_root());
        prop_assert_eq!(block.receipts_root(), serial.block.receipts_root());
        prop_assert_eq!(block.gas_used(), serial.block.gas_used());
        prop_assert_eq!(block.blob_gas_used(), serial.block.blob_gas_used());
        prop_assert_eq!(block.hash(), serial.block.hash());
        prop_assert!(
            state
                .receipts_iter()
                .eq(serial.execution_result.receipts.iter())
        );
    }
    Ok(())
}

fn cases() -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if env::var_os("PROPTEST_CASES").is_none() {
        config.cases = 32;
    }
    if env::var_os("PROPTEST_RNG_SEED").is_none() {
        config.rng_seed = RngSeed::Fixed(0x5eed);
    }
    config
}

proptest! {
    #![proptest_config(cases())]

    #[test]
    fn parallel_validation_matches_serial_execution(
        sequence in transaction_sequence(40),
        partitions in 2usize..=8,
    ) {
        compare_partitions(sequence, &[1, partitions])?;
    }
}

fn storage_sequence() -> Vec<(TxOp, u64, u64)> {
    [
        (
            TxOp::Fib {
                from: ALICE.clone(),
                n: 5,
                target: ChaosTarget::Proxy,
            },
            0,
        ),
        (
            TxOp::Transfer {
                from: BOB.clone(),
                to: Address::from([0x42; 20]),
                value: U256::from(100),
            },
            0,
        ),
        (
            TxOp::Fib {
                from: ALICE.clone(),
                n: 7,
                target: ChaosTarget::Direct,
            },
            1,
        ),
        (
            TxOp::Transfer {
                from: ALICE.clone(),
                to: Address::from([0x42; 20]),
                value: U256::from(100),
            },
            2,
        ),
    ]
    .into_iter()
    .map(|(op, nonce)| {
        let gas_limit = op.gas_limit();
        (op, nonce, gas_limit)
    })
    .collect()
}

#[test]
fn same_sender_and_storage_reads_across_partition_boundaries() -> TestCaseResult {
    compare_partitions(storage_sequence(), &[1, 2, 4])
}

#[test]
fn densely_partitioned_transfers_keep_their_order() -> TestCaseResult {
    let sequence = (0..120)
        .map(|nonce| {
            let op = TxOp::Transfer {
                from: ALICE.clone(),
                to: Address::from([0x42; 20]),
                value: U256::from(nonce + 1),
            };
            let gas_limit = op.gas_limit();
            (op, nonce, gas_limit)
        })
        .collect();
    compare_partitions(sequence, &[1, 20])
}

#[test]
fn bad_continuation_does_not_change_the_result_of_a_valid_retry() -> eyre::Result<()> {
    let mut frames = build_chained_payloads_with_gas_limits(storage_sequence(), 2, true)
        .map_err(|error| eyre::eyre::eyre!(error))?
        .into_iter();
    let (initial, _) = frames.next().expect("initial Flashblock");
    let (next, _) = frames.next().expect("continuation Flashblock");
    let provider = create_test_state_provider();
    let first = execute(provider.clone(), initial, None)?;
    let mut invalid = next.clone();
    invalid.receipts_root = B256::ZERO;
    let error = execute(provider.clone(), invalid, Some(&first)).expect_err("wrong receipts root");
    assert!(matches!(
        error,
        BalExecutorError::BalValidationError(error)
            if matches!(*error, BalValidationError::ReceiptsRootMismatch { .. })
    ));

    let retry = execute(provider, next.clone(), Some(&first))?;
    assert_eq!(retry.block().hash(), next.block_hash);
    assert_eq!(retry.block().state_root(), next.state_root);
    Ok(())
}
