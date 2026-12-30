use alloy_primitives::U256;
use crossbeam_channel::bounded;
use evm2::evm::Db;
use reth_evm::{
    BlockExecutionError, BlockExecutorFactory, BlockValidationError, BundleState, CommitChanges,
    database::StateProviderDatabase,
    execute::{BlockBuilder, BlockBuilderOutcome},
};
use reth_optimism_evm::OpBlockExecutorFactory;
use reth_optimism_primitives::OpPrimitives;
use reth_provider::StateProvider;
use world_chain_builder::payload_builder_metrics::PayloadBuildAttemptMetrics;
use world_chain_evm::{
    BlockBuilderExt, execution::basic::FlashblocksBlockBuilder, utils::cache_prestate_from_bundle,
};
use world_chain_primitives::access_list::{FlashblockAccessListData, access_list_hash};
use world_chain_test_utils::builder::{
    ALICE, BLOCK_EXECUTION_CTX, BOB, CHAIN_SPEC, EVM_ENV, SEALED_HEADER, TestStateProvider, TxOp,
    committed_state, create_test_state_provider, execute_serial_with_provider,
};

type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn finish_next_flashblock(
    state_provider: &TestStateProvider,
    previous: (BlockBuilderOutcome<OpPrimitives>, BundleState),
    attempt: impl FnOnce(&mut FlashblocksBlockBuilder<'_>) -> TestResult<()>,
) -> TestResult<(BlockBuilderOutcome<OpPrimitives>, FlashblockAccessListData)> {
    let (previous_outcome, bundle) = previous;
    let committed = committed_state(&previous_outcome, &bundle);
    let db = Db::new(StateProviderDatabase::new(
        state_provider.into_evm_state_provider(),
    ));
    let db = cache_prestate_from_bundle(db, &bundle);
    let factory = OpBlockExecutorFactory::new(CHAIN_SPEC.clone());
    let evm = factory.evm_with_env(db, *EVM_ENV);
    let executor = factory.create_executor(evm, BLOCK_EXECUTION_CTX.clone());
    let (access_list_tx, access_list_rx) = bounded(1);
    let mut builder = FlashblocksBlockBuilder::new(
        *EVM_ENV,
        BLOCK_EXECUTION_CTX.clone(),
        &SEALED_HEADER,
        executor,
        CHAIN_SPEC.clone(),
        committed,
        Some(access_list_tx),
    )?;

    attempt(&mut builder)?;

    let (outcome, _) =
        builder.finish_with_bundle(state_provider, PayloadBuildAttemptMetrics::default())?;
    let access_list = access_list_rx.recv()?;
    let built_bal = outcome.block_access_list.as_ref().expect("built BAL");
    let decoded_bal = alloy_eip7928::bal::DecodedBal::from_rlp_bytes(built_bal.as_raw().clone())?;
    assert_eq!(
        decoded_bal.as_bal().as_slice(),
        access_list.changes.as_slice()
    );
    assert_eq!(decoded_bal.hash(), built_bal.hash());
    assert_eq!(
        built_bal.hash(),
        alloy_eip7928::compute_block_access_list_hash(&access_list.changes),
        "the prepared upstream BAL must commit to the emitted Flashblock changes"
    );
    let access_list_hash = access_list_hash(&access_list);

    Ok((
        outcome,
        FlashblockAccessListData {
            access_list,
            access_list_hash,
        },
    ))
}

#[test]
fn rejected_transaction_does_not_pollute_flashblock_access_list() -> TestResult<()> {
    let state_provider = create_test_state_provider();
    let transaction = TxOp::Transfer {
        from: ALICE.clone(),
        to: BOB.address(),
        value: U256::from(1),
    }
    .to_signed_tx(0);

    let (previous_outcome, _, previous_bundle) = execute_serial_with_provider(
        state_provider.as_ref(),
        None,
        std::slice::from_ref(&transaction),
    )?;
    let previous = (previous_outcome, previous_bundle);

    let (clean_outcome, clean_bal) =
        finish_next_flashblock(state_provider.as_ref(), previous.clone(), |_| Ok(()))?;
    let (rejected_outcome, rejected_bal) =
        finish_next_flashblock(state_provider.as_ref(), previous.clone(), |builder| {
            let error = builder
                .execute_transaction_with_result_closure(transaction, |_| {})
                .expect_err("the duplicate nonce transaction should be rejected");
            assert!(matches!(
                &error,
                BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                    error,
                    ..
                }) if error.is_nonce_too_low()
            ));
            Ok(())
        })?;
    let (discarded_outcome, discarded_bal) =
        finish_next_flashblock(state_provider.as_ref(), previous, |builder| {
            let transaction = TxOp::Transfer {
                from: ALICE.clone(),
                to: BOB.address(),
                value: U256::from(1),
            }
            .to_signed_tx(1);
            assert!(
                builder
                    .execute_transaction_with_commit_condition(transaction, |_, _| {
                        CommitChanges::No
                    })?
                    .is_none()
            );
            Ok(())
        })?;

    assert_eq!(
        rejected_outcome.block.hash(),
        clean_outcome.block.hash(),
        "rejecting a candidate must not change the finished block"
    );
    assert_eq!(
        rejected_bal, clean_bal,
        "rejecting a candidate must not change the emitted access list"
    );
    assert_eq!(discarded_outcome.block.hash(), clean_outcome.block.hash());
    assert_eq!(discarded_bal, clean_bal);

    Ok(())
}
