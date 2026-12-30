use std::time::Duration;

use ed25519_dalek::SigningKey;
use reth_basic_payload_builder::{BasicPayloadJobGenerator, BasicPayloadJobGeneratorConfig};
use reth_node_api::{FullNodeTypes, NodeTypes, PayloadTypes};
use reth_node_builder::{
    BuilderContext,
    components::{PayloadBuilderBuilder, PayloadServiceBuilder},
};
use reth_optimism_node::{OpBuiltPayload, OpEngineTypes, OpNodeTypes, payload::OpPayloadAttrs};
use reth_payload_builder::{PayloadBuilderHandle, PayloadBuilderService};
use reth_provider::{
    CanonStateSubscriptions, ChainSpecProvider, DatabaseProviderFactory, HeaderProvider,
    StateProviderFactory,
};
use reth_transaction_pool::TransactionPool;
use world_chain_builder::{
    signing_deadline::SigningDeadlines, traits::payload_builder::FlashblockPayloadBuilder,
};
use world_chain_chainspec::WorldChainSpec;
use world_chain_p2p::protocol::handler::FlashblocksHandle;
use world_chain_payload::{
    derived_retry::{DerivedPayloadControls, DerivedPayloadGenerator},
    generator::{FlashblocksJobGeneratorConfig, FlashblocksPayloadJobGenerator},
};
use world_chain_validator::coordinator::FlashblocksExecutionCoordinator;

/// Basic payload service builder that spawns a [`BasicPayloadJobGenerator`]
#[derive(Debug)]
pub struct FlashblocksPayloadServiceBuilder<PB> {
    pb: PB,
    p2p_handler: Option<FlashblocksHandle>,
    flashblocks_state: Option<FlashblocksExecutionCoordinator>,
    override_authorizer_sk: Option<SigningKey>,
    force_publish: bool,
    interval: Duration,
    recommitment_interval: Duration,
    signing_deadlines: Option<SigningDeadlines>,
    grant_signer: Option<world_chain_signer::GrantSigner>,
    derived_payloads: DerivedPayloadControls,
}

impl<PB> FlashblocksPayloadServiceBuilder<PB> {
    /// Create a new [`FlashblocksPayloadServiceBuilder`].
    pub fn new(
        pb: PB,
        p2p_handler: Option<FlashblocksHandle>,
        flashblocks_state: Option<FlashblocksExecutionCoordinator>,
        override_authorizer_sk: Option<SigningKey>,
        force_publish: bool,
        interval: Duration,
        recommitment_interval: Duration,
    ) -> Self {
        Self {
            pb,
            p2p_handler,
            flashblocks_state,
            override_authorizer_sk,
            force_publish,
            interval,
            recommitment_interval,
            signing_deadlines: None,
            grant_signer: None,
            derived_payloads: DerivedPayloadControls::default(),
        }
    }

    pub fn with_signing_deadlines(mut self, deadlines: Option<SigningDeadlines>) -> Self {
        self.signing_deadlines = deadlines;
        self
    }

    pub fn with_grant_signer(mut self, signer: Option<world_chain_signer::GrantSigner>) -> Self {
        self.grant_signer = signer;
        self
    }

    pub(crate) fn with_derived_payloads(mut self, controls: DerivedPayloadControls) -> Self {
        self.derived_payloads = controls;
        self
    }
}

impl<Node, Pool, PB, EvmConfig> PayloadServiceBuilder<Node, Pool, EvmConfig>
    for FlashblocksPayloadServiceBuilder<PB>
where
    Node: FullNodeTypes<Types: OpNodeTypes<Payload = OpEngineTypes>>,
    Node::Provider: StateProviderFactory
        + ChainSpecProvider<ChainSpec = WorldChainSpec>
        + HeaderProvider<Header = alloy_consensus::Header>
        + Clone
        + DatabaseProviderFactory<Provider: HeaderProvider<Header = alloy_consensus::Header>>,
    Node::Types: NodeTypes<
            ChainSpec = WorldChainSpec,
            Payload: PayloadTypes<
                BuiltPayload = OpBuiltPayload,
                PayloadAttributes = OpPayloadAttrs,
            >,
        >,
    Pool: TransactionPool,
    EvmConfig: Send,
    PB: PayloadBuilderBuilder<Node, Pool, EvmConfig>,
    PB::PayloadBuilder: FlashblockPayloadBuilder,
{
    async fn spawn_payload_builder_service(
        self,
        ctx: &BuilderContext<Node>,
        pool: Pool,
        evm_config: EvmConfig,
    ) -> eyre::Result<PayloadBuilderHandle<<Node::Types as NodeTypes>::Payload>> {
        let payload_builder = self.pb.build_payload_builder(ctx, pool, evm_config).await?;

        let conf = ctx.config().builder.clone();

        let payload_job_config = FlashblocksJobGeneratorConfig::default()
            .interval(self.interval)
            .recommitment_interval(self.recommitment_interval)
            .deadline(conf.deadline)
            .max_payload_tasks(conf.max_payload_tasks);

        if let (Some(p2p_handler), Some(flashblocks_state)) =
            (self.p2p_handler, self.flashblocks_state)
        {
            // flashblocks enabled
            let payload_generator = FlashblocksPayloadJobGenerator::with_builder(
                ctx.provider().clone(),
                ctx.task_executor().clone(),
                payload_job_config,
                payload_builder,
                p2p_handler,
                self.override_authorizer_sk,
                self.force_publish,
                flashblocks_state.clone(),
            )
            .with_signing_deadlines(self.signing_deadlines)
            .with_grant_signer(self.grant_signer);

            let (payload_service, payload_service_handle) = PayloadBuilderService::new(
                DerivedPayloadGenerator::new(
                    payload_generator,
                    conf.deadline,
                    self.recommitment_interval,
                    self.derived_payloads,
                ),
                ctx.provider().canonical_state_stream(),
            );

            let payload_events = payload_service.payload_events_handle();
            flashblocks_state.register_payload_events(payload_events);

            ctx.task_executor()
                .spawn_critical_task("payload builder service", Box::pin(payload_service));

            Ok(payload_service_handle)
        } else {
            // flashblocks disabled
            let payload_job_config = BasicPayloadJobGeneratorConfig::default()
                .interval(conf.interval)
                .deadline(conf.deadline)
                .max_payload_tasks(conf.max_payload_tasks);
            let basic_pbh_jobs = payload_builder.basic_pbh_jobs();

            let payload_generator = BasicPayloadJobGenerator::with_builder(
                ctx.provider().clone(),
                ctx.task_executor().clone(),
                payload_job_config,
                payload_builder,
            );
            let payload_generator = world_chain_payload::signing_deadline::DeadlineGenerator::new(
                payload_generator,
                self.signing_deadlines,
                conf.deadline,
                basic_pbh_jobs,
            );
            let (payload_service, payload_service_handle) = PayloadBuilderService::new(
                DerivedPayloadGenerator::new(
                    payload_generator,
                    conf.deadline,
                    conf.interval,
                    self.derived_payloads,
                ),
                ctx.provider().canonical_state_stream(),
            );

            ctx.task_executor()
                .spawn_critical_task("payload builder service", Box::pin(payload_service));

            Ok(payload_service_handle)
        }
    }
}
