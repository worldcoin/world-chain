//! World Chain transaction pool types
use super::{root::WorldChainRootValidator, tx::WorldChainPoolTransaction};
use crate::{
    bindings::IPBHEntryPoint,
    calldata::{decode_bundle, decode_payloads},
    error::WorldChainTransactionPoolError,
    tx::WorldChainPoolTransactionError,
};
use alloy_eips::BlockId;
use alloy_primitives::Address;
use alloy_sol_types::SolCall;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use reth_evm::ConfigureEvm;
use reth_optimism_forks::OpHardforks;
use reth_optimism_node::txpool::OpTransactionValidator;
use reth_primitives_traits::{BlockTy, SealedBlock, TxTy};
use reth_provider::{BlockReaderIdExt, ChainSpecProvider, StateProviderFactory};
use reth_transaction_pool::{
    TransactionOrigin, TransactionValidationOutcome, TransactionValidator,
    validate::ValidTransaction,
};
use revm_primitives::U256;
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU16, AtomicU64, Ordering},
    },
};
use tracing::info;
use world_chain_pbh::payload::{PBHPayload as PbhPayload, PBHValidationError};

/// The slot of the `pbh_gas_limit` in the PBHEntryPoint contract.
pub const PBH_GAS_LIMIT_SLOT: U256 = U256::from_limbs([53, 0, 0, 0]);

/// The slot of the `pbh_nonce_limit` in the PBHEntryPoint contract.
pub const PBH_NONCE_LIMIT_SLOT: U256 = U256::from_limbs([50, 0, 0, 0]);

/// The offset in bits of the `PBH_NONCE_LIMIT_SLOT` containing the u16 nonce limit.
pub const PBH_NONCE_LIMIT_OFFSET: u32 = 160;

/// Max u16
pub const MAX_U16: U256 = U256::from_limbs([0xFFFF, 0, 0, 0]);

// Bound proof work across all groups in one PBH transaction.
const MAX_PBH_BUNDLE_OPERATIONS: usize = 32;

/// Validator for World Chain transactions.
#[derive(Debug, Clone)]
pub struct WorldChainTransactionValidator<Client, Tx, Evm>
where
    Client: StateProviderFactory + BlockReaderIdExt,
{
    /// The inner transaction validator.
    inner: OpTransactionValidator<Client, Tx, Evm>,
    /// Validates World ID proofs contain a valid root in the WorldID account.
    root_validator: WorldChainRootValidator<Client>,
    /// The maximum number of PBH transactions a single World ID can execute in a given month.
    max_pbh_nonce: Arc<AtomicU16>,
    /// The maximum amount of gas a single PBH transaction can consume.
    max_pbh_gas_limit: Arc<AtomicU64>,
    /// The address of the entrypoint for all PBH transactions.
    pbh_entrypoint: Address,
    /// The address of the World ID PBH signature aggregator.
    pbh_signature_aggregator: Address,
    pbh_admission_enabled: bool,
}

impl<Client, Tx, Evm> WorldChainTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: OpHardforks>
        + StateProviderFactory
        + BlockReaderIdExt<Block = BlockTy<Evm::Primitives>>,
    Tx: WorldChainPoolTransaction<Consensus = TxTy<Evm::Primitives>>,
    Evm: ConfigureEvm,
{
    /// Create a new [`WorldChainTransactionValidator`].
    pub fn new(
        inner: OpTransactionValidator<Client, Tx, Evm>,
        root_validator: WorldChainRootValidator<Client>,
        pbh_entrypoint: Address,
        pbh_signature_aggregator: Address,
    ) -> Result<Self, WorldChainTransactionPoolError> {
        let state = inner.client().state_by_block_id(BlockId::latest())?;
        // The `num_pbh_txs` storage is in a packed slot at a 160 bit offset consuming 16 bits.
        let max_pbh_nonce: u16 = ((state
            .storage(pbh_entrypoint, PBH_NONCE_LIMIT_SLOT.into())?
            .unwrap_or_default()
            >> PBH_NONCE_LIMIT_OFFSET)
            & MAX_U16)
            .to();
        let max_pbh_gas_limit: u64 = state
            .storage(pbh_entrypoint, PBH_GAS_LIMIT_SLOT.into())?
            .unwrap_or_default()
            .to();

        if max_pbh_nonce == 0 && max_pbh_gas_limit == 0 {
            info!(
                %pbh_entrypoint,
                %pbh_signature_aggregator,
                "WorldChainTransactionValidator Initialized with PBH Disabled - Failed to fetch PBH nonce and gas limit from PBHEntryPoint. Defaulting to 0."
            )
        } else {
            info!(
                %max_pbh_gas_limit,
                %max_pbh_nonce,
                %pbh_entrypoint,
                %pbh_signature_aggregator,
                "WorldChainTransactionValidator Initialized with PBH Enabled"
            )
        }
        Ok(Self {
            inner,
            root_validator,
            max_pbh_nonce: Arc::new(AtomicU16::new(max_pbh_nonce)),
            max_pbh_gas_limit: Arc::new(AtomicU64::new(max_pbh_gas_limit)),
            pbh_entrypoint,
            pbh_signature_aggregator,
            pbh_admission_enabled: true,
        })
    }

    pub fn with_pbh_admission(mut self, enabled: bool) -> Self {
        self.pbh_admission_enabled = enabled;
        self
    }

    /// Get a reference to the inner transaction validator.
    pub fn inner(&self) -> &OpTransactionValidator<Client, Tx, Evm> {
        &self.inner
    }

    /// Validates a PBH bundle transaction
    ///
    /// If the transaction is valid marks it for priority inclusion
    pub async fn validate_pbh_bundle(
        &self,
        origin: TransactionOrigin,
        tx: Tx,
    ) -> TransactionValidationOutcome<Tx> {
        if !self.pbh_admission_enabled {
            return WorldChainPoolTransactionError::from(PBHValidationError::NoVerifiedBlockspace)
                .to_outcome(tx);
        }
        // Ensure that the tx is a valid OP transaction and return early if invalid
        let mut tx_outcome = self.inner.validate_one(origin, tx.clone()).await;
        if !tx_outcome.is_valid() {
            return tx_outcome;
        }

        // Decode the calldata and check that all UserOp specify the PBH signature aggregator
        let Ok(calldata) = decode_bundle(tx.input()) else {
            return WorldChainPoolTransactionError::from(PBHValidationError::InvalidCalldata)
                .to_outcome(tx);
        };

        // Reject empty aggregator arrays and groups - they bypass proof validation.
        if calldata._0.is_empty()
            || calldata
                ._0
                .iter()
                .any(|aggregated_ops| aggregated_ops.userOps.is_empty())
        {
            return WorldChainPoolTransactionError::from(PBHValidationError::MissingPbhPayload)
                .to_outcome(tx);
        }

        let operation_count: usize = calldata._0.iter().map(|group| group.userOps.len()).sum();
        if operation_count > MAX_PBH_BUNDLE_OPERATIONS {
            return WorldChainPoolTransactionError::from(
                PBHValidationError::BundleOperationLimitExceeded(MAX_PBH_BUNDLE_OPERATIONS),
            )
            .to_outcome(tx);
        }

        if !calldata
            ._0
            .iter()
            .all(|aggregator| aggregator.aggregator == self.pbh_signature_aggregator)
        {
            return WorldChainPoolTransactionError::from(
                PBHValidationError::InvalidSignatureAggregator,
            )
            .to_outcome(tx);
        }

        let mut operations = Vec::new();
        let mut seen_nullifier_hashes = HashSet::new();

        for aggregated_ops in calldata._0 {
            let buff = aggregated_ops.signature.as_ref();
            let pbh_payloads = match decode_payloads(buff) {
                Ok(pbh_payloads) => pbh_payloads,
                Err(_) => {
                    return WorldChainPoolTransactionError::from(
                        PBHValidationError::InvalidCalldata,
                    )
                    .to_outcome(tx);
                }
            };

            if pbh_payloads.len() != aggregated_ops.userOps.len() {
                return WorldChainPoolTransactionError::from(PBHValidationError::MissingPbhPayload)
                    .to_outcome(tx);
            }

            // Decode and reject duplicate nullifiers before performing expensive proof
            // verification. This prevents a bundle from amplifying one valid proof by repeating
            // the same (UserOp, payload) pair many times.
            let payload_ops = match pbh_payloads
                .into_iter()
                .zip(aggregated_ops.userOps)
                .map(|(payload, op)| {
                    let pbh_payload = PbhPayload::try_from(payload).map_err(|_| {
                        WorldChainPoolTransactionError::from(PBHValidationError::InvalidCalldata)
                    })?;
                    Ok((pbh_payload, op))
                })
                .collect::<Result<Vec<_>, WorldChainPoolTransactionError>>()
            {
                Ok(payload_ops) => payload_ops,
                Err(err) => return err.to_outcome(tx),
            };

            for (payload, _) in &payload_ops {
                if !seen_nullifier_hashes.insert(payload.nullifier_hash) {
                    return WorldChainPoolTransactionError::from(
                        PBHValidationError::DuplicateNullifierHash,
                    )
                    .to_outcome(tx);
                }
            }

            operations.extend(payload_ops);
        }

        let valid_roots = match self
            .root_validator
            .valid_roots(operations.iter().map(|(payload, _)| payload.root))
        {
            Ok(valid_roots) => valid_roots,
            Err(error) => return TransactionValidationOutcome::Error(*tx.hash(), Box::new(error)),
        };
        let aggregated_payloads = match operations
            .into_par_iter()
            .map(|(payload, op)| {
                let signal = crate::eip4337::hash_user_op(&op);
                payload.validate(
                    signal,
                    &valid_roots,
                    self.max_pbh_nonce.load(Ordering::Relaxed),
                )?;
                Ok::<_, WorldChainPoolTransactionError>(payload)
            })
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(payloads) => payloads,
            Err(error) => return error.to_outcome(tx),
        };

        if let TransactionValidationOutcome::Valid {
            transaction: ValidTransaction::Valid(tx),
            ..
        } = &mut tx_outcome
        {
            if !aggregated_payloads.is_empty() {
                tx.set_pbh_payloads(aggregated_payloads);
            } else {
                return WorldChainPoolTransactionError::from(PBHValidationError::MissingPbhPayload)
                    .to_outcome(tx.clone());
            }
        }

        tx_outcome
    }

    pub async fn validate_pbh(
        &self,
        origin: TransactionOrigin,
        tx: Tx,
    ) -> TransactionValidationOutcome<Tx> {
        if tx.gas_limit() > self.max_pbh_gas_limit.load(Ordering::Relaxed) {
            return WorldChainPoolTransactionError::from(PBHValidationError::PbhGasLimitExceeded)
                .to_outcome(tx);
        }

        let function_signature: [u8; 4] = tx
            .input()
            .get(..4)
            .and_then(|bytes| bytes.try_into().ok())
            .unwrap_or_default();

        match function_signature {
            IPBHEntryPoint::handleAggregatedOpsCall::SELECTOR => {
                self.validate_pbh_bundle(origin, tx).await
            }
            _ => self.inner.validate_one(origin, tx.clone()).await,
        }
    }
}

impl<Client, Tx, Evm> TransactionValidator for WorldChainTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: OpHardforks>
        + StateProviderFactory
        + BlockReaderIdExt<Block = BlockTy<Evm::Primitives>>,
    Tx: WorldChainPoolTransaction<Consensus = TxTy<Evm::Primitives>>,
    Evm: ConfigureEvm,
{
    type Transaction = Tx;

    type Block = BlockTy<Evm::Primitives>;

    async fn validate_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> TransactionValidationOutcome<Self::Transaction> {
        if self.pbh_entrypoint.is_zero() || transaction.to() != Some(self.pbh_entrypoint) {
            return self.inner.validate_one(origin, transaction.clone()).await;
        }

        self.validate_pbh(origin, transaction).await
    }

    fn on_new_head_block(&self, new_tip_block: &SealedBlock<Self::Block>) {
        // Try and fetch the max pbh nonce and gas limit from the state at the latest block
        if let Ok(state) = self.inner.client().state_by_block_id(BlockId::latest()) {
            if let Some(max_pbh_nonce) = state
                .storage(self.pbh_entrypoint, PBH_NONCE_LIMIT_SLOT.into())
                .ok()
                .flatten()
            {
                let max_pbh_nonce = (max_pbh_nonce >> PBH_NONCE_LIMIT_OFFSET) & MAX_U16;
                self.max_pbh_nonce
                    .store(max_pbh_nonce.to(), Ordering::Relaxed);
            }

            if let Some(max_pbh_gas_limit) = state
                .storage(self.pbh_entrypoint, PBH_GAS_LIMIT_SLOT.into())
                .ok()
                .flatten()
            {
                self.max_pbh_gas_limit
                    .store(max_pbh_gas_limit.to(), Ordering::Relaxed);
            }
        }
        self.inner.on_new_head_block(new_tip_block);
    }
}

#[cfg(test)]
pub mod tests {
    use alloy_consensus::{Block, BlockBody, Header};
    use alloy_primitives::{Address, address};
    use alloy_sol_types::SolCall;
    use reth_optimism_primitives::OpTransactionSigned;
    use reth_primitives_traits::SealedBlock;
    use reth_transaction_pool::{
        Pool, TransactionPool, TransactionValidator, blobstore::InMemoryBlobStore,
    };
    use world_chain_evm::WorldChainEvmConfig;
    use world_chain_pbh::{date_marker::DateMarker, external_nullifier::ExternalNullifier};
    use world_chain_test_utils::{
        PBH_DEV_ENTRYPOINT,
        utils::{TREE, account, eip1559, eth_tx, pbh_bundle, pbh_multicall, user_op},
    };

    /// Devnet World ID for testing
    const DEV_WORLD_ID: Address = address!("5FbDB2315678afecb367f032d93F642f64180aa3");

    use crate::{
        ordering::WorldChainOrdering, root::LATEST_ROOT_SLOT, tx::WorldChainPooledTransaction,
    };
    use world_chain_test_utils::mock::{ExtendedAccount, MockEthProvider};

    use super::WorldChainTransactionValidator;

    /// Test constants
    const PBH_DEV_SIGNATURE_AGGREGATOR: Address =
        address!("Cf7Ed3AccA5a467e9e704C703E8D87F634fB0Fc9");

    type TestValidator = WorldChainTransactionValidator<
        MockEthProvider,
        WorldChainPooledTransaction,
        WorldChainEvmConfig,
    >;

    /// Create a World Chain validator for testing
    fn world_chain_validator() -> TestValidator {
        use super::{MAX_U16, PBH_GAS_LIMIT_SLOT, PBH_NONCE_LIMIT_SLOT};
        use crate::root::WorldChainRootValidator;
        use reth_optimism_node::txpool::OpTransactionValidator;
        use reth_transaction_pool::{
            blobstore::InMemoryBlobStore, validate::EthTransactionValidatorBuilder,
        };
        use revm_primitives::U256;

        let client = MockEthProvider::default();
        let header = Header::default();
        let hash = header.hash_slow();
        client.add_block(
            hash,
            Block {
                header,
                body: Default::default(),
            },
        );
        let evm = WorldChainEvmConfig::optimism(client.chain_spec.clone());

        let validator = EthTransactionValidatorBuilder::new(client.clone(), evm)
            .no_shanghai()
            .no_cancun()
            .build(InMemoryBlobStore::default());
        let validator = OpTransactionValidator::new(validator).require_l1_data_gas_fee(false);
        let root_validator = WorldChainRootValidator::new(client, DEV_WORLD_ID);
        validator.client().add_account(
            PBH_DEV_ENTRYPOINT,
            ExtendedAccount::new(0, alloy_primitives::U256::ZERO).extend_storage(vec![
                (PBH_GAS_LIMIT_SLOT.into(), U256::from(15000000)),
                (
                    PBH_NONCE_LIMIT_SLOT.into(),
                    ((MAX_U16 - U256::from(1)) << U256::from(160)),
                ),
            ]),
        );
        WorldChainTransactionValidator::new(
            validator,
            root_validator,
            PBH_DEV_ENTRYPOINT,
            PBH_DEV_SIGNATURE_AGGREGATOR,
        )
        .expect("failed to create world chain validator")
    }

    async fn setup()
    -> Pool<TestValidator, WorldChainOrdering<WorldChainPooledTransaction>, InMemoryBlobStore> {
        setup_pool(world_chain_validator())
    }

    fn setup_pool(
        validator: TestValidator,
    ) -> Pool<TestValidator, WorldChainOrdering<WorldChainPooledTransaction>, InMemoryBlobStore>
    {
        // Fund 10 test accounts
        for acc in 0..10 {
            let account_address = account(acc);

            validator.inner().client().add_account(
                account_address,
                ExtendedAccount::new(0, alloy_primitives::U256::MAX),
            );
        }

        // Prep a merkle tree with first 5 accounts
        let root = TREE.root();

        // Insert a world id root into the OpWorldId Account
        validator.inner().client().add_account(
            DEV_WORLD_ID,
            ExtendedAccount::new(0, alloy_primitives::U256::ZERO)
                .extend_storage(vec![(LATEST_ROOT_SLOT.into(), root)]),
        );

        let header = Header {
            number: 1,
            gas_limit: 20000000,
            ..Default::default()
        };
        let body = BlockBody::<OpTransactionSigned>::default();
        let block = SealedBlock::seal_slow(Block { header, body });

        validator
            .inner()
            .client()
            .add_block(block.hash(), block.clone_block());
        validator.on_new_head_block(&block);

        let ordering = WorldChainOrdering::default();

        Pool::new(
            validator,
            ordering,
            InMemoryBlobStore::default(),
            Default::default(),
        )
    }

    #[tokio::test]
    async fn validate_noop_non_pbh() {
        const ACC: u32 = 0;

        let pool = setup().await;

        let account = account(ACC);
        let tx = eip1559().to(account).call();
        let tx = eth_tx(ACC, tx).await;

        pool.add_external_transaction(tx.into())
            .await
            .expect("Failed to add transaction");
    }

    #[tokio::test]
    async fn disabled_pbh_allows_zero_address_calls_and_contract_creation() {
        let mut validator = world_chain_validator();
        validator.pbh_entrypoint = Address::ZERO;
        let pool = setup_pool(validator);
        let call = eth_tx(0, eip1559().to(Address::ZERO).call()).await;
        pool.add_external_transaction(call.into())
            .await
            .expect("normal transaction to zero address");
        let create = eth_tx(
            0,
            eip1559()
                .nonce(1)
                .to(alloy_primitives::TxKind::Create)
                .call(),
        )
        .await;
        pool.add_external_transaction(create.into())
            .await
            .expect("contract creation transaction");
    }

    #[tokio::test]
    async fn validate_no_duplicates() {
        const ACC: u32 = 0;

        let pool = setup().await;

        let account = account(ACC);
        let tx = eip1559().to(account).call();
        let tx = eth_tx(ACC, tx).await;

        pool.add_external_transaction(tx.clone().into())
            .await
            .expect("Failed to add transaction");

        let res = pool.add_external_transaction(tx.into()).await;

        assert!(res.is_err());
    }

    #[tokio::test]
    async fn validate_pbh_bundle() {
        const BUNDLER_ACCOUNT: u32 = 9;
        const USER_ACCOUNT: u32 = 0;

        let pool = setup().await;

        let (user_op, proof) = user_op()
            .acc(USER_ACCOUNT)
            .external_nullifier(ExternalNullifier::with_date_marker(
                DateMarker::from(chrono::Utc::now()),
                0,
            ))
            .call();
        let bundle = pbh_bundle(vec![user_op], vec![proof.into()]);
        let calldata = bundle.abi_encode();

        let tx = eip1559().to(PBH_DEV_ENTRYPOINT).input(calldata).call();

        let tx = eth_tx(BUNDLER_ACCOUNT, tx).await;

        pool.add_external_transaction(tx.clone().into())
            .await
            .expect("Failed to add transaction");
    }

    #[tokio::test]
    async fn validate_pbh_bundle_with_multiple_non_empty_groups() {
        const BUNDLER_ACCOUNT: u32 = 9;

        let pool = setup().await;
        let external_nullifier =
            ExternalNullifier::with_date_marker(DateMarker::from(chrono::Utc::now()), 0);
        let (user_op_1, proof_1) = user_op()
            .acc(0)
            .external_nullifier(external_nullifier)
            .call();
        let (user_op_2, proof_2) = user_op()
            .acc(1)
            .external_nullifier(external_nullifier)
            .call();
        let mut bundle = pbh_bundle(vec![user_op_1], vec![proof_1.into()]);
        let second_group = pbh_bundle(vec![user_op_2], vec![proof_2.into()])
            ._0
            .pop()
            .unwrap();
        bundle._0.push(second_group);

        let tx = eip1559()
            .to(PBH_DEV_ENTRYPOINT)
            .input(bundle.abi_encode())
            .call();
        let tx = eth_tx(BUNDLER_ACCOUNT, tx).await;

        pool.add_external_transaction(tx.into())
            .await
            .expect("Failed to add multi-group PBH transaction");
    }

    #[tokio::test]
    async fn bounds_pbh_proof_work_across_groups_before_decoding_proofs() {
        use super::MAX_PBH_BUNDLE_OPERATIONS;

        let pool = setup().await;
        for (total, expected) in [
            (MAX_PBH_BUNDLE_OPERATIONS, "Missing PBH Payload"),
            (
                MAX_PBH_BUNDLE_OPERATIONS + 1,
                "PBH bundle exceeds the operation limit of 32",
            ),
        ] {
            let mut bundle = pbh_bundle(vec![Default::default(); 1], vec![]);
            bundle._0.push(
                pbh_bundle(vec![Default::default(); total - 1], vec![])
                    ._0
                    .remove(0),
            );
            let tx = eip1559()
                .to(PBH_DEV_ENTRYPOINT)
                .gas_limit(1_000_000)
                .input(bundle.abi_encode())
                .call();
            let tx = eth_tx(9, tx).await;
            let error = pool.add_external_transaction(tx.into()).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn reject_pbh_bundle_with_empty_group() {
        const BUNDLER_ACCOUNT: u32 = 9;

        let pool = setup().await;
        let bundle = pbh_bundle(vec![], vec![]);
        let tx = eip1559()
            .to(PBH_DEV_ENTRYPOINT)
            .input(bundle.abi_encode())
            .call();
        let tx = eth_tx(BUNDLER_ACCOUNT, tx).await;

        let err = pool
            .add_external_transaction(tx.into())
            .await
            .expect_err("Empty aggregator groups must be rejected");

        assert!(err.to_string().contains("Missing PBH Payload"));
    }

    #[tokio::test]
    async fn reject_duplicate_nullifier_before_proof_validation() {
        const BUNDLER_ACCOUNT: u32 = 9;
        const USER_ACCOUNT: u32 = 0;

        let pool = setup().await;

        let (user_op, mut proof) = user_op()
            .acc(USER_ACCOUNT)
            .external_nullifier(ExternalNullifier::with_date_marker(
                DateMarker::from(chrono::Utc::now()),
                0,
            ))
            .call();

        // Make the proof invalid so this test also verifies that duplicate detection happens before
        // cryptographic proof validation.
        proof.proof = Default::default();

        let bundle = pbh_bundle(
            vec![user_op.clone(), user_op],
            vec![proof.clone().into(), proof.into()],
        );
        let calldata = bundle.abi_encode();

        let tx = eip1559().to(PBH_DEV_ENTRYPOINT).input(calldata).call();

        let tx = eth_tx(BUNDLER_ACCOUNT, tx).await;

        let res = pool
            .add_external_transaction(tx.clone().into())
            .await
            .expect_err("Failed to add transaction");

        assert!(res.to_string().contains("Duplicate nullifier hash"),);
    }

    #[tokio::test]
    async fn validate_bundle_no_pbh() {
        const USER_ACCOUNT: u32 = 0;

        let pool = setup().await;

        // NOTE: We're ignoring the proof here
        let (user_op, _proof) = user_op()
            .acc(USER_ACCOUNT)
            .external_nullifier(ExternalNullifier::with_date_marker(
                DateMarker::from(chrono::Utc::now()),
                0,
            ))
            .call();

        let bundle = pbh_bundle(vec![user_op], vec![]);

        let calldata = bundle.abi_encode();

        let tx = eip1559().to(Address::random()).input(calldata).call();

        let tx = eth_tx(USER_ACCOUNT, tx).await;

        pool.add_external_transaction(tx.clone().into())
            .await
            .expect(
                "Validation should succeed - PBH data is invalid, but this is not a PBH bundle",
            );
    }

    #[tokio::test]
    async fn validate_pbh_bundle_missing_proof_for_user_op() {
        const BUNDLER_ACCOUNT: u32 = 9;
        const USER_ACCOUNT: u32 = 0;

        let pool = setup().await;

        // NOTE: We're ignoring the proof here
        let (user_op, _proof) = user_op()
            .acc(USER_ACCOUNT)
            .external_nullifier(ExternalNullifier::with_date_marker(
                DateMarker::from(chrono::Utc::now()),
                0,
            ))
            .call();

        let bundle = pbh_bundle(vec![user_op], vec![]);

        let calldata = bundle.abi_encode();

        let tx = eip1559().to(PBH_DEV_ENTRYPOINT).input(calldata).call();

        let tx = eth_tx(BUNDLER_ACCOUNT, tx).await;

        let err = pool
            .add_external_transaction(tx.clone().into())
            .await
            .expect_err("Validation should fail because of missing proof");

        assert!(err.to_string().contains("Missing PBH Payload"),);
    }

    #[tokio::test]
    async fn validate_pbh_multicall() {
        const USER_ACCOUNT: u32 = 1;

        let pool = setup().await;

        let calldata = pbh_multicall()
            .acc(USER_ACCOUNT)
            .external_nullifier(ExternalNullifier::with_date_marker(
                DateMarker::from(chrono::Utc::now()),
                0,
            ))
            .call();
        let calldata = calldata.abi_encode();

        let tx = eip1559().to(PBH_DEV_ENTRYPOINT).input(calldata).call();

        let tx = eth_tx(USER_ACCOUNT, tx).await;

        pool.add_external_transaction(tx.clone().into())
            .await
            .expect("Failed to add PBH multicall transaction");
    }

    #[tokio::test]
    async fn validate_date_marker_outdated() {
        const BUNDLER_ACCOUNT: u32 = 9;
        const USER_ACCOUNT: u32 = 0;

        let pool = setup().await;

        let now = chrono::Utc::now();
        let month_in_the_past = now - chrono::Months::new(1);

        // NOTE: We're ignoring the proof here
        let (user_op, proof) = user_op()
            .acc(USER_ACCOUNT)
            .external_nullifier(ExternalNullifier::with_date_marker(
                DateMarker::from(month_in_the_past),
                0,
            ))
            .call();

        let bundle = pbh_bundle(vec![user_op], vec![proof.into()]);

        let calldata = bundle.abi_encode();

        let tx = eip1559().to(PBH_DEV_ENTRYPOINT).input(calldata).call();

        let tx = eth_tx(BUNDLER_ACCOUNT, tx).await;

        let err = pool
            .add_external_transaction(tx.clone().into())
            .await
            .expect_err("Validation should fail because of missing proof");
        assert!(
            err.to_string()
                .contains("Invalid external nullifier period"),
        );
    }

    #[tokio::test]
    async fn validate_date_marker_in_the_future() {
        const BUNDLER_ACCOUNT: u32 = 9;
        const USER_ACCOUNT: u32 = 0;

        let pool = setup().await;

        let now = chrono::Utc::now();
        let month_in_the_future = now + chrono::Months::new(1);

        // NOTE: We're ignoring the proof here
        let (user_op, proof) = user_op()
            .acc(USER_ACCOUNT)
            .external_nullifier(ExternalNullifier::with_date_marker(
                DateMarker::from(month_in_the_future),
                0,
            ))
            .call();

        let bundle = pbh_bundle(vec![user_op], vec![proof.into()]);

        let calldata = bundle.abi_encode();

        let tx = eip1559().to(PBH_DEV_ENTRYPOINT).input(calldata).call();

        let tx = eth_tx(BUNDLER_ACCOUNT, tx).await;

        let err = pool
            .add_external_transaction(tx.clone().into())
            .await
            .expect_err("Validation should fail because of missing proof");

        assert!(
            err.to_string()
                .contains("Invalid external nullifier period"),
        );
    }

    #[tokio::test]
    async fn invalid_external_nullifier_nonce() {
        const BUNDLER_ACCOUNT: u32 = 9;
        const USER_ACCOUNT: u32 = 0;

        let pool = setup().await;

        let (user_op, proof) = user_op()
            .acc(USER_ACCOUNT)
            .external_nullifier(ExternalNullifier::with_date_marker(
                DateMarker::from(chrono::Utc::now()),
                u16::MAX,
            ))
            .call();

        let bundle = pbh_bundle(vec![user_op], vec![proof.into()]);

        let calldata = bundle.abi_encode();

        let tx = eip1559().to(PBH_DEV_ENTRYPOINT).input(calldata).call();

        let tx = eth_tx(BUNDLER_ACCOUNT, tx).await;

        let err = pool
            .add_external_transaction(tx.clone().into())
            .await
            .expect_err("Validation should fail because of missing proof");

        assert!(err.to_string().contains("Invalid external nullifier nonce"),);
    }
}
