use super::*;
use alloy_consensus::{Block, BlockBody, Header};
use alloy_rpc_types_engine::PayloadId;
use reth_basic_payload_builder::MissingPayloadBehaviour;
use reth_optimism_primitives::OpTransactionSigned;
use reth_primitives_traits::{SealedBlock, SealedHeader};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use world_chain_builder::{
    payload_builder_metrics::PayloadBuildMetrics, traits::payload_builder::RevertedPbhJobs,
};
use world_chain_p2p::protocol::handler::{Publisher, PublishingStatus};
use world_chain_primitives::ed25519_dalek::SigningKey;

#[allow(
    dead_code,
    reason = "shared conformance harness includes other signer operations"
)]
#[path = "../../../signer/tests/common/runtime.rs"]
mod runtime;

#[derive(Clone)]
struct Builder {
    payload: OpBuiltPayload,
    empty_builds: Arc<AtomicUsize>,
    build_attempts: Arc<AtomicUsize>,
    fallback_succeeds: bool,
    next_build_succeeds: bool,
}

impl PayloadBuilder for Builder {
    type Attributes = OpPayloadAttrs;
    type BuiltPayload = OpBuiltPayload;

    fn try_build(
        &self,
        _args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> Result<BuildOutcome<Self::BuiltPayload>, PayloadBuilderError> {
        self.build_attempts.fetch_add(1, Ordering::SeqCst);
        if self.next_build_succeeds {
            return Ok(BuildOutcome::Freeze(self.payload.clone()));
        }
        Ok(BuildOutcome::Aborted {
            fees: U256::ZERO,
            cached_reads: Default::default(),
        })
    }

    fn build_empty_payload(
        &self,
        _config: PayloadConfig<Self::Attributes, HeaderForPayload<Self::BuiltPayload>>,
    ) -> Result<Self::BuiltPayload, PayloadBuilderError> {
        self.empty_builds.fetch_add(1, Ordering::SeqCst);
        if self.fallback_succeeds {
            Ok(self.payload.clone())
        } else {
            Err(PayloadBuilderError::other(std::io::Error::other(
                "fallback unavailable",
            )))
        }
    }

    fn on_missing_payload(
        &self,
        _args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> MissingPayloadBehaviour<Self::BuiltPayload> {
        MissingPayloadBehaviour::RaceEmptyPayload
    }
}

impl FlashblockPayloadBuilder for Builder {
    fn payload_build_metrics(&self) -> Arc<PayloadBuildMetrics> {
        Arc::new(PayloadBuildMetrics::default())
    }

    fn basic_pbh_jobs(&self) -> RevertedPbhJobs {
        RevertedPbhJobs::default()
    }

    fn try_build_with_precommit(
        &self,
        args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
        _committed: Option<&Self::BuiltPayload>,
        _reverted_pbh: &RevertedPbhTransactions,
    ) -> Result<
        (
            BuildOutcome<Self::BuiltPayload>,
            Option<FlashblockAccessList>,
        ),
        PayloadBuilderError,
    > {
        Ok((self.try_build(args)?, None))
    }
}

fn job(handle: FlashblocksHandle) -> FlashblocksPayloadJob<Builder> {
    let id = PayloadId::new([1; 8]);
    let parent_header = Arc::new(SealedHeader::seal_slow(Header::default()));
    let block = SealedBlock::seal_slow(Block {
        header: Header {
            parent_hash: parent_header.hash(),
            number: 1,
            timestamp: 1,
            ..Default::default()
        },
        body: BlockBody::<OpTransactionSigned>::default(),
    });
    let payload = OpBuiltPayload::new(id, Arc::new(block), U256::ZERO, None);
    let authorization = Authorization::new(
        id,
        1,
        &SigningKey::from_bytes(&[7; 32]),
        handle.publisher_key().expect("publisher"),
    );
    let until = tokio::time::Instant::now() + Duration::from_secs(60);
    let lease = handle
        .start_publishing_until(authorization, until)
        .expect("publishing intent");
    let (pending_block, _) = tokio::sync::watch::channel(None);
    let coordinator = FlashblocksExecutionCoordinator::new(handle.clone(), pending_block);
    let config = PayloadConfig::new(
        parent_header,
        OpPayloadAttrs::from(alloy_rpc_types_engine::PayloadAttributes {
            timestamp: 1,
            ..Default::default()
        }),
        id,
    );
    FlashblocksPayloadJob {
        pending_prefix: None,
        prefix_wait_until: None,
        pending_grant: None,
        pending_publication: None,
        publishing_clearance: None,
        _publishing_lease: Some(lease),
        config,
        executor: Runtime::test(),
        best_payload: (PayloadState::Best(payload.clone()), None),
        committed_payload: CommittedPayloadState::Empty,
        pending_block: None,
        payload_task_guard: PayloadTaskGuard::new(1),
        reverted_pbh: Default::default(),
        fallback_build_slot: Arc::new(Semaphore::new(1)),
        cached_reads: None,
        execution_cache: None,
        state_root_handle: None,
        leases: vec![],
        builder: Builder {
            payload,
            empty_builds: Arc::new(AtomicUsize::new(0)),
            build_attempts: Arc::new(AtomicUsize::new(0)),
            fallback_succeeds: false,
            next_build_succeeds: false,
        },
        authorization: Some(authorization),
        deadline: Box::pin(tokio::time::sleep_until(until)),
        flashblock_deadline: Box::pin(tokio::time::sleep_until(
            tokio::time::Instant::now() - Duration::from_secs(1),
        )),
        publication_due: false,
        flashblock_interval: Duration::from_millis(200),
        recommit_interval: tokio::time::interval_at(until, Duration::from_secs(60)),
        p2p_handler: handle,
        flashblocks_state: coordinator,
        block_index: 0,
    }
}

#[tokio::test]
async fn a_frame_received_after_job_creation_starts_bounded_catch_up() {
    use world_chain_primitives::primitives::ExecutionPayloadBaseV1;

    let builder_key = SigningKey::from_bytes(&[8; 32]);
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(builder_key.clone()),
    );
    let mut job = job(handle.clone());
    job.flashblock_deadline
        .as_mut()
        .reset(Instant::now() + Duration::from_secs(1));
    assert!(futures::poll!(&mut job).is_pending());
    assert!(job.pending_prefix.is_none());
    let authorization = job.authorization.unwrap();
    let mut flashblock = FlashblocksPayloadV1 {
        payload_id: job.config.payload_id(),
        base: Some(ExecutionPayloadBaseV1 {
            parent_hash: job.config.parent_header.hash(),
            timestamp: authorization.timestamp,
            ..Default::default()
        }),
        ..Default::default()
    };
    flashblock.diff.block_hash = B256::repeat_byte(3);
    handle
        .publish_new(AuthorizedPayload::new(
            &builder_key,
            authorization,
            flashblock,
        ))
        .unwrap();

    assert!(futures::poll!(&mut job).is_pending());
    assert!(job.pending_prefix.is_some());
    let until = job.prefix_wait_until.unwrap();
    assert!(until <= job.deadline.deadline());
    assert!(job.refresh_prefix_catchup());
    assert_eq!(job.prefix_wait_until, Some(until));
}

#[tokio::test]
async fn resolving_a_handover_prefers_the_caught_up_prefix() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    let fallback_hash = job.builder.payload.block().hash();
    let prefix = OpBuiltPayload::new(
        job.config.payload_id(),
        Arc::new(SealedBlock::seal_slow(Block {
            header: Header {
                parent_hash: job.config.parent_header.hash(),
                number: 1,
                timestamp: 1,
                extra_data: vec![1].into(),
                ..Default::default()
            },
            body: BlockBody::<OpTransactionSigned>::default(),
        })),
        U256::ZERO,
        None,
    );
    let expected_hash = prefix.block().hash();
    assert_ne!(expected_hash, fallback_hash);
    let (built, waiting) = oneshot::channel();
    job.pending_prefix = Some(async move { Ok(waiting.await.ok()) }.boxed());

    let (mut resolve, _) = job.resolve_kind(PayloadKind::Earliest);
    assert!(futures::poll!(&mut resolve).is_pending());
    built.send((prefix, 2, None)).unwrap();
    assert_eq!(resolve.await.unwrap().block().hash(), expected_hash);
}

#[tokio::test]
async fn resolution_falls_back_to_execution_after_the_prefix_grace() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    job.flashblock_interval = Duration::from_millis(20);
    job.pending_prefix = Some(futures::future::pending().boxed());
    let expected_hash = job.builder.payload.block().hash();
    let before = Instant::now();

    let (mut resolve, _) = job.resolve_kind(PayloadKind::Earliest);
    assert!(futures::poll!(&mut resolve).is_pending());
    let result = timeout_at(before + Duration::from_secs(1), resolve)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.block().hash(), expected_hash);
    assert!(before.elapsed() >= job.flashblock_interval);
}

#[tokio::test]
async fn publication_resumes_from_the_executed_prefix_after_catch_up() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    let ready_interval = job.flashblock_deadline.deadline();
    assert!(ready_interval < Instant::now());
    let prefix = job.builder.payload.clone();
    let expected_hash = prefix.block().hash();
    let (built, waiting) = oneshot::channel();
    job.pending_prefix = Some(async move { Ok(waiting.await.ok()) }.boxed());
    assert!(futures::poll!(&mut job).is_pending());
    assert!(job.committed_payload.is_empty());
    built.send((prefix, 2, None)).unwrap();
    assert!(futures::poll!(&mut job).is_pending());
    assert_eq!(job.block_index, 2);
    assert_eq!(job.committed_payload.block_hash(), Some(expected_hash));
    assert!(job.pending_prefix.is_none());
    assert_eq!(job.flashblock_deadline.deadline(), ready_interval);
    assert!(job.publication_due);
}

#[tokio::test]
async fn an_aborted_continuation_can_rebuild_from_the_caught_up_prefix() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    let prefix = job.builder.payload.clone();
    let expected_hash = prefix.block().hash();
    job.flashblock_deadline
        .as_mut()
        .reset(Instant::now() + Duration::from_secs(5));
    job.pending_prefix = Some(async move { Ok(Some((prefix, 2, None))) }.boxed());

    timeout_at(Instant::now() + Duration::from_secs(1), async {
        loop {
            assert!(futures::poll!(&mut job).is_pending());
            if job.pending_block.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first continuation must finish");

    assert_eq!(job.builder.build_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(job.committed_payload.block_hash(), Some(expected_hash));
    assert_eq!(job.block_index, 2);
    job.recommit_interval.reset_immediately();
    timeout_at(Instant::now() + Duration::from_secs(1), async {
        while job.builder.build_attempts.load(Ordering::SeqCst) < 2 {
            assert!(futures::poll!(&mut job).is_pending());
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recommit must retry the aborted continuation");

    assert_eq!(job.committed_payload.block_hash(), Some(expected_hash));
    assert_eq!(job.block_index, 2);
}

#[tokio::test]
async fn a_ready_interval_retries_an_idle_continuation_without_consuming_publication() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    job.flashblock_interval = Duration::from_secs(5);
    job.recommit_interval = tokio::time::interval_at(
        Instant::now() + Duration::from_secs(20),
        Duration::from_secs(20),
    );
    let prefix = job.builder.payload.clone();
    let expected_hash = prefix.block().hash();
    job.pending_prefix = Some(async move { Ok(Some((prefix, 2, None))) }.boxed());

    timeout_at(Instant::now() + Duration::from_secs(1), async {
        while job.builder.build_attempts.load(Ordering::SeqCst) < 2 {
            assert!(futures::poll!(&mut job).is_pending());
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ready interval must retry without waiting for recommit");

    assert_eq!(job.committed_payload.block_hash(), Some(expected_hash));
    assert_eq!(job.block_index, 2);
    assert!(job.publication_due);
    assert!(job.flashblock_deadline.deadline() > Instant::now());
}

#[tokio::test]
async fn derived_flashblock_build_survives_a_timed_out_get_payload() {
    check_derived_flashblock_retry(false).await;
}

#[tokio::test]
async fn derived_flashblock_retries_a_failed_attempt_after_get_payload_times_out() {
    check_derived_flashblock_retry(true).await;
}

async fn check_derived_flashblock_retry(first_fails: bool) {
    use crate::derived_retry::{DerivedPayloadControls, DerivedPayloadGenerator};
    use reth_optimism_node::OpEngineTypes;
    use reth_optimism_primitives::OpPrimitives;
    use reth_payload_builder::{BuildNewPayload, PayloadBuilderService, PayloadJobGenerator};
    use reth_provider::CanonStateNotification;
    use std::sync::Mutex;

    struct Fixture(Mutex<Option<FlashblocksPayloadJob<Builder>>>);

    impl PayloadJobGenerator for Fixture {
        type Job = FlashblocksPayloadJob<Builder>;

        fn new_payload_job(
            &self,
            input: BuildNewPayload<OpPayloadAttrs>,
            id: PayloadId,
        ) -> Result<Self::Job, PayloadBuilderError> {
            let mut job = self.0.lock().unwrap().take().unwrap();
            job.config.attributes = input.attributes;
            job.config.payload_id = id;
            Ok(job)
        }
    }

    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    job.authorization = None;
    job.best_payload = (PayloadState::Missing, None);
    job.builder.next_build_succeeds = first_fails;
    let cancel = CancelOnDrop::default();
    let (built, receiver) = oneshot::channel();
    let (_access_list, access_list_receiver) = oneshot::channel();
    job.pending_block = Some(FlashblocksPendingPayload::new(
        cancel.clone(),
        receiver,
        access_list_receiver,
    ));

    let parent = job.config.parent_header.hash();
    let payload = job.builder.payload.clone();
    let mut attributes = job.config.attributes.clone();
    attributes.0.no_tx_pool = Some(true);
    let generator = DerivedPayloadGenerator::new(
        Fixture(Mutex::new(Some(job))),
        Duration::from_secs(2),
        Duration::from_millis(30),
        DerivedPayloadControls::default(),
    );
    let (service, handle) = PayloadBuilderService::<_, _, OpEngineTypes>::new(
        generator,
        futures::stream::pending::<CanonStateNotification<OpPrimitives>>(),
    );
    let service = tokio::spawn(service);
    let id = handle
        .send_new_payload(BuildNewPayload {
            attributes,
            parent_hash: parent,
            resources: Default::default(),
        })
        .await
        .unwrap()
        .unwrap();
    let first = tokio::time::timeout(
        Duration::from_millis(20),
        handle.resolve_kind(id, PayloadKind::Earliest),
    )
    .await;
    assert!(first.is_err());
    assert!(!cancel.is_cancelled());

    let retry = handle.resolve_kind(id, PayloadKind::Earliest);
    let first_result = if first_fails {
        Err(PayloadBuilderError::other(std::io::Error::other(
            "injected build attempt failure",
        )))
    } else {
        Ok(BuildOutcome::Freeze(payload.clone()))
    };
    built.send(first_result).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), retry)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .block()
            .hash(),
        payload.block().hash()
    );
    service.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn earliest_resolution_uses_completed_execution_before_first_publication() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    assert!(job.authorization.is_some());
    assert!(job.committed_payload.is_empty());
    let (resolved, _) = job.resolve_kind(PayloadKind::Earliest);
    assert_eq!(
        resolved.await.unwrap().block().hash(),
        job.builder.payload.block().hash()
    );
    assert_eq!(job.builder.empty_builds.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn earliest_resolution_can_return_fallback_while_selection_is_busy() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    job.best_payload = (PayloadState::Missing, None);
    job.builder.fallback_succeeds = true;
    let cancel = CancelOnDrop::default();
    let (_outcome_tx, outcome_rx) = oneshot::channel();
    let (_access_tx, access_rx) = oneshot::channel();
    job.pending_block = Some(FlashblocksPendingPayload::new(
        cancel.clone(),
        outcome_rx,
        access_rx,
    ));

    let (resolved, _) = job.resolve_kind(PayloadKind::Earliest);
    assert!(!cancel.is_interrupted());
    let payload = tokio::time::timeout(Duration::from_secs(2), resolved)
        .await
        .expect("fallback must not wait on the running selection")
        .unwrap();
    assert_eq!(payload.block().hash(), job.builder.payload.block().hash());
    assert_eq!(job.builder.empty_builds.load(Ordering::SeqCst), 1);
    assert!(cancel.is_cancelled());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_error_leaves_primary_resolution_available() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    job.best_payload = (PayloadState::Missing, None);
    let (outcome_tx, outcome_rx) = oneshot::channel();
    let (_access_tx, access_rx) = oneshot::channel();
    job.pending_block = Some(FlashblocksPendingPayload::new(
        CancelOnDrop::default(),
        outcome_rx,
        access_rx,
    ));

    let (mut resolved, _) = job.resolve_kind(PayloadKind::Earliest);
    assert!(
        tokio::time::timeout(
            MAX_SEALING_GRACE + Duration::from_millis(100),
            &mut resolved
        )
        .await
        .is_err()
    );
    let permit = tokio::time::timeout(Duration::from_secs(2), job.fallback_build_slot.acquire())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.builder.empty_builds.load(Ordering::SeqCst), 1);
    assert!(futures::poll!(&mut resolved).is_pending());
    outcome_tx
        .send(Ok(BuildOutcome::Freeze(job.builder.payload.clone())))
        .unwrap();
    assert_eq!(
        resolved.await.unwrap().block().hash(),
        job.builder.payload.block().hash()
    );
    drop(permit);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deterministic_resolution_waits_for_the_original_build() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    job.config.attributes.0.no_tx_pool = Some(true);
    job.best_payload = (PayloadState::Missing, None);
    let cancel = CancelOnDrop::default();
    let (outcome_tx, outcome_rx) = oneshot::channel();
    let (_access_tx, access_rx) = oneshot::channel();
    job.pending_block = Some(FlashblocksPendingPayload::new(
        cancel.clone(),
        outcome_rx,
        access_rx,
    ));

    let (mut resolved, _) = job.resolve_kind(PayloadKind::Earliest);
    assert!(futures::poll!(&mut resolved).is_pending());
    assert!(!cancel.is_interrupted());
    outcome_tx
        .send(Ok(BuildOutcome::Freeze(job.builder.payload.clone())))
        .unwrap();
    assert_eq!(
        resolved.await.unwrap().block().hash(),
        job.builder.payload.block().hash()
    );
    assert_eq!(job.builder.empty_builds.load(Ordering::SeqCst), 0);
}

fn remote_handle(harness: &runtime::Harness, denied: bool) -> FlashblocksHandle {
    let mut config = harness.ed25519(false, "publisher");
    if denied {
        config.key_id = B256::repeat_byte(0xff);
    }
    FlashblocksHandle::with_publisher(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(Publisher::Remote(
            world_chain_signer::PublicationSigner::new(config).expect("remote publisher"),
        )),
        Default::default(),
        None,
    )
}

struct HeldSignature(Arc<AtomicBool>);
impl Future for HeldSignature {
    type Output = Result<AuthorizedPayload<FlashblocksPayloadV1>, FlashblocksP2PError>;
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Pending
    }
}
impl Drop for HeldSignature {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn hold_signature(job: &mut FlashblocksPayloadJob<Builder>) -> Arc<AtomicBool> {
    let cancelled = Arc::new(AtomicBool::new(false));
    job.pending_publication = Some(PendingPublication {
        signing: Box::pin(HeldSignature(cancelled.clone())),
        payload: job.builder.payload.clone(),
        access_list: None,
    });
    cancelled
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_grants_preserve_execution_and_cancel_with_the_job() {
    for action in ["resolve", "deadline", "drop"] {
        let handle = FlashblocksHandle::new(
            SigningKey::from_bytes(&[7; 32]).verifying_key(),
            Some(SigningKey::from_bytes(&[8; 32])),
        );
        let mut job = job(handle);
        job.authorization = None;
        job._publishing_lease.take();
        let cancelled = Arc::new(AtomicBool::new(false));
        let guard = HeldSignature(cancelled.clone());
        job.pending_grant = Some(Box::pin(async move {
            let _guard = guard;
            futures::future::pending().await
        }));
        assert!(futures::poll!(&mut job).is_pending());
        assert!(job.best_payload.0.payload().is_some());
        assert!(job.committed_payload.is_empty());
        assert_eq!(
            job.block_index, 0,
            "waiting for a grant must not skip Flashblock zero"
        );
        match action {
            "resolve" => {
                let (result, _) = job.resolve_kind(PayloadKind::Earliest);
                assert_eq!(
                    result
                        .await
                        .expect("execution remains available")
                        .block()
                        .hash(),
                    job.builder.payload.block().hash()
                );
            }
            "deadline" => {
                job.deadline
                    .as_mut()
                    .reset(tokio::time::Instant::now() - Duration::from_secs(1));
                assert!(matches!(futures::poll!(&mut job), Poll::Ready(Ok(()))));
            }
            "drop" => drop(job),
            _ => unreachable!(),
        }
        assert!(
            cancelled.load(Ordering::SeqCst),
            "{action} must cancel the grant future"
        );
    }
}

async fn clearance(job: &FlashblocksPayloadJob<Builder>) -> Result<(), FlashblocksP2PError> {
    tokio::time::timeout_at(
        runtime::deadline(),
        job.p2p_handler
            .await_authorized_clearance(job.authorization.expect("grant")),
    )
    .await
    .expect("bounded control signing")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_handover_preserves_the_execution_job_and_inflight_build() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    let (_outcome_tx, outcome_rx) = oneshot::channel();
    let (_access_tx, access_rx) = oneshot::channel();
    job.pending_block = Some(FlashblocksPendingPayload::new(
        CancelOnDrop::default(),
        outcome_rx,
        access_rx,
    ));
    job.p2p_handler
        .stop_publishing()
        .expect("peer handover fences publication");
    assert!(futures::poll!(&mut job).is_pending());
    assert!(job.authorization.is_none());
    assert!(
        job.pending_block.is_some(),
        "handover must not cancel execution work"
    );
    let (result, _) = job.resolve_kind(PayloadKind::Earliest);
    assert_eq!(
        result
            .await
            .expect("execution payload remains resolvable")
            .block()
            .hash(),
        job.builder.payload.block().hash()
    );
    assert_eq!(job.builder.empty_builds.load(Ordering::SeqCst), 0);
    assert!(job.flashblocks_state.snapshot().latest_payload.is_none());
}

#[derive(Default)]
struct WakeCounter {
    count: AtomicUsize,
    notified: tokio::sync::Notify,
}

impl futures::task::ArcWake for WakeCounter {
    fn wake_by_ref(waker: &Arc<Self>) {
        waker.count.fetch_add(1, Ordering::SeqCst);
        waker.notified.notify_one();
    }
}

fn waiting_job() -> FlashblocksPayloadJob<Builder> {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let job = job(handle);
    job.p2p_handler.state.lock().publishing_status.send_replace(
        PublishingStatus::WaitingToPublish {
            authorization: job.authorization.expect("grant"),
            active_publishers: vec![],
        },
    );
    job
}

#[tokio::test]
async fn publication_ticks_keep_the_build_for_the_unchanged_prefix() {
    let handle = FlashblocksHandle::new(
        SigningKey::from_bytes(&[7; 32]).verifying_key(),
        Some(SigningKey::from_bytes(&[8; 32])),
    );
    let mut job = job(handle);
    job.publish_payload(
        &job.builder.payload,
        None,
        &None,
        job.authorization.expect("grant"),
    )
    .expect("publish the initial prefix");
    job.committed_payload = CommittedPayloadState::from(job.best_payload.clone());
    job.block_index = 1;
    let committed = job.builder.payload.block().hash();
    let (built_tx, built_rx) = oneshot::channel();
    let (access_tx, access_rx) = oneshot::channel();
    drop(access_tx);
    let cancel = CancelOnDrop::default();
    job.pending_block = Some(FlashblocksPendingPayload::new(
        cancel.clone(),
        built_rx,
        access_rx,
    ));

    let mut cx = Context::from_waker(std::task::Waker::noop());
    for _ in 0..3 {
        job.flashblock_deadline
            .as_mut()
            .reset(tokio::time::Instant::now() - Duration::from_secs(1));
        assert!(Pin::new(&mut job).poll(&mut cx).is_pending());
        assert!(!cancel.is_cancelled());
        assert_eq!(job.block_index, 1);
    }

    let block = SealedBlock::seal_slow(Block {
        header: Header {
            parent_hash: job.config.parent_header.hash(),
            number: 1,
            timestamp: 1,
            extra_data: vec![1].into(),
            ..Default::default()
        },
        body: Default::default(),
    });
    let updated = block.hash();
    assert_ne!(committed, updated);
    let payload = OpBuiltPayload::new(job.config.payload_id(), Arc::new(block), U256::ZERO, None);
    assert!(
        built_tx
            .send(Ok(BuildOutcome::Better {
                payload,
                cached_reads: Default::default(),
            }))
            .is_ok()
    );
    job.flashblock_deadline
        .as_mut()
        .reset(tokio::time::Instant::now() - Duration::from_secs(1));
    assert!(Pin::new(&mut job).poll(&mut cx).is_pending());
    assert_eq!(
        job.best_payload.0.payload().unwrap().block().hash(),
        updated
    );
    job.flashblock_deadline
        .as_mut()
        .reset(tokio::time::Instant::now() - Duration::from_secs(1));
    assert!(Pin::new(&mut job).poll(&mut cx).is_pending());
    assert_eq!(
        job.committed_payload.payload().unwrap().block().hash(),
        updated
    );
    assert_eq!(job.block_index, 2);
}

#[tokio::test]
async fn completed_build_wakes_overdue_publication() {
    let mut job = waiting_job();
    job.p2p_handler
        .state
        .lock()
        .publishing_status
        .send_replace(PublishingStatus::Publishing {
            authorization: job.authorization.expect("grant"),
        });
    job.best_payload = (PayloadState::Missing, None);
    let elapsed = tokio::time::Instant::now() - Duration::from_secs(1);
    job.recommit_interval = tokio::time::interval_at(elapsed, Duration::from_secs(60));

    let (built_tx, built_rx) = oneshot::channel();
    let (access_tx, access_rx) = oneshot::channel();
    drop(access_tx);
    assert!(
        built_tx
            .send(Ok(BuildOutcome::Better {
                payload: job.builder.payload.clone(),
                cached_reads: Default::default(),
            }))
            .is_ok()
    );
    job.pending_block = Some(FlashblocksPendingPayload::new(
        CancelOnDrop::default(),
        built_rx,
        access_rx,
    ));

    let wakes = Arc::new(WakeCounter::default());
    let waker = futures::task::waker(wakes.clone());
    assert!(
        Pin::new(&mut job)
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert!(job.pending_block.is_none());
    assert_eq!(job.block_index, 0);
    tokio::time::timeout(Duration::from_secs(1), wakes.notified.notified())
        .await
        .expect("completed build must wake overdue publication");

    assert!(
        Pin::new(&mut job)
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert_eq!(job.block_index, 1);
    assert!(job.flashblocks_state.snapshot().latest_payload.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_clearance_retains_its_wakeup_registration() {
    let mut job = waiting_job();
    job.flashblock_deadline
        .as_mut()
        .reset(tokio::time::Instant::now() + Duration::from_secs(60));
    let wakes = Arc::new(WakeCounter::default());
    let waker = futures::task::waker(wakes.clone());
    assert!(
        Pin::new(&mut job)
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert!(job.publishing_clearance.is_some());
    assert_eq!(wakes.count.load(Ordering::SeqCst), 0);
    job.p2p_handler
        .state
        .lock()
        .publishing_status
        .send_replace(PublishingStatus::Publishing {
            authorization: job.authorization.expect("grant"),
        });
    assert!(
        wakes.count.load(Ordering::SeqCst) > 0,
        "clearance must wake the job without another build or recommit tick"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_interval_is_armed_while_clearance_is_pending() {
    let mut job = waiting_job();
    job.flashblock_deadline
        .as_mut()
        .reset(tokio::time::Instant::now() + Duration::from_millis(10));
    let wakes = Arc::new(WakeCounter::default());
    let waker = futures::task::waker(wakes.clone());
    assert!(
        Pin::new(&mut job)
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    tokio::time::timeout(Duration::from_secs(1), wakes.notified.notified())
        .await
        .expect("publication timer must wake the job even before clearance");
    assert!(job.publishing_clearance.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the reviewed disposable mTLS signer harness"]
async fn remote_job_resolution_while_clearance_is_pending_preserves_completed_execution() {
    let harness = runtime::Harness::start().await;
    for committed_prefix in [false, true] {
        let mut job = job(remote_handle(&harness, false));
        clearance(&job).await.expect("initial remote clearance");
        if committed_prefix {
            let earlier = SealedBlock::seal_slow(Block {
                header: Header {
                    number: 1,
                    timestamp: 1,
                    state_root: B256::repeat_byte(9),
                    ..Default::default()
                },
                body: BlockBody::<OpTransactionSigned>::default(),
            });
            job.committed_payload = CommittedPayloadState::Best {
                payload: OpBuiltPayload::new(
                    job.builder.payload.id(),
                    Arc::new(earlier),
                    U256::ZERO,
                    None,
                ),
                access_list: None,
            };
        }
        let committed_hash = job.committed_payload.block_hash();
        let (_outcome_tx, outcome_rx) = oneshot::channel();
        let (_access_tx, access_rx) = oneshot::channel();
        job.pending_block = Some(FlashblocksPendingPayload::new(
            CancelOnDrop::default(),
            outcome_rx,
            access_rx,
        ));
        job.p2p_handler.state.lock().publishing_status.send_replace(
            PublishingStatus::WaitingToPublish {
                authorization: job.authorization.expect("grant"),
                active_publishers: vec![],
            },
        );
        assert!(futures::poll!(&mut job).is_pending());
        assert!(job.publishing_clearance.is_some());
        assert!(job.pending_publication.is_none());
        assert!(job.authorization.is_some());

        let (resolved, keep) = job.resolve_kind(PayloadKind::Earliest);
        let payload = resolved
            .now_or_never()
            .expect("completed execution must not wait for another build")
            .expect("completed execution remains available before publication clearance");
        assert_eq!(keep, KeepPayloadJobAlive::No);
        assert_eq!(payload.block().hash(), job.builder.payload.block().hash());
        assert_ne!(Some(payload.block().hash()), committed_hash);
        assert_eq!(job.committed_payload.block_hash(), committed_hash);
        assert_eq!(job.builder.empty_builds.load(Ordering::SeqCst), 0);
        assert!(job.publishing_clearance.is_none());
        assert!(job._publishing_lease.is_none());
        assert!(job.flashblocks_state.snapshot().latest_payload.is_none());
        assert!(matches!(
            job.p2p_handler.publishing_status(),
            PublishingStatus::NotPublishing { .. }
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the reviewed disposable mTLS signer harness"]
async fn remote_job_resolution_returns_execution_payload_and_cancels_publication() {
    let harness = runtime::Harness::start().await;
    let mut job = job(remote_handle(&harness, false));
    clearance(&job).await.expect("remote clearance");
    let cancelled = hold_signature(&mut job);
    let (resolved, keep) = job.resolve_kind(PayloadKind::WaitForPending);
    assert_eq!(keep, KeepPayloadJobAlive::No);
    assert_eq!(
        resolved
            .await
            .expect("built block does not need publication signature")
            .block()
            .hash(),
        job.builder.payload.block().hash()
    );
    assert!(cancelled.load(Ordering::SeqCst));
    assert_eq!(job.builder.empty_builds.load(Ordering::SeqCst), 0);
    assert!(job.flashblocks_state.snapshot().latest_payload.is_none());
    assert!(matches!(
        job.p2p_handler.publishing_status(),
        PublishingStatus::NotPublishing { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the reviewed disposable mTLS signer harness"]
async fn remote_job_publication_denial_keeps_execution_payload_available() {
    let harness = runtime::Harness::start().await;
    let mut job = job(remote_handle(&harness, true));
    assert!(clearance(&job).await.is_err());
    assert!(futures::poll!(&mut job).is_pending());
    assert!(job.authorization.is_none());
    let (resolved, _) = job.resolve_kind(PayloadKind::Earliest);
    assert_eq!(
        resolved
            .await
            .expect("publication denial does not invalidate execution")
            .block()
            .hash(),
        job.builder.payload.block().hash()
    );
    assert_eq!(job.builder.empty_builds.load(Ordering::SeqCst), 0);
    assert!(job.flashblocks_state.snapshot().latest_payload.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the reviewed disposable mTLS signer harness"]
async fn remote_job_resolution_selects_the_newer_built_payload_over_its_committed_prefix() {
    let harness = runtime::Harness::start().await;
    let mut job = job(remote_handle(&harness, false));
    clearance(&job).await.expect("remote clearance");
    let earlier = SealedBlock::seal_slow(Block {
        header: Header {
            number: 1,
            timestamp: 1,
            state_root: B256::repeat_byte(9),
            ..Default::default()
        },
        body: BlockBody::<OpTransactionSigned>::default(),
    });
    job.committed_payload = CommittedPayloadState::Best {
        payload: OpBuiltPayload::new(
            job.builder.payload.id(),
            Arc::new(earlier),
            U256::ZERO,
            None,
        ),
        access_list: None,
    };
    let cancelled = hold_signature(&mut job);
    let (resolved, _) = job.resolve_kind(PayloadKind::Earliest);
    let payload = resolved.await.expect("latest completed execution");
    assert_eq!(payload.block().hash(), job.builder.payload.block().hash());
    assert_ne!(
        Some(payload.block().hash()),
        job.committed_payload.block_hash()
    );
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(job.flashblocks_state.snapshot().latest_payload.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the reviewed disposable mTLS signer harness"]
async fn remote_job_deadline_cancels_signing_without_publishing_expired_results() {
    let harness = runtime::Harness::start().await;
    let mut job = job(remote_handle(&harness, false));
    clearance(&job).await.expect("remote clearance");
    let cancelled = Arc::new(AtomicBool::new(false));
    let guard = HeldSignature(cancelled.clone());
    let authorization = job.authorization.expect("grant");
    let signed = AuthorizedPayload::new(
        &SigningKey::from_bytes(&[8; 32]),
        authorization,
        FlashblocksPayloadV1 {
            payload_id: authorization.payload_id,
            ..Default::default()
        },
    );
    job.pending_publication = Some(PendingPublication {
        signing: Box::pin(async move {
            let _guard = guard;
            Ok(signed)
        }),
        payload: job.builder.payload.clone(),
        access_list: None,
    });
    job.deadline
        .as_mut()
        .reset(tokio::time::Instant::now() - Duration::from_secs(1));
    assert!(matches!(futures::poll!(&mut job), Poll::Ready(Ok(()))));
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(job.flashblocks_state.snapshot().latest_payload.is_none());
    assert!(matches!(
        job.p2p_handler.publishing_status(),
        PublishingStatus::NotPublishing { .. }
    ));
}
