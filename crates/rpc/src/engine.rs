use alloy_eips::eip7685::Requests;
use alloy_primitives::{B256, BlockHash, U64};
use alloy_rpc_types_engine::{
    ClientVersionV1, ExecutionPayloadBodiesV1, ExecutionPayloadInputV2, ExecutionPayloadV3,
    ForkchoiceState, ForkchoiceUpdated, PayloadId, PayloadStatus,
};
use jsonrpsee::{proc_macros::rpc, types::ErrorObject};
use jsonrpsee_core::{RpcResult, async_trait, server::RpcModule};
use op_alloy_rpc_types_engine::OpExecutionPayloadV4;
use reth_node_api::{EngineApiValidator, EngineTypes};
use reth_optimism_node::{OpEngineTypes, payload::OpPayloadAttrs};
use reth_optimism_rpc::{OpEngineApi, OpEngineApiServer};
use reth_provider::{BalProvider, BlockReader, HeaderProvider, StateProviderFactory};
use reth_rpc_api::IntoEngineApiRpcModule;
use reth_transaction_pool::TransactionPool;
use std::future::Future;
use tracing::trace;
use world_chain_primitives::{
    p2p::Authorization,
    payload_id::{force_op_payload_id_v3, op_reth_payload_id_v4_lookup},
};
use world_chain_validator::coordinator::FlashblocksExecutionCoordinator;

#[derive(Debug, Clone)]
pub struct OpEngineApiExt<Provider, Pool, Validator> {
    /// The inner [`OpEngineApi`] instance that this extension wraps.
    inner: OpEngineApi<Provider, Pool, Validator>,
    /// A (optional) watch channel notifier to the jobs generator.
    to_jobs_generator: Option<tokio::sync::watch::Sender<Option<Authorization>>>,
    /// An (optional) handle to the [`FlashblocksExecutionCoordinator`]
    ///  - `Some` when flashblocks is enabled, `None` otherwise.
    pending_state: Option<FlashblocksExecutionCoordinator>,
}

impl<Provider, Pool, Validator> OpEngineApiExt<Provider, Pool, Validator> {
    /// Creates a new instance of [`OpEngineApiExt`], and spawns a task to handle incoming flashblocks.
    pub fn new(
        inner: OpEngineApi<Provider, Pool, Validator>,
        to_jobs_generator: Option<tokio::sync::watch::Sender<Option<Authorization>>>,
        pending_state: Option<FlashblocksExecutionCoordinator>,
    ) -> Self {
        Self {
            inner,
            to_jobs_generator,
            pending_state,
        }
    }

    /// Starts payload validation while waiting for a matching pending flashblock to resolve.
    async fn race_pending_payload(
        &self,
        block_hash: B256,
        validate: impl Future<Output = RpcResult<PayloadStatus>>,
    ) -> RpcResult<PayloadStatus> {
        let Some(state) = &self.pending_state else {
            return validate.await;
        };

        // Poll validation first: `resolve_pending` may never resolve, so it must
        // not short-circuit before the engine is handed the payload to validate.
        tokio::pin!(validate);
        tokio::select! {
            biased;
            result = &mut validate => result,
            // Use the event to unblock/cache the pending payload path, but still return
            // the engine's validation result for this `newPayload` request.
            () = state.resolve_pending(block_hash) => validate.await,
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
        let block_hash = payload.payload_inner.payload_inner.block_hash;
        let validate =
            self.inner
                .new_payload_v3(payload, versioned_hashes, parent_beacon_block_root);

        self.race_pending_payload(block_hash, validate).await
    }

    async fn new_payload_v4(
        &self,
        payload: OpExecutionPayloadV4,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        execution_requests: Requests,
    ) -> RpcResult<PayloadStatus> {
        let block_hash = payload.payload_inner.payload_inner.payload_inner.block_hash;
        let validate = self.inner.new_payload_v4(
            payload,
            versioned_hashes,
            parent_beacon_block_root,
            execution_requests,
        );
        self.race_pending_payload(block_hash, validate).await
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
        // Send an empty authorization to the jobs generator if payload attributes are provided
        if let (Some(to_jobs_gen), Some(_)) = (self.to_jobs_generator.as_ref(), &payload_attributes)
        {
            to_jobs_gen.send_modify(|b| *b = None)
        }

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
        Ok(self.inner.get_payload_v2(payload_id).await?)
    }

    async fn get_payload_v3(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<<OpEngineTypes as EngineTypes>::ExecutionPayloadEnvelopeV3> {
        Ok(self
            .inner
            .get_payload_v3(op_reth_payload_id_v4_lookup(payload_id))
            .await?)
    }

    async fn get_payload_v4(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<<OpEngineTypes as EngineTypes>::ExecutionPayloadEnvelopeV4> {
        Ok(self
            .inner
            .get_payload_v4(op_reth_payload_id_v4_lookup(payload_id))
            .await?)
    }

    async fn get_payload_v5(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<<OpEngineTypes as EngineTypes>::ExecutionPayloadEnvelopeV5> {
        Ok(self
            .inner
            .get_payload_v5(op_reth_payload_id_v4_lookup(payload_id))
            .await?)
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

        if let (Some(a), Some(to_jobs_gen)) = (authorization, self.to_jobs_generator.as_ref()) {
            to_jobs_gen.send_modify(|b| *b = Some(a))
        }

        let mut response = self
            .inner
            .fork_choice_updated_v3(fork_choice_state, payload_attributes)
            .await?;
        response.payload_id = response.payload_id.map(force_op_payload_id_v3);
        Ok(response)
    }
}
