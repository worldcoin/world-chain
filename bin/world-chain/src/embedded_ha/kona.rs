use std::fmt;

use alloy_eips::BlockNumHash;

use kona_node_service::{Conductor, ConductorError, EmbeddedConductor};
use op_alloy_rpc_types_engine::OpExecutionPayloadEnvelope;
use serde_json::value::to_raw_value;
use tokio::time::Instant;
use world_chain_node::engine_transport::PublicationAuthority;

use super::{
    Applied, Command, QUORUM_DEADLINE, Quorum, RECOVERY_HANDOFF, SealedPayload,
    recovery::{RecoveryHistory, UnsafeReset},
};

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

impl Quorum {
    async fn reset_history(&self) -> Result<RecoveryHistory, ConductorError> {
        tokio::time::timeout(QUORUM_DEADLINE, self.store.recovery_history())
            .await
            .map_err(|error| ConductorError::Embedded(format!("read reset barrier: {error}")))?
            .map_err(|error| ConductorError::Embedded(format!("read reset barrier: {error}")))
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

    async fn prepare_engine_reset(&self) -> Result<Option<u64>, ConductorError> {
        // A standby must lose readiness before it starts a local rewind or can win an election.
        let term = self.local_term();
        let execution = *self.execution.borrow();
        if term.is_some()
            && execution.awaiting_engine_reset
            && execution.reset_commit_term.is_none()
            && execution
                .recheck_after
                .is_some_and(|retry| Instant::now() < retry)
        {
            return Err(ConductorError::Embedded(
                "waiting for reset leadership handover".into(),
            ));
        }
        self.hold_for_engine_reset(term);
        let history = self.reset_history().await?;
        let term = self.local_term();
        if let Some(reset) = history.reset_pending {
            self.hold_for_engine_reset(term);
            return Ok(Some(reset.index));
        }
        if let (Some(term), Some(fence)) = (term, history.fence)
            && fence.leader_id.term == term
        {
            self.hold_for_engine_reset(Some(term));
            let reply = self
                .write_entry(Command::BeginEngineReset { fence })
                .await
                .map_err(|error| {
                    ConductorError::Embedded(format!("commit reset barrier: {error}"))
                })?;
            if reply.data != Applied::Accepted || self.local_term() != Some(term) {
                return Err(ConductorError::Embedded(
                    "leadership changed while fencing Engine reset".into(),
                ));
            }
            let reset = self.reset_history().await?.reset_pending.ok_or_else(|| {
                ConductorError::Embedded("reset barrier was superseded before Engine reset".into())
            })?;
            return Ok(Some(reset.index));
        }
        if let Some(reset) = history.safe_reset_revision() {
            self.hold_for_engine_reset(term);
            return Ok(Some(reset.index));
        }
        Ok(None)
    }

    async fn complete_engine_reset(
        &self,
        revision: u64,
        safe: BlockNumHash,
    ) -> Result<(), ConductorError> {
        let Some(term) = self.local_term() else {
            self.complete_local_engine_reset();
            return Ok(());
        };
        self.hold_for_engine_reset(Some(term));
        let reply = self
            .write_entry(Command::CompleteEngineReset { revision, safe })
            .await
            .map_err(|error| {
                ConductorError::Embedded(format!("commit recovered safe head: {error}"))
            })?;
        if reply.data != Applied::Accepted {
            return Err(ConductorError::Embedded(
                "fleet reset revision changed".into(),
            ));
        }
        let still_leader = self.local_term() == Some(term);
        self.update_execution(|state| {
            if state.reset_commit_term == Some(term) {
                state.unsafe_reset = None;
                state.awaiting_engine_reset = false;
                state.reset_commit_term = None;
                state.recovery_eligible = false;
                state.reported_head = Some(safe.hash);
                if still_leader {
                    state.verified_head = Some(safe.hash);
                    state.recheck_after = None;
                }
            }
        });
        Ok(())
    }

    fn needs_engine_reset(&self) -> bool {
        let execution = *self.execution.borrow();
        // The Engine must finish its local reset even if Raft leadership moved.
        execution.awaiting_engine_reset
            && execution
                .recheck_after
                .is_none_or(|retry| Instant::now() >= retry)
    }

    fn complete_local_engine_reset(&self) {
        self.update_execution(|state| {
            state.awaiting_engine_reset = false;
            if state.unsafe_reset.is_none() {
                state.reset_commit_term = None;
                state.recheck_after = None;
            }
        });
    }

    fn defer_engine_reset(&self) {
        if self.has_peer_voter() {
            self.update_execution(|state| {
                if state.awaiting_engine_reset && state.reset_commit_term.take().is_some() {
                    state.recheck_after = Some(Instant::now() + RECOVERY_HANDOFF);
                }
            });
        }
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
            Ok(Ok(history)) if history.payloads.contains(&tip) => {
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
            self.record_unsafe_reset(UnsafeReset {
                revision,
                tip,
                head,
            });
        }
    }

    fn unsafe_replay_blocked(&self) -> bool {
        let execution = self.execution.borrow();
        execution.unsafe_reset.is_some() || execution.awaiting_engine_reset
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
        if state.fleet.reset_pending.is_some() {
            return Err(ConductorError::Embedded(
                "fleet Engine reset is pending".into(),
            ));
        }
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
