use super::*;
use alloy_consensus::{Block, BlockBody, Header};
use alloy_primitives::{B256, U256};
use alloy_rpc_types_engine::PayloadAttributes as EnginePayloadAttributes;
use futures::channel::mpsc as futures_mpsc;
use reth_basic_payload_builder::{
    BasicPayloadJobGenerator, BasicPayloadJobGeneratorConfig, BuildArguments, BuildOutcome,
    HeaderForPayload, MissingPayloadBehaviour, PayloadBuilder, PayloadConfig,
};
use reth_optimism_node::{OpBuiltPayload, OpEngineTypes};
use reth_optimism_primitives::{OpBlock, OpPrimitives};
use reth_payload_builder::{PayloadBuilderHandle, PayloadBuilderService};
use reth_primitives_traits::{RecoveredBlock, SealedBlock};
use reth_provider::{Chain, test_utils::MockEthProvider};
use reth_tasks::Runtime;
use std::sync::mpsc;
use tokio::{
    sync::{mpsc as async_mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};

mod model_replay;

struct Attempt {
    resume: mpsc::Sender<bool>,
    cancelled: oneshot::Receiver<bool>,
}

#[derive(Clone)]
struct ControlledBuilder {
    attempts: async_mpsc::UnboundedSender<Attempt>,
}

impl PayloadBuilder for ControlledBuilder {
    type Attributes = OpPayloadAttrs;
    type BuiltPayload = OpBuiltPayload;

    fn try_build(
        &self,
        args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> Result<BuildOutcome<Self::BuiltPayload>, PayloadBuilderError> {
        let (resume, permit) = mpsc::channel();
        let (send_cancelled, cancelled) = oneshot::channel();
        self.attempts
            .send(Attempt { resume, cancelled })
            .map_err(|_| PayloadBuilderError::ChannelClosed)?;
        let succeed = permit
            .recv_timeout(Duration::from_secs(3))
            .map_err(PayloadBuilderError::other)?;

        let cancelled = args.cancel.is_cancelled();
        send_cancelled
            .send(cancelled)
            .map_err(|_| PayloadBuilderError::ChannelClosed)?;
        if cancelled {
            return Ok(BuildOutcome::Cancelled);
        }
        if !succeed {
            return Err(PayloadBuilderError::other(std::io::Error::other(
                "injected build attempt failure",
            )));
        }
        let block = fixture_block(
            args.config.parent_header.hash(),
            args.config.parent_header.number + 1,
            args.config.attributes.timestamp(),
        );
        Ok(BuildOutcome::Freeze(OpBuiltPayload::new(
            args.config.payload_id(),
            Arc::new(block),
            U256::ZERO,
            None,
        )))
    }

    fn build_empty_payload(
        &self,
        _: PayloadConfig<Self::Attributes, HeaderForPayload<Self::BuiltPayload>>,
    ) -> Result<Self::BuiltPayload, PayloadBuilderError> {
        Err(PayloadBuilderError::other(std::io::Error::other(
            "a derived build must use the supplied attributes",
        )))
    }

    fn on_missing_payload(
        &self,
        _: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> MissingPayloadBehaviour<Self::BuiltPayload> {
        MissingPayloadBehaviour::AwaitInProgress
    }
}

fn fixture_block(parent_hash: B256, number: u64, timestamp: u64) -> SealedBlock<OpBlock> {
    SealedBlock::seal_slow(Block {
        header: Header {
            parent_hash,
            number,
            timestamp,
            ..Default::default()
        },
        body: BlockBody::default(),
    })
}

struct Fixture {
    handle: PayloadBuilderHandle<OpEngineTypes>,
    controls: DerivedPayloadControls,
    attempts: async_mpsc::UnboundedReceiver<Attempt>,
    events: futures_mpsc::UnboundedSender<CanonStateNotification<OpPrimitives>>,
    service: JoinHandle<()>,
}

impl Fixture {
    fn new(parents: &[SealedBlock<OpBlock>]) -> Self {
        let provider = MockEthProvider::<OpPrimitives>::new();
        for parent in parents {
            provider.add_block(parent.hash(), parent.clone().into_block());
        }

        let (send, attempts) = async_mpsc::unbounded_channel();
        let (events, recv) = futures_mpsc::unbounded();
        let deadline = Duration::from_secs(2);
        let generator = BasicPayloadJobGenerator::with_builder(
            provider,
            Runtime::test(),
            BasicPayloadJobGeneratorConfig::default().deadline(deadline),
            ControlledBuilder { attempts: send },
        );
        let controls = DerivedPayloadControls::default();
        let (service, handle) = PayloadBuilderService::new(
            DerivedPayloadGenerator::new(
                generator,
                deadline,
                Duration::from_millis(30),
                controls.clone(),
            ),
            recv,
        );
        let service = tokio::spawn(service);
        Self {
            handle,
            controls,
            attempts,
            events,
            service,
        }
    }

    async fn build(&mut self, parent: &SealedBlock<OpBlock>) -> (PayloadId, Attempt) {
        let mut attributes = OpPayloadAttrs::from(EnginePayloadAttributes {
            timestamp: parent.header().timestamp + 1,
            ..Default::default()
        });
        attributes.0.no_tx_pool = Some(true);
        let id = self
            .handle
            .send_new_payload(BuildNewPayload {
                parent_hash: parent.hash(),
                attributes,
                resources: Default::default(),
            })
            .await
            .unwrap()
            .unwrap();
        let attempt = timeout(Duration::from_secs(1), self.attempts.recv())
            .await
            .unwrap()
            .unwrap();
        (id, attempt)
    }

    async fn wait_until_removed(&self, id: PayloadId) {
        timeout(Duration::from_secs(1), async {
            while self.handle.payload_timestamp(id).await.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.service.abort();
    }
}

#[tokio::test]
async fn basic_retry_joins_the_original_build_after_a_timed_out_get_payload() {
    let parent = fixture_block(B256::ZERO, 1, 1);
    let mut fixture = Fixture::new(std::slice::from_ref(&parent));
    let (id, attempt) = fixture.build(&parent).await;
    assert!(
        timeout(
            Duration::from_millis(20),
            fixture.handle.resolve_kind(id, PayloadKind::Earliest),
        )
        .await
        .is_err()
    );

    let retry = fixture.handle.resolve_kind(id, PayloadKind::Earliest);
    attempt.resume.send(true).unwrap();
    assert!(!attempt.cancelled.await.unwrap());
    let payload = timeout(Duration::from_secs(1), retry)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        payload.block().hash(),
        fixture_block(parent.hash(), 2, 2).hash()
    );
    assert!(fixture.attempts.try_recv().is_err());
}

#[tokio::test]
async fn basic_retry_recovers_from_a_failed_attempt_after_get_payload_times_out() {
    let parent = fixture_block(B256::ZERO, 1, 1);
    let mut fixture = Fixture::new(std::slice::from_ref(&parent));
    let (id, first) = fixture.build(&parent).await;
    assert!(
        timeout(
            Duration::from_millis(20),
            fixture.handle.resolve_kind(id, PayloadKind::Earliest),
        )
        .await
        .is_err()
    );
    first.resume.send(false).unwrap();
    assert!(!first.cancelled.await.unwrap());

    let retry = timeout(Duration::from_secs(1), fixture.attempts.recv())
        .await
        .unwrap()
        .unwrap();
    retry.resume.send(true).unwrap();
    assert!(!retry.cancelled.await.unwrap());
    let payload = timeout(
        Duration::from_secs(1),
        fixture.handle.resolve_kind(id, PayloadKind::Earliest),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(
        payload.block().hash(),
        fixture_block(parent.hash(), 2, 2).hash()
    );
    assert!(fixture.attempts.try_recv().is_err());
}

#[tokio::test]
async fn explicit_discard_stops_a_deterministic_build() {
    let parent = fixture_block(B256::ZERO, 1, 1);
    let mut fixture = Fixture::new(std::slice::from_ref(&parent));
    let (id, attempt) = fixture.build(&parent).await;
    let mut result = Box::pin(fixture.handle.resolve_kind(id, PayloadKind::Earliest));
    assert!(futures::poll!(&mut result).is_pending());
    assert!(fixture.controls.discard(id));
    let result = timeout(Duration::from_secs(1), result).await.unwrap();
    assert!(result.is_none_or(|result| result.is_err()));
    fixture.wait_until_removed(id).await;
    attempt.resume.send(true).unwrap();
    assert!(attempt.cancelled.await.unwrap());
}

#[tokio::test]
async fn explicit_discard_rejects_a_held_reply_from_a_completed_build() {
    let parent = fixture_block(B256::ZERO, 1, 1);
    let mut fixture = Fixture::new(std::slice::from_ref(&parent));
    let (id, attempt) = fixture.build(&parent).await;
    let first = fixture.handle.resolve_kind(id, PayloadKind::Earliest);
    let held = fixture.handle.resolve_kind(id, PayloadKind::Earliest);
    fixture.handle.subscribe().await.unwrap();

    attempt.resume.send(true).unwrap();
    assert!(!attempt.cancelled.await.unwrap());
    let payload = timeout(Duration::from_secs(1), first)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        payload.block().hash(),
        fixture_block(parent.hash(), 2, 2).hash()
    );

    assert!(fixture.controls.discard(id));
    fixture.handle.subscribe().await.unwrap();
    let result = timeout(Duration::from_secs(1), held).await.unwrap();
    assert!(matches!(
        result,
        Some(Err(PayloadBuilderError::MissingPayload))
    ));
}

#[tokio::test]
async fn explicit_discard_clears_the_service_cache() {
    let parent = fixture_block(B256::ZERO, 1, 1);
    let mut fixture = Fixture::new(std::slice::from_ref(&parent));
    let (id, attempt) = fixture.build(&parent).await;
    attempt.resume.send(true).unwrap();
    let payload = timeout(
        Duration::from_secs(1),
        fixture.handle.resolve_kind(id, PayloadKind::Earliest),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert!(!attempt.cancelled.await.unwrap());

    assert!(fixture.controls.discard(id));
    fixture.handle.subscribe().await.unwrap();
    let result = fixture.handle.resolve_kind(id, PayloadKind::Earliest).await;
    assert!(
        result.as_ref().is_none_or(Result::is_err),
        "discarded payload {id:?} returned again: {:?} (original hash {:?})",
        result.and_then(Result::ok).map(|p| p.block().hash()),
        payload.block().hash()
    );
}

#[tokio::test]
async fn basic_retry_rejects_an_in_flight_build_from_before_a_reorg() {
    let old_parent = fixture_block(B256::ZERO, 1, 1);
    let new_parent = fixture_block(B256::ZERO, 1, 2);
    let mut fixture = Fixture::new(&[old_parent.clone(), new_parent.clone()]);
    let (old_id, old_attempt) = fixture.build(&old_parent).await;
    let mut old_result = Box::pin(fixture.handle.resolve_kind(old_id, PayloadKind::Earliest));
    assert!(futures::poll!(&mut old_result).is_pending());

    let chain = |block| {
        Arc::new(Chain::new(
            [RecoveredBlock::new_sealed(block, Vec::new())],
            Default::default(),
            Default::default(),
        ))
    };
    fixture
        .events
        .unbounded_send(CanonStateNotification::Reorg {
            old: chain(old_parent),
            new: chain(new_parent.clone()),
        })
        .unwrap();
    let result = timeout(Duration::from_secs(1), old_result).await.unwrap();
    assert!(result.is_none_or(|result| result.is_err()));
    fixture.wait_until_removed(old_id).await;
    old_attempt.resume.send(true).unwrap();
    assert!(old_attempt.cancelled.await.unwrap());

    let (id, attempt) = fixture.build(&new_parent).await;
    assert_ne!(id, old_id);
    attempt.resume.send(true).unwrap();
    let payload = fixture
        .handle
        .resolve_kind(id, PayloadKind::Earliest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        payload.block().hash(),
        fixture_block(new_parent.hash(), 2, 3).hash()
    );
    assert!(!attempt.cancelled.await.unwrap());
}
