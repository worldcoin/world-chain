use crate::{
    DEV_WORLD_ID, PBH_DEV_ENTRYPOINT, PBH_DEV_SIGNATURE_AGGREGATOR,
    utils::{pbh_bundle, pbh_multicall, pbh_test_signer, signer, user_op},
};
use alloy_consensus::Header;
use alloy_eips::{
    BlockHashOrNumber, BlockId, BlockNumHash, BlockNumberOrTag, eip2718::Encodable2718,
};
use alloy_primitives::{
    Address, B256, BlockHash, BlockNumber, Bytes, StorageKey, StorageValue, TxHash, TxNumber, U256,
};
use alloy_rpc_types::{TransactionInput, TransactionRequest};
use alloy_sol_types::SolCall;
use chrono::Datelike;
use futures::future::join_all;
use op_alloy_consensus::OpReceipt;
use rand::Rng as _;
use reth_chain_state::{
    CanonStateNotifications, CanonStateSubscriptions, EthPrimitives, ForkChoiceNotifications,
    ForkChoiceSubscriptions,
};
use reth_chainspec::{ChainInfo, MAINNET};
use reth_db::models::{AccountBeforeTx, StoredBlockBodyIndices};
use reth_e2e_test_utils::transaction::TransactionTestContext;
use reth_network_peers::PeerId;
use reth_optimism_payload_builder::config::OpBuilderConfig;
use reth_optimism_primitives::{OpBlock, OpTransactionSigned};
use reth_primitives_traits::{
    Account, Bytecode, RecoveredBlock, SealedBlock, SealedHeader, TransactionMeta,
};
use reth_provider::{
    AccountReader, BlockBodyIndicesProvider, BlockHashReader, BlockIdReader, BlockNumReader,
    BlockReader, BlockReaderIdExt, BlockSource, BytecodeReader, ChainSpecProvider, ChangeSetReader,
    HashedPostStateProvider, HeaderProvider, NodePrimitivesProvider, ProviderError, ProviderResult,
    PruneCheckpointReader, ReceiptProvider, ReceiptProviderIdExt, StateProofProvider,
    StateProvider, StateProviderBox, StateProviderFactory, StateRootProvider,
    StaticFileProviderFactory, StorageRootProvider, TransactionVariant, TransactionsProvider,
    providers::StaticFileProvider,
};
use reth_prune_types::{PruneCheckpoint, PruneSegment};
use reth_transaction_pool::{
    TransactionOrigin, TransactionValidationOutcome, TransactionValidator,
    validate::ValidTransaction,
};
use reth_trie::{
    AccountProof, HashedPostState, HashedStorage, MultiProof, MultiProofTargets, StorageMultiProof,
    StorageProof, TrieInput, updates::TrieUpdates,
};
use reth_trie_common::{DecodedMultiProofV2, ExecutionWitnessMode, MultiProofTargetsV2};
use revm_primitives::TxKind;
use std::{
    fmt::Debug,
    ops::{RangeBounds, RangeInclusive},
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::{broadcast, watch};
use world_chain_chainspec::WorldChainSpec;
use world_chain_cli::{
    BuilderArgs, FlashblocksPayloadBuilderConfig, PbhArgs, WorldChainArgs, WorldChainNodeConfig,
    cli::{builder::FlashblocksArgs, p2p::FanoutArgs},
};
use world_chain_evm::WorldChainEvmConfig;
use world_chain_pbh::external_nullifier::ExternalNullifier;
use world_chain_pool::{
    tx::{WorldChainPoolTransaction, WorldChainPooledTransaction},
    validator::WorldChainTransactionValidator,
};
use world_chain_primitives::ed25519_dalek::SigningKey;

pub fn test_config() -> WorldChainNodeConfig {
    test_config_with_peers_and_gossip(None, false, true, true)
}

/// Creates a test config with optional transaction propagation peers and gossip control
pub fn test_config_with_peers_and_gossip(
    tx_peers: Option<Vec<PeerId>>,
    disable_txpool_gossip: bool,
    flashblocks_enabled: bool,
    access_list: bool,
) -> WorldChainNodeConfig {
    use reth_optimism_node::args::RollupArgs;

    let builder = BuilderArgs {
        signer_config: None,
        enabled: true,
        private_key: Some(pbh_test_signer()),
        block_uncompressed_size_limit: None,
    };

    let pbh = PbhArgs {
        verified_blockspace_capacity: 70,
        entrypoint: PBH_DEV_ENTRYPOINT,
        signature_aggregator: PBH_DEV_SIGNATURE_AGGREGATOR,
        world_id: DEV_WORLD_ID,
    };

    let flashblocks = if flashblocks_enabled {
        Some(FlashblocksArgs {
            signer_config: None,
            authorizer_signer_config: None,
            enabled: true,
            override_authorizer_sk: None,
            authorizer_vk: SigningKey::from(&[0; 32]).verifying_key().into(),
            builder_sk: Some(SigningKey::from_bytes(&rand::rng().random::<[u8; 32]>())),
            force_publish: false,
            recommit_interval: 200,
            flashblocks_interval: 200,
            access_list,
            store: false,
            store_path: None,
            sentry_peers: Vec::new(),
            max_sentry_connections: world_chain_cli::cli::builder::DEFAULT_MAX_SENTRY_CONNECTIONS,
            fanout: FanoutArgs::default(),
        })
    } else {
        None
    };

    let rollup = RollupArgs {
        disable_txpool_gossip,
        ..Default::default()
    };

    WorldChainNodeConfig {
        pbh_wallet: builder.wallet().expect("test wallet"),
        publication_signer: None,
        grant_signer: None,
        args: WorldChainArgs {
            rollup,
            builder,
            pbh,
            flashblocks,
            witness: Default::default(),
            tx_peers,
            disable_bootnodes: true,
            simulate_enabled: false,
            preconfirmed_logs: false,
            flashblock_evidence: false,
            flashblock_receipt_proofs: false,
            unsafe_block_evidence_url: None,
        },
        builder_config: FlashblocksPayloadBuilderConfig {
            inner: OpBuilderConfig::default(),
            bal_enabled: access_list,
        },
        flashblocks_store: None,
    }
}

pub const DEV_CHAIN_ID: u64 = 2151908;

pub async fn raw_pbh_bundle_bytes(
    acc: u32,
    pbh_nonce: u16,
    tx_nonce: u64,
    user_op_nonce: U256,
    chain_id: u64,
) -> Bytes {
    let dt = chrono::Utc::now();
    let dt = dt.naive_local();
    let month = dt.month() as u8;
    let year = dt.year() as u16;

    let ext_nullifier = ExternalNullifier::v1(month, year, pbh_nonce);
    let (uo, proof) = user_op()
        .acc(acc)
        .nonce(user_op_nonce)
        .external_nullifier(ext_nullifier)
        .call();

    let data = pbh_bundle(vec![uo], vec![proof.into()]);
    let encoded = data.abi_encode();
    let tx = tx(
        chain_id,
        Some(Bytes::from(encoded)),
        tx_nonce,
        PBH_DEV_ENTRYPOINT,
        210_000,
    );
    let envelope = TransactionTestContext::sign_tx(signer(acc), tx).await;
    let raw_tx = envelope.encoded_2718();
    raw_tx.into()
}

pub async fn raw_pbh_multicall_bytes(
    acc: u32,
    pbh_nonce: u16,
    tx_nonce: u64,
    chain_id: u64,
) -> Bytes {
    let dt = chrono::Utc::now();
    let dt = dt.naive_local();
    let month = dt.month() as u8;
    let year = dt.year() as u16;

    let ext_nullifier = ExternalNullifier::v1(month, year, pbh_nonce);

    let data = pbh_multicall()
        .acc(acc)
        .external_nullifier(ext_nullifier)
        .call();
    let encoded = data.abi_encode();
    let tx = tx(
        chain_id,
        Some(Bytes::from(encoded)),
        tx_nonce,
        PBH_DEV_ENTRYPOINT,
        210_000,
    );
    let envelope = TransactionTestContext::sign_tx(signer(acc), tx).await;
    let raw_tx = envelope.encoded_2718();
    raw_tx.into()
}

pub fn tx(
    chain_id: u64,
    data: Option<Bytes>,
    nonce: u64,
    to: Address,
    gas: u64,
) -> TransactionRequest {
    TransactionRequest {
        nonce: Some(nonce),
        value: Some(U256::from(100)),
        to: Some(TxKind::Call(to)),
        gas: Some(gas),
        max_fee_per_gas: Some(20e10 as u128),
        max_priority_fee_per_gas: Some(20e10 as u128),
        chain_id: Some(chain_id),
        input: TransactionInput { input: None, data },
        ..Default::default()
    }
}

/// Supports various api interfaces for testing purposes.
#[derive(Debug, Clone, Default, Copy)]
#[non_exhaustive]
pub struct WorldChainNoopProvider;

impl ChainSpecProvider for WorldChainNoopProvider {
    type ChainSpec = WorldChainSpec;

    fn chain_spec(&self) -> Arc<WorldChainSpec> {
        let inner = MAINNET.clone().as_ref().to_owned();
        Arc::new(WorldChainSpec::from(inner))
    }
}

/// Noop implementation for testing purposes
impl BlockHashReader for WorldChainNoopProvider {
    fn block_hash(&self, _number: u64) -> ProviderResult<Option<B256>> {
        Ok(None)
    }

    fn canonical_hashes_range(
        &self,
        _start: BlockNumber,
        _end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        Ok(vec![])
    }
}

impl BytecodeReader for WorldChainNoopProvider {
    fn bytecode_by_hash(&self, _code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        Ok(None)
    }
}

impl BlockNumReader for WorldChainNoopProvider {
    fn chain_info(&self) -> ProviderResult<ChainInfo> {
        Ok(ChainInfo::default())
    }

    fn best_block_number(&self) -> ProviderResult<BlockNumber> {
        Ok(0)
    }

    fn last_block_number(&self) -> ProviderResult<BlockNumber> {
        Ok(0)
    }

    fn block_number(&self, _hash: B256) -> ProviderResult<Option<BlockNumber>> {
        Ok(None)
    }
}

impl BlockReader for WorldChainNoopProvider {
    type Block = OpBlock;
    fn find_block_by_hash(
        &self,
        hash: B256,
        _source: BlockSource,
    ) -> ProviderResult<Option<OpBlock>> {
        self.block(hash.into())
    }

    fn block(&self, _id: BlockHashOrNumber) -> ProviderResult<Option<OpBlock>> {
        Ok(None)
    }

    fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<Self::Block>>>> {
        Ok(None)
    }

    fn pending_block_and_receipts(
        &self,
    ) -> ProviderResult<
        Option<reth_provider::RecoveredBlockAndExecutionOutput<Self::Block, Self::Receipt>>,
    > {
        Ok(None)
    }

    fn recovered_block(
        &self,
        _id: BlockHashOrNumber,
        _transaction_kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<OpBlock>>> {
        Ok(None)
    }

    fn sealed_block_with_senders(
        &self,
        _id: BlockHashOrNumber,
        _transaction_kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<OpBlock>>> {
        Ok(None)
    }

    fn block_range(&self, _range: RangeInclusive<BlockNumber>) -> ProviderResult<Vec<OpBlock>> {
        Ok(vec![])
    }

    fn block_with_senders_range(
        &self,
        _range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<OpBlock>>> {
        Ok(vec![])
    }

    fn recovered_block_range(
        &self,
        _range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<OpBlock>>> {
        Ok(vec![])
    }

    fn block_by_hash(&self, _hash: B256) -> ProviderResult<Option<Self::Block>> {
        Ok(None)
    }

    fn block_by_number(&self, _num: u64) -> ProviderResult<Option<Self::Block>> {
        Ok(None)
    }

    fn block_by_transaction_id(&self, _id: TxNumber) -> ProviderResult<Option<BlockNumber>> {
        Ok(None)
    }
}

impl BlockBodyIndicesProvider for WorldChainNoopProvider {
    fn block_body_indices(&self, _num: u64) -> ProviderResult<Option<StoredBlockBodyIndices>> {
        Ok(None)
    }

    fn block_body_indices_range(
        &self,
        _range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
        Ok(vec![])
    }
}

impl BlockReaderIdExt for WorldChainNoopProvider {
    fn block_by_id(&self, _id: BlockId) -> ProviderResult<Option<OpBlock>> {
        Ok(None)
    }

    fn sealed_header_by_id(&self, _id: BlockId) -> ProviderResult<Option<SealedHeader>> {
        Ok(None)
    }

    fn header_by_id(&self, _id: BlockId) -> ProviderResult<Option<Header>> {
        Ok(None)
    }
}

impl BlockIdReader for WorldChainNoopProvider {
    fn pending_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(None)
    }

    fn safe_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(None)
    }

    fn finalized_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(None)
    }
}

impl TransactionsProvider for WorldChainNoopProvider {
    type Transaction = OpTransactionSigned;

    fn transaction_by_id_unhashed(
        &self,
        _id: TxNumber,
    ) -> ProviderResult<Option<Self::Transaction>> {
        Ok(None)
    }

    fn transaction_id(&self, _tx_hash: TxHash) -> ProviderResult<Option<TxNumber>> {
        Ok(None)
    }

    fn transaction_by_id(&self, _id: TxNumber) -> ProviderResult<Option<OpTransactionSigned>> {
        Ok(None)
    }

    fn transaction_by_hash(&self, _hash: TxHash) -> ProviderResult<Option<OpTransactionSigned>> {
        Ok(None)
    }

    fn transaction_by_hash_with_meta(
        &self,
        _hash: TxHash,
    ) -> ProviderResult<Option<(OpTransactionSigned, TransactionMeta)>> {
        Ok(None)
    }

    fn transactions_by_block(
        &self,
        _block_id: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<OpTransactionSigned>>> {
        Ok(None)
    }

    fn transactions_by_block_range(
        &self,
        _range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<OpTransactionSigned>>> {
        Ok(Vec::default())
    }

    fn transactions_by_tx_range(
        &self,
        _range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Transaction>> {
        Ok(Vec::default())
    }

    fn senders_by_tx_range(
        &self,
        _range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Address>> {
        Ok(Vec::default())
    }

    fn transaction_sender(&self, _id: TxNumber) -> ProviderResult<Option<Address>> {
        Ok(None)
    }
}

impl ReceiptProvider for WorldChainNoopProvider {
    type Receipt = OpReceipt;
    fn receipt(&self, _id: TxNumber) -> ProviderResult<Option<OpReceipt>> {
        Ok(None)
    }

    fn receipt_by_hash(&self, _hash: TxHash) -> ProviderResult<Option<OpReceipt>> {
        Ok(None)
    }

    fn receipts_by_block(
        &self,
        _block: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<OpReceipt>>> {
        Ok(None)
    }

    fn receipts_by_tx_range(
        &self,
        _range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<OpReceipt>> {
        Ok(vec![])
    }

    fn receipts_by_block_range(
        &self,
        _block_range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
        Ok(vec![])
    }
}

impl ReceiptProviderIdExt for WorldChainNoopProvider {}

impl HeaderProvider for WorldChainNoopProvider {
    type Header = Header;

    fn header(&self, _block_hash: BlockHash) -> ProviderResult<Option<Header>> {
        Ok(None)
    }

    fn header_by_number(&self, _num: u64) -> ProviderResult<Option<Header>> {
        Ok(None)
    }

    fn headers_range(&self, _range: impl RangeBounds<BlockNumber>) -> ProviderResult<Vec<Header>> {
        Ok(vec![])
    }

    fn sealed_header(&self, _number: BlockNumber) -> ProviderResult<Option<SealedHeader>> {
        Ok(None)
    }

    fn sealed_headers_while(
        &self,
        _range: impl RangeBounds<BlockNumber>,
        _predicate: impl FnMut(&SealedHeader) -> bool,
    ) -> ProviderResult<Vec<SealedHeader>> {
        Ok(vec![])
    }
}

impl AccountReader for WorldChainNoopProvider {
    fn basic_account(&self, _address: &Address) -> ProviderResult<Option<Account>> {
        Ok(None)
    }
}

impl ChangeSetReader for WorldChainNoopProvider {
    fn account_block_changeset(
        &self,
        _block_number: BlockNumber,
    ) -> ProviderResult<Vec<AccountBeforeTx>> {
        Ok(Vec::default())
    }

    fn get_account_before_block(
        &self,
        _block_number: BlockNumber,
        _address: Address,
    ) -> ProviderResult<Option<AccountBeforeTx>> {
        Ok(None)
    }

    fn account_changesets_range(
        &self,
        _range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<(BlockNumber, AccountBeforeTx)>> {
        Ok(Vec::default())
    }
}

impl StateRootProvider for WorldChainNoopProvider {
    fn state_root(&self, _state: HashedPostState) -> ProviderResult<B256> {
        Ok(B256::default())
    }

    fn state_root_from_nodes(&self, _input: TrieInput) -> ProviderResult<B256> {
        Ok(B256::default())
    }

    fn state_root_with_updates(
        &self,
        _state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Ok((B256::default(), TrieUpdates::default()))
    }

    fn state_root_from_nodes_with_updates(
        &self,
        _input: TrieInput,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Ok((B256::default(), TrieUpdates::default()))
    }
}

impl StorageRootProvider for WorldChainNoopProvider {
    fn storage_multiproof(
        &self,
        _address: Address,
        _slots: &[B256],
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        Ok(StorageMultiProof::empty())
    }

    fn storage_root(
        &self,
        _address: Address,
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<B256> {
        Ok(B256::default())
    }

    fn storage_proof(
        &self,
        _address: Address,
        _slot: B256,
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        Ok(StorageProof::default())
    }
}

impl StateProofProvider for WorldChainNoopProvider {
    fn proof(
        &self,
        _input: TrieInput,
        address: Address,
        _slots: &[B256],
    ) -> ProviderResult<AccountProof> {
        Ok(AccountProof::new(address))
    }

    fn multiproof(
        &self,
        _input: TrieInput,
        _targets: MultiProofTargets,
    ) -> ProviderResult<MultiProof> {
        Ok(MultiProof::default())
    }

    fn multiproof_v2(
        &self,
        _targets: MultiProofTargetsV2,
        _requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        Ok(DecodedMultiProofV2::default())
    }

    fn witness(
        &self,
        _input: TrieInput,
        _target: HashedPostState,
        _mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        Ok(Vec::default())
    }
}

impl StateProvider for WorldChainNoopProvider {
    fn storage(
        &self,
        _account: Address,
        _storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        Ok(None)
    }
}

impl HashedPostStateProvider for WorldChainNoopProvider {
    fn hashed_post_state(
        &self,
        _bundle_state: &reth_revm::db::BundleState,
    ) -> ProviderResult<HashedPostState> {
        Ok(HashedPostState::default())
    }
}

impl StateProviderFactory for WorldChainNoopProvider {
    type Primitives = EthPrimitives;

    fn state_with_block_appended(
        &self,
        _parent_hash: B256,
        _block: reth_chain_state::ExecutedBlock<EthPrimitives>,
    ) -> ProviderResult<StateProviderBox> {
        Err(ProviderError::UnsupportedProvider)
    }

    fn maybe_pending(&self) -> ProviderResult<Option<StateProviderBox>> {
        Ok(None)
    }
    fn latest(&self) -> ProviderResult<StateProviderBox> {
        Ok(Box::new(*self))
    }

    fn history_by_block_number(&self, _block: BlockNumber) -> ProviderResult<StateProviderBox> {
        Ok(Box::new(*self))
    }

    fn history_by_block_hash(&self, _block: BlockHash) -> ProviderResult<StateProviderBox> {
        Ok(Box::new(*self))
    }

    fn state_by_block_hash(&self, _block: BlockHash) -> ProviderResult<StateProviderBox> {
        Ok(Box::new(*self))
    }

    fn pending(&self) -> ProviderResult<StateProviderBox> {
        Ok(Box::new(*self))
    }

    fn state_by_block_number_or_tag(
        &self,
        number_or_tag: BlockNumberOrTag,
    ) -> ProviderResult<StateProviderBox> {
        match number_or_tag {
            BlockNumberOrTag::Latest => self.latest(),
            BlockNumberOrTag::Finalized => {
                // we can only get the finalized state by hash, not by num
                let hash = self
                    .finalized_block_hash()?
                    .ok_or(ProviderError::FinalizedBlockNotFound)?;

                // only look at historical state
                self.history_by_block_hash(hash)
            }
            BlockNumberOrTag::Safe => {
                // we can only get the safe state by hash, not by num
                let hash = self
                    .safe_block_hash()?
                    .ok_or(ProviderError::SafeBlockNotFound)?;

                self.history_by_block_hash(hash)
            }
            BlockNumberOrTag::Earliest => self.history_by_block_number(0),
            BlockNumberOrTag::Pending => self.pending(),
            BlockNumberOrTag::Number(num) => self.history_by_block_number(num),
        }
    }

    fn pending_state_by_hash(&self, _block_hash: B256) -> ProviderResult<Option<StateProviderBox>> {
        Ok(Some(Box::new(*self)))
    }
}

impl PruneCheckpointReader for WorldChainNoopProvider {
    fn get_prune_checkpoint(
        &self,
        _segment: PruneSegment,
    ) -> ProviderResult<Option<PruneCheckpoint>> {
        Ok(None)
    }

    fn get_prune_checkpoints(&self) -> ProviderResult<Vec<(PruneSegment, PruneCheckpoint)>> {
        Ok(Vec::new())
    }
}

impl NodePrimitivesProvider for WorldChainNoopProvider {
    type Primitives = EthPrimitives;
}
impl StaticFileProviderFactory for WorldChainNoopProvider {
    fn static_file_provider(&self) -> StaticFileProvider<Self::Primitives> {
        StaticFileProvider::read_only(PathBuf::default()).unwrap()
    }

    fn get_static_file_writer(
        &self,
        _block: BlockNumber,
        _segment: reth_provider::StaticFileSegment,
    ) -> ProviderResult<reth_provider::providers::StaticFileProviderRWRefMut<'_, Self::Primitives>>
    {
        unimplemented!()
    }
}

impl CanonStateSubscriptions for WorldChainNoopProvider {
    type Primitives = EthPrimitives;

    fn subscribe_to_canonical_state(&self) -> CanonStateNotifications {
        broadcast::channel(1).1
    }
}

impl ForkChoiceSubscriptions for WorldChainNoopProvider {
    type Header = Header;
    fn subscribe_safe_block(&self) -> ForkChoiceNotifications {
        let (_, rx) = watch::channel(None);
        ForkChoiceNotifications(rx)
    }

    fn subscribe_finalized_block(&self) -> ForkChoiceNotifications {
        let (_, rx) = watch::channel(None);
        ForkChoiceNotifications(rx)
    }
}

#[derive(Debug, Clone)]
pub struct WorldChainNoopValidator<Client, Tx>
where
    Client: StateProviderFactory + BlockReaderIdExt + Debug,
{
    _inner: WorldChainTransactionValidator<Client, Tx, WorldChainEvmConfig>,
}

impl WorldChainNoopValidator<WorldChainNoopProvider, WorldChainPooledTransaction> {
    pub fn new(
        inner: WorldChainTransactionValidator<
            WorldChainNoopProvider,
            WorldChainPooledTransaction,
            WorldChainEvmConfig,
        >,
    ) -> Self {
        Self { _inner: inner }
    }
}

impl<Client, Tx> TransactionValidator for WorldChainNoopValidator<Client, Tx>
where
    Client: StateProviderFactory + BlockReaderIdExt + Debug,
    Tx: WorldChainPoolTransaction,
{
    type Transaction = Tx;
    type Block = reth_optimism_primitives::OpBlock;

    async fn validate_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> TransactionValidationOutcome<Self::Transaction> {
        // Just propagate all transactions
        let propagate = match origin {
            TransactionOrigin::External => true,
            TransactionOrigin::Local => true,
            TransactionOrigin::Private => true,
        };

        TransactionValidationOutcome::Valid {
            balance: U256::ZERO,
            state_nonce: 0,
            transaction: ValidTransaction::Valid(transaction),
            propagate,
            bytecode_hash: None,
            authorities: None,
        }
    }

    fn validate_transactions(
        &self,
        transactions: impl IntoIterator<Item = (TransactionOrigin, Self::Transaction), IntoIter: Send>
        + Send,
    ) -> impl Future<Output = Vec<TransactionValidationOutcome<Self::Transaction>>> + Send {
        let futures = transactions
            .into_iter()
            .map(|(origin, tx)| self.validate_transaction(origin, tx))
            .collect::<Vec<_>>();

        join_all(futures)
    }

    fn on_new_head_block(&self, _new_tip_block: &SealedBlock<Self::Block>) {}
}
