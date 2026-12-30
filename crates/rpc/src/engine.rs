use alloy_eips::eip7685::Requests;
use alloy_primitives::{B256, BlockHash, U64};
use alloy_rpc_types_engine::{
    ClientVersionV1, ExecutionPayloadBodiesV1, ExecutionPayloadFieldV2, ExecutionPayloadInputV2,
    ExecutionPayloadV1, ExecutionPayloadV3, ForkchoiceState, ForkchoiceUpdated, PayloadId,
    PayloadStatus,
};
use jsonrpsee::{proc_macros::rpc, types::ErrorObject};
use jsonrpsee_core::{RpcResult, async_trait, server::RpcModule};
use op_alloy_rpc_types_engine::OpExecutionPayloadV4;
use reth_node_api::{EngineApiValidator, EngineTypes, PayloadAttributes};
use reth_optimism_node::{OpEngineTypes, payload::OpPayloadAttrs};
use reth_optimism_rpc::{OpEngineApi, OpEngineApiServer};
use reth_provider::{BalProvider, BlockReader, HeaderProvider, StateProviderFactory};
use reth_rpc_api::IntoEngineApiRpcModule;
use reth_transaction_pool::TransactionPool;
use tracing::{trace, warn};
use world_chain_p2p::protocol::handler::FlashblocksHandle;
use world_chain_primitives::{
    p2p::Authorization,
    payload_id::{force_op_payload_id_v3, op_reth_payload_id_v4_lookup},
};
use world_chain_validator::coordinator::FlashblocksExecutionCoordinator;

#[derive(Debug, Clone)]
pub struct OpEngineApiExt<Provider, Pool, Validator> {
    /// The inner [`OpEngineApi`] instance that this extension wraps.
    inner: OpEngineApi<Provider, Pool, Validator>,
    provider: Provider,
    /// Shares in-flight build grants with the payload generator.
    flashblocks: Option<FlashblocksHandle>,
    /// An (optional) handle to the [`FlashblocksExecutionCoordinator`]
    ///  - `Some` when flashblocks is enabled, `None` otherwise.
    pending_state: Option<FlashblocksExecutionCoordinator>,
}

impl<Provider, Pool, Validator> OpEngineApiExt<Provider, Pool, Validator> {
    /// Creates a new instance of [`OpEngineApiExt`], and spawns a task to handle incoming flashblocks.
    pub fn new(
        inner: OpEngineApi<Provider, Pool, Validator>,
        provider: Provider,
        flashblocks: Option<FlashblocksHandle>,
        pending_state: Option<FlashblocksExecutionCoordinator>,
    ) -> Self {
        Self {
            inner,
            provider,
            flashblocks,
            pending_state,
        }
    }
}

impl<Provider: HeaderProvider, Pool, Validator> OpEngineApiExt<Provider, Pool, Validator> {
    fn check_payload_parent(&self, payload: &ExecutionPayloadV1) -> RpcResult<()> {
        let Some(parent_number) = payload.block_number.checked_sub(1) else {
            return Err(ErrorObject::owned(-38001, "Unknown payload", None::<()>));
        };
        let parent = self.provider.sealed_header(parent_number).map_err(|error| {
            warn!(%error, parent_number, parent_hash = %payload.parent_hash, "could not verify payload parent");
            ErrorObject::owned(-32603, "Could not verify payload parent", None::<()>)
        })?;
        if parent.is_some_and(|parent| parent.hash() == payload.parent_hash) {
            Ok(())
        } else {
            // Reth can still have the last successful getPayload cached across a reorg.
            Err(ErrorObject::owned(-38001, "Unknown payload", None::<()>))
        }
    }
}

#[async_trait]
impl<Provider, Pool, Validator> OpEngineApiServer<OpEngineTypes>
    for OpEngineApiExt<Provider, Pool, Validator>
where
    Provider: HeaderProvider + BlockReader + StateProviderFactory + BalProvider + 'static,
    Pool: TransactionPool + 'static,
    Validator: EngineApiValidator<OpEngineTypes>,
{
    async fn new_payload_v2(&self, payload: ExecutionPayloadInputV2) -> RpcResult<PayloadStatus> {
        Ok(self.inner.new_payload_v2(payload).await?)
    }

    async fn new_payload_v3(
        &self,
        payload: ExecutionPayloadV3,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
    ) -> RpcResult<PayloadStatus> {
        if let Some(state) = &self.pending_state {
            state.cache_validated_payload(payload.payload_inner.payload_inner.block_hash);
        }
        self.inner
            .new_payload_v3(payload, versioned_hashes, parent_beacon_block_root)
            .await
    }

    async fn new_payload_v4(
        &self,
        payload: OpExecutionPayloadV4,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        execution_requests: Requests,
    ) -> RpcResult<PayloadStatus> {
        if let Some(state) = &self.pending_state {
            state.cache_validated_payload(
                payload.payload_inner.payload_inner.payload_inner.block_hash,
            );
        }
        self.inner
            .new_payload_v4(
                payload,
                versioned_hashes,
                parent_beacon_block_root,
                execution_requests,
            )
            .await
    }

    async fn fork_choice_updated_v1(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<OpPayloadAttrs>,
    ) -> RpcResult<ForkchoiceUpdated> {
        self.inner
            .fork_choice_updated_v1(fork_choice_state, payload_attributes)
            .await
    }

    async fn fork_choice_updated_v2(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<OpPayloadAttrs>,
    ) -> RpcResult<ForkchoiceUpdated> {
        self.inner
            .fork_choice_updated_v2(fork_choice_state, payload_attributes)
            .await
    }

    async fn fork_choice_updated_v3(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<OpPayloadAttrs>,
    ) -> RpcResult<ForkchoiceUpdated> {
        let mut response = self
            .inner
            .fork_choice_updated_v3(fork_choice_state, payload_attributes)
            .await?;
        response.payload_id = response.payload_id.map(force_op_payload_id_v3);
        Ok(response)
    }

    async fn get_payload_v2(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<<OpEngineTypes as EngineTypes>::ExecutionPayloadEnvelopeV2> {
        let payload = self.inner.get_payload_v2(payload_id).await?;
        let block = match &payload.execution_payload {
            ExecutionPayloadFieldV2::V1(block) => block,
            ExecutionPayloadFieldV2::V2(block) => &block.payload_inner,
        };
        self.check_payload_parent(block)?;
        Ok(payload)
    }

    async fn get_payload_v3(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<<OpEngineTypes as EngineTypes>::ExecutionPayloadEnvelopeV3> {
        let payload = self
            .inner
            .get_payload_v3(op_reth_payload_id_v4_lookup(payload_id))
            .await?;
        self.check_payload_parent(&payload.execution_payload.payload_inner.payload_inner)?;
        Ok(payload)
    }

    async fn get_payload_v4(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<<OpEngineTypes as EngineTypes>::ExecutionPayloadEnvelopeV4> {
        let payload = self
            .inner
            .get_payload_v4(op_reth_payload_id_v4_lookup(payload_id))
            .await?;
        self.check_payload_parent(
            &payload
                .execution_payload
                .payload_inner
                .payload_inner
                .payload_inner,
        )?;
        Ok(payload)
    }

    async fn get_payload_v5(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<<OpEngineTypes as EngineTypes>::ExecutionPayloadEnvelopeV5> {
        let payload = self
            .inner
            .get_payload_v5(op_reth_payload_id_v4_lookup(payload_id))
            .await?;
        self.check_payload_parent(
            &payload
                .execution_payload
                .payload_inner
                .payload_inner
                .payload_inner,
        )?;
        Ok(payload)
    }

    async fn get_payload_bodies_by_hash_v1(
        &self,
        block_hashes: Vec<BlockHash>,
    ) -> RpcResult<ExecutionPayloadBodiesV1> {
        Ok(self
            .inner
            .get_payload_bodies_by_hash_v1(block_hashes)
            .await?)
    }

    async fn get_payload_bodies_by_range_v1(
        &self,
        start: U64,
        count: U64,
    ) -> RpcResult<ExecutionPayloadBodiesV1> {
        Ok(self
            .inner
            .get_payload_bodies_by_range_v1(start, count)
            .await?)
    }

    async fn get_client_version_v1(
        &self,
        client: ClientVersionV1,
    ) -> RpcResult<Vec<ClientVersionV1>> {
        Ok(self.inner.get_client_version_v1(client).await?)
    }

    async fn exchange_capabilities(&self, _capabilities: Vec<String>) -> RpcResult<Vec<String>> {
        Ok(self.inner.exchange_capabilities(_capabilities).await?)
    }
}

impl<Provider, Pool, Validator> IntoEngineApiRpcModule for OpEngineApiExt<Provider, Pool, Validator>
where
    Self: OpEngineApiServer<OpEngineTypes> + FlashblocksEngineApiExtServer<OpEngineTypes> + Clone,
{
    fn into_rpc_module(self) -> RpcModule<()> {
        let mut module = RpcModule::new(());
        module
            .merge(OpEngineApiServer::into_rpc(self.clone()))
            .unwrap();

        module
            .merge(FlashblocksEngineApiExtServer::into_rpc(self))
            .unwrap();

        module.remove_context()
    }
}

#[rpc(server, client, namespace = "flashblocks", client_bounds(Engine::PayloadAttributes: jsonrpsee::core::Serialize + Clone), server_bounds(Engine::PayloadAttributes: jsonrpsee::core::DeserializeOwned))]
pub trait FlashblocksEngineApiExt<Engine: EngineTypes> {
    #[method(name = "forkchoiceUpdatedV3")]
    async fn flashblocks_fork_choice_updated_v3(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<Engine::PayloadAttributes>,
        authorization: Option<Authorization>,
    ) -> RpcResult<ForkchoiceUpdated>;
}

#[async_trait]
impl<Provider, Pool, Validator> FlashblocksEngineApiExtServer<OpEngineTypes>
    for OpEngineApiExt<Provider, Pool, Validator>
where
    Provider: HeaderProvider + BlockReader + StateProviderFactory + BalProvider + 'static,
    Pool: TransactionPool + 'static,
    Validator: EngineApiValidator<OpEngineTypes>,
{
    async fn flashblocks_fork_choice_updated_v3(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<OpPayloadAttrs>,
        authorization: Option<Authorization>,
    ) -> RpcResult<ForkchoiceUpdated> {
        trace!(
            target: "flashblocks::rpc::engine",
            ?fork_choice_state,
            "Received flashblocks_fork_choice_updated_v3"
        );

        if payload_attributes.is_some() && authorization.is_none()
            || authorization.is_some() && payload_attributes.is_none()
        {
            return Err(ErrorObject::owned(
                -32000,
                "Both payload attributes and authorization must be provided together",
                None::<()>,
            ));
        }

        let _grant = match (
            self.flashblocks.as_ref(),
            payload_attributes.as_ref(),
            authorization,
        ) {
            (Some(flashblocks), Some(attrs), Some(grant)) => flashblocks.hold_build_authorization(
                attrs.payload_id(&fork_choice_state.head_block_hash),
                attrs.timestamp(),
                grant,
            ),
            _ => None,
        };

        let mut response = self
            .inner
            .fork_choice_updated_v3(fork_choice_state, payload_attributes)
            .await?;
        response.payload_id = response.payload_id.map(force_op_payload_id_v3);
        Ok(response)
    }
}
