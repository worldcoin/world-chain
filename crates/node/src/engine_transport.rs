//! In-process Alloy transport for a paired rollup driver and its execution node.

use std::{
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use alloy_json_rpc::{RequestPacket, Response, ResponsePacket, SerializedRequest};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_engine::{ForkchoiceState, PayloadId};
use alloy_transport::{TransportError, TransportErrorKind, TransportFut};
use jsonrpsee::{
    RpcModule,
    core::server::{ConnectionId, MethodCallback, Methods},
    types::{ErrorObjectOwned, Extensions, Params, Request},
};
use reth_optimism_node::OpEngineTypes;
use reth_optimism_payload_builder::OpPayloadAttrs;
use reth_payload_builder::PayloadBuilderHandle;
use reth_payload_primitives::{PayloadAttributes, PayloadKind};
use tokio::{sync::Semaphore, time::timeout};
use tower::Service;
use world_chain_p2p::protocol::handler::FlashblocksHandle;
pub use world_chain_p2p::protocol::handler::{LocalPublicationFence, PublicationAuthority};
use world_chain_payload::derived_retry::DerivedPayloadControls;
use world_chain_primitives::{
    ed25519_dalek::{SigningKey, VerifyingKey},
    p2p::Authorization,
    payload_id::{force_op_payload_id_v3, op_reth_payload_id_v4_lookup},
};

const MAX_IN_FLIGHT: usize = 8;
const MAX_REPLY_BYTES: usize = 32 * 1024 * 1024;
const DISCARD_PAYLOAD: &str = "worldchain_discardLocalPayload";

pub(crate) fn register_payload_discard(
    internal: &mut RpcModule<()>,
    payloads: PayloadBuilderHandle<OpEngineTypes>,
    flashblocks: Option<FlashblocksHandle>,
    derived_payloads: DerivedPayloadControls,
) -> eyre::Result<()> {
    internal.register_async_method(DISCARD_PAYLOAD, move |params, _, _| {
        let payloads = payloads.clone();
        let flashblocks = flashblocks.clone();
        let derived_payloads = derived_payloads.clone();
        async move {
            let (id, timestamp): (Option<PayloadId>, u64) = params.parse()?;
            if let Some(flashblocks) = flashblocks.filter(FlashblocksHandle::can_publish) {
                flashblocks.abandon_local_slot(timestamp).map_err(|error| {
                    ErrorObjectOwned::owned(
                        -32603,
                        "failed to stop local publication",
                        Some(error.to_string()),
                    )
                })?;
            }
            if let Some(id) = id {
                let id = op_reth_payload_id_v4_lookup(id);
                if !derived_payloads.discard(id) {
                    // Dropping the resolve future cancels ordinary Reth payload jobs.
                    drop(payloads.resolve_kind(id, PayloadKind::Earliest));
                }
                // Wait for a later command to confirm the service processed the discard.
                payloads.subscribe().await.map_err(|error| {
                    ErrorObjectOwned::owned(
                        -32603,
                        "payload service unavailable",
                        Some(error.to_string()),
                    )
                })?;
            }
            Ok::<_, ErrorObjectOwned>(())
        }
    })?;
    Ok(())
}

/// Routes a bounded set of internal calls to registered Engine API and L2 read handlers.
#[derive(Clone)]
pub struct LocalEngine {
    methods: Methods,
    inflight: Arc<Semaphore>,
    deadline: Duration,
    authorizer: Option<Arc<LocalFlashblockAuthorizer>>,
}

/// Local grants are available only to the internal sequencer's payload builds.
pub struct LocalFlashblockAuthorizer {
    authorizer: SigningKey,
    builder: VerifyingKey,
    fence: Option<LocalPublicationFence>,
}

impl LocalFlashblockAuthorizer {
    pub const fn new(authorizer: SigningKey, builder: VerifyingKey) -> Self {
        Self {
            authorizer,
            builder,
            fence: None,
        }
    }

    pub fn with_publication_fence(mut self, fence: Option<LocalPublicationFence>) -> Self {
        self.fence = fence;
        self
    }

    fn grant(&self, params: Option<&str>) -> Result<Option<String>, TransportError> {
        let (forkchoice, attributes): (ForkchoiceState, Option<OpPayloadAttrs>) =
            serde_json::from_str(params.unwrap_or_default()).map_err(|_| {
                TransportErrorKind::non_retryable_str("invalid internal forkchoice arguments")
            })?;
        let Some(attributes) = attributes.filter(|attributes| attributes.no_tx_pool == Some(false))
        else {
            return Ok(None);
        };
        let id = force_op_payload_id_v3(attributes.payload_id(&forkchoice.head_block_hash));
        let timestamp = attributes.timestamp();
        if self
            .fence
            .as_ref()
            .is_some_and(|fence| !fence.bind_grant(id, timestamp))
        {
            return Ok(None);
        }
        let grant = Authorization::new(id, timestamp, &self.authorizer, self.builder);
        serde_json::to_string(&(forkchoice, attributes, grant))
            .map(Some)
            .map_err(|_| TransportErrorKind::non_retryable_str("invalid local Flashblock grant"))
    }
}

impl LocalEngine {
    pub fn client(methods: Methods, deadline: Duration) -> RpcClient {
        Self::client_with_authorizer(methods, deadline, None)
    }

    pub fn client_with_authorizer(
        methods: Methods,
        deadline: Duration,
        authorizer: Option<LocalFlashblockAuthorizer>,
    ) -> RpcClient {
        RpcClient::new(
            Self {
                methods,
                inflight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
                deadline,
                authorizer: authorizer.map(Arc::new),
            },
            true,
        )
    }

    async fn dispatch(&self, request: SerializedRequest) -> Result<Response, TransportError> {
        let wire: Request<'_> = serde_json::from_str(request.serialized().get()).map_err(|_| {
            TransportErrorKind::non_retryable_str("invalid internal Engine API request")
        })?;
        let method = wire.method.as_ref();
        if !matches!(
            method,
            "engine_exchangeCapabilities"
                | "engine_forkchoiceUpdatedV1"
                | "engine_forkchoiceUpdatedV2"
                | "engine_forkchoiceUpdatedV3"
                | "engine_getPayloadV2"
                | "engine_getPayloadV3"
                | "engine_getPayloadV4"
                | "engine_getPayloadV5"
                | "engine_newPayloadV2"
                | "engine_newPayloadV3"
                | "engine_newPayloadV4"
                | "eth_chainId"
                | "eth_getBlockByHash"
                | "eth_getBlockByNumber"
                | "eth_getProof"
                | DISCARD_PAYLOAD
        ) {
            return Err(TransportErrorKind::non_retryable_str(
                "method is outside the local Engine API",
            ));
        }
        let raw_params = wire.params.as_ref().map(|value| value.get());
        let authorized_params = match (method, &self.authorizer) {
            ("engine_forkchoiceUpdatedV3", Some(authorizer)) => authorizer.grant(raw_params)?,
            _ => None,
        };
        let (method, params) = match authorized_params.as_deref() {
            Some(params) => ("flashblocks_forkchoiceUpdatedV3", Params::new(Some(params))),
            None => (method, Params::new(raw_params)),
        };
        let connection = ConnectionId(0);
        let mut extensions = Extensions::new();
        extensions.insert(connection);
        let response = match self.methods.method(method) {
            Some(MethodCallback::Sync(callback)) => {
                callback(wire.id, params, MAX_REPLY_BYTES, extensions)
            }
            Some(MethodCallback::Async(callback)) => {
                callback(
                    wire.id.into_owned(),
                    params.into_owned(),
                    connection,
                    MAX_REPLY_BYTES,
                    extensions,
                )
                .await
            }
            _ => {
                return Err(TransportErrorKind::non_retryable_str(
                    "local Engine API handler is unavailable",
                ));
            }
        };
        let bytes = response.as_json().get().len();
        if bytes > MAX_REPLY_BYTES {
            return Err(TransportErrorKind::non_retryable_str(
                "local Engine API response exceeds its budget",
            ));
        }
        serde_json::from_str(response.as_json().get()).map_err(|_| {
            TransportErrorKind::non_retryable_str("invalid internal Engine API response")
        })
    }
}

impl Service<RequestPacket> for LocalEngine {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, packet: RequestPacket) -> Self::Future {
        let transport = self.clone();
        Box::pin(async move {
            // Fail fast when busy. No work is queued or spawned outside this request future.
            let _permit = transport
                .inflight
                .try_acquire()
                .map_err(|_| TransportErrorKind::custom_str("local Engine API is busy"))?;
            let RequestPacket::Single(request) = packet else {
                return Err(TransportErrorKind::non_retryable_str(
                    "local Engine API does not accept batches",
                ));
            };
            timeout(transport.deadline, transport.dispatch(request))
                .await
                .map_err(TransportErrorKind::custom)?
                .map(ResponsePacket::Single)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use jsonrpsee::{RpcModule, types::ErrorObjectOwned};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn grants_only_a_live_sequencer_build() {
        let authorizer = SigningKey::from_bytes(&[1; 32]);
        let builder = SigningKey::from_bytes(&[2; 32]).verifying_key();
        let mut rpc = RpcModule::new(authorizer.verifying_key());
        rpc.register_method("flashblocks_forkchoiceUpdatedV3", move |params, key, _| {
            let (forkchoice, attrs, grant): (ForkchoiceState, OpPayloadAttrs, Authorization) =
                params.parse().unwrap();
            grant.verify(*key).unwrap();
            assert_eq!(grant.builder_vk, builder);
            assert_eq!(grant.timestamp, attrs.timestamp());
            assert_eq!(
                grant.payload_id,
                force_op_payload_id_v3(attrs.payload_id(&forkchoice.head_block_hash))
            );
            "granted"
        })
        .unwrap();
        rpc.register_method("engine_forkchoiceUpdatedV3", |_, _, _| "ordinary")
            .unwrap();
        let client = LocalEngine::client_with_authorizer(
            rpc.into(),
            Duration::from_secs(1),
            Some(LocalFlashblockAuthorizer::new(authorizer, builder)),
        );
        let forkchoice = ForkchoiceState {
            head_block_hash: B256::repeat_byte(3),
            ..Default::default()
        };
        let mut attrs = OpPayloadAttrs::from(alloy_rpc_types_engine::PayloadAttributes {
            timestamp: 100,
            ..Default::default()
        });
        for (pool, result) in [
            (None, "ordinary"),
            (Some(true), "ordinary"),
            (Some(false), "granted"),
        ] {
            attrs.0.no_tx_pool = pool;
            let response: String = client
                .request("engine_forkchoiceUpdatedV3", (forkchoice, &attrs))
                .await
                .unwrap();
            assert_eq!(response, result);
        }
    }

    #[tokio::test]
    async fn dispatches_results_and_preserves_rpc_errors() {
        let mut rpc = RpcModule::new(());
        rpc.register_method("eth_getBlockByNumber", |params, _, _| {
            params.one::<String>().map(|name| format!("block:{name}"))
        })
        .unwrap();
        rpc.register_method("eth_getProof", |_, _, _| {
            Err::<(), _>(ErrorObjectOwned::owned(-32080, "missing", Some("exact")))
        })
        .unwrap();
        let client = LocalEngine::client(rpc.into(), Duration::from_secs(1));
        let result: String = client
            .request("eth_getBlockByNumber", ("latest",))
            .await
            .unwrap();
        assert_eq!(result, "block:latest");
        let error = client
            .request::<_, ()>("eth_getProof", ())
            .await
            .unwrap_err();
        let error = error.as_error_resp().unwrap();
        assert_eq!(error.code, -32080);
        assert_eq!(error.data.as_ref().unwrap().get(), "\"exact\"");
        assert!(
            client
                .request::<_, ()>("admin_stopSequencer", ())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn deadline_drops_pending_handler_and_releases_capacity() {
        let pending = Arc::new(AtomicUsize::new(0));
        struct Guard(Arc<AtomicUsize>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let mut rpc = RpcModule::new(pending.clone());
        rpc.register_async_method("eth_getBlockByHash", |_, pending, _| async move {
            pending.fetch_add(1, Ordering::SeqCst);
            let _guard = Guard(pending.as_ref().clone());
            std::future::pending::<()>().await;
        })
        .unwrap();
        let client = LocalEngine::client(rpc.into(), Duration::from_millis(10));
        for _ in 0..MAX_IN_FLIGHT + 1 {
            let error = client
                .request::<_, ()>("eth_getBlockByHash", ())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("deadline"));
        }
        assert_eq!(pending.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancellation_under_saturation_recovers_without_dispatching_denied_methods() {
        use tokio::sync::Semaphore;

        let started = Arc::new(Semaphore::new(0));
        let unauthorized = Arc::new(AtomicUsize::new(0));
        let mut rpc = RpcModule::new(());
        let entered = started.clone();
        rpc.register_async_method("eth_getBlockByHash", move |_, _, _| {
            let entered = entered.clone();
            async move {
                entered.add_permits(1);
                std::future::pending::<()>().await;
            }
        })
        .unwrap();
        let invocations = unauthorized.clone();
        rpc.register_method("admin_stopSequencer", move |_, _, _| {
            invocations.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        rpc.register_method("eth_getBlockByNumber", |params, _, _| {
            params.one::<String>()
        })
        .unwrap();

        let client = LocalEngine::client(rpc.into(), Duration::from_secs(10));
        let mut requests = Vec::new();
        for _ in 0..MAX_IN_FLIGHT {
            let client = client.clone();
            requests.push(tokio::spawn(async move {
                client.request::<_, ()>("eth_getBlockByHash", ()).await
            }));
        }
        let _entered = timeout(
            Duration::from_secs(2),
            started.acquire_many(MAX_IN_FLIGHT as u32),
        )
        .await
        .expect("all slots occupied")
        .unwrap();
        let busy = client
            .request::<_, String>("eth_getBlockByNumber", ("safe",))
            .await
            .unwrap_err();
        assert!(busy.to_string().contains("local Engine API is busy"));

        let cancelled = requests.pop().unwrap();
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        let denied = client
            .request::<_, ()>("admin_stopSequencer", ())
            .await
            .unwrap_err();
        assert!(denied.to_string().contains("outside the local Engine API"));
        assert_eq!(unauthorized.load(Ordering::SeqCst), 0);
        let safe: String = client
            .request("eth_getBlockByNumber", ("safe",))
            .await
            .unwrap();
        assert_eq!(safe, "safe");
        for request in &requests {
            request.abort();
        }
        for request in requests {
            assert!(request.await.unwrap_err().is_cancelled());
        }
    }
}
