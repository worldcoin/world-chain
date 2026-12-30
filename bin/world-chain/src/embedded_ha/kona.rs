use std::fmt;

use alloy_eips::BlockNumHash;

use kona_node_service::{Conductor, ConductorError, EmbeddedConductor};
use op_alloy_rpc_types_engine::OpExecutionPayloadEnvelope;
use serde_json::value::to_raw_value;
use world_chain_node::engine_transport::PublicationAuthority;

use super::{QUORUM_DEADLINE, Quorum, SealedPayload, recovery::UnsafeReset};

impl fmt::Debug for Quorum {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Quorum")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PublicationAuthority for Quorum {
    fn publication_epoch(&self) -> Option<u64> {
        self.epoch()
    }
}

#[async_trait::async_trait]
impl Conductor for Quorum {
    async fn leader(&self) -> Result<bool, ConductorError> {
        Ok(self.epoch().is_some())
    }

    async fn commit_unsafe_payload(
        &self,
        payload: &OpExecutionPayloadEnvelope,
    ) -> Result<(), ConductorError> {
        self.seal(SealedPayload {
            number: payload.block_number(),
            hash: payload.block_hash(),
            parent: payload.parent_hash(),
            envelope: to_raw_value(payload).map_err(|error| {
                ConductorError::Embedded(format!("serialize sealed payload: {error}"))
            })?,
        })
        .await
        .map_err(|error| ConductorError::Embedded(error.to_string()))
    }
}

#[async_trait::async_trait]
impl EmbeddedConductor for Quorum {
    fn local_epoch(&self) -> Option<u64> {
        self.epoch()
    }

    fn report_execution_head(&self, head: Option<alloy_primitives::B256>) {
        self.set_execution_head(head);
    }

    async fn unsafe_reset_revision(&self, tip: BlockNumHash) -> Option<u64> {
        if let Some(reset) = self
            .execution
            .borrow()
            .unsafe_reset
            .filter(|reset| reset.head == tip)
        {
            return Some(reset.revision);
        }
        match tokio::time::timeout(QUORUM_DEADLINE, self.store.recovery_history()).await {
            Ok(Ok(history)) if history.payloads.last() == Some(&tip) => {
                history.fence.map(|fence| fence.index)
            }
            Ok(Ok(_)) => None,
            Ok(Err(_)) | Err(_) => {
                metrics::counter!("worldchain.ha.reset_witness_unavailable").increment(1);
                None
            }
        }
    }

    fn report_unsafe_reset(&self, revision: u64, tip: BlockNumHash, head: BlockNumHash) {
        if head.number < tip.number && head.hash != alloy_primitives::B256::ZERO {
            let tip = self
                .execution
                .borrow()
                .unsafe_reset
                .filter(|reset| reset.revision == revision && reset.head == tip)
                .map_or(tip, |reset| reset.tip);
            self.yield_for_recovery(Some(UnsafeReset {
                revision,
                tip,
                head,
            }));
        }
    }

    fn unsafe_replay_blocked(&self) -> bool {
        self.execution.borrow().unsafe_reset.is_some()
    }

    fn work_boundary(&self) {
        if let Some(admission) = &self.admission {
            admission.work_boundary();
        }
    }

    async fn signing_work(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        Quorum::signing_work(self).await
    }

    fn local_status(&self) -> serde_json::Value {
        let epoch = self.epoch();
        let metrics = self.raft.metrics();
        let state = metrics.borrow();
        serde_json::json!({
            "fleetId": self.network.fleet_id(),
            "nodeId": self.id,
            "leaderId": state.current_leader,
            "term": state.current_term,
            "epoch": epoch,
            "executionReady": self.execution_ready(),
            "lastApplied": state.last_applied.map(|log| log.index),
            "voters": state.membership_config.membership().voter_ids().collect::<Vec<_>>(),
            "joint": state.membership_config.membership().get_joint_config().len() > 1,
            "membershipApplied": state.last_applied.as_ref() >= state.membership_config.log_id().as_ref(),
            "admission": self.admission.as_ref().map(super::admission::Admission::status),
        })
    }

    async fn replace_member(&self, old: u64, new: u64) -> Result<Vec<u64>, ConductorError> {
        self.replace_voter(old, new)
            .await
            .map_err(|error| ConductorError::Embedded(error.to_string()))
    }

    async fn recover_unsafe_payloads(
        &self,
    ) -> Result<Vec<OpExecutionPayloadEnvelope>, ConductorError> {
        if self.unsafe_replay_blocked() {
            return Err(ConductorError::Embedded(
                "waiting for committed unsafe reset".to_owned(),
            ));
        }
        let state = self.store.state().await.map_err(|error| {
            ConductorError::Embedded(format!("read committed unsafe chain: {error}"))
        })?;
        state
            .fleet
            .payloads
            .into_iter()
            .map(|record| {
                let payload: OpExecutionPayloadEnvelope =
                    serde_json::from_str(record.envelope.get()).map_err(|error| {
                        ConductorError::Embedded(format!(
                            "decode committed unsafe payload: {error}"
                        ))
                    })?;
                if payload.block_hash() != record.hash
                    || payload.block_number() != record.number
                    || payload.parent_hash() != record.parent
                {
                    return Err(ConductorError::Embedded(
                        "committed unsafe payload identity mismatch".to_owned(),
                    ));
                }
                Ok(payload)
            })
            .collect()
    }
}
