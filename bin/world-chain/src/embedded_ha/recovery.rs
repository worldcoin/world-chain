use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use alloy_primitives::B256;
use alloy_provider::{Provider, RootProvider};
use eyre::eyre::{Result, WrapErr, eyre};
use op_alloy_network::Optimism;
use openraft::raft::ClientWriteResponse;
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, timeout};

use super::{Applied, Command, Position, QUORUM_DEADLINE, Quorum, Types};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(crate) struct RecoveryProof {
    pub revision: Position,
    pub tip: BlockNumHash,
    pub canonical: BlockNumHash,
    pub safe: BlockNumHash,
}

impl RecoveryProof {
    pub(super) fn replaces(self, tip: BlockNumHash, sealed: BlockNumHash) -> bool {
        self.tip == tip
            && self.canonical.number == self.safe.number.min(tip.number)
            && self.canonical.number == sealed.number
            && self.canonical.hash != B256::ZERO
            && self.safe.hash != B256::ZERO
            && (self.safe.number != self.canonical.number || self.safe == self.canonical)
            && (self.canonical.hash != sealed.hash || self.safe.number > tip.number)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) struct RecoveryCheckpoint {
    pub revision: Position,
    pub safe: BlockNumHash,
    pub first_parent: Option<BlockNumHash>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct RecoveredFence {
    pub revision: Position,
    pub checkpoint: BlockNumHash,
    pub execution_head: BlockNumHash,
}

// Read only block identities. The same durable state can hold large payloads and a batch journal.
#[derive(Default, Deserialize)]
pub(super) struct RecoveryHistory {
    pub payloads: Vec<BlockNumHash>,
    pub fence: Option<Position>,
    #[serde(default)]
    pub recovery: Option<RecoveryCheckpoint>,
}

impl RecoveryHistory {
    fn tip(&self) -> Option<BlockNumHash> {
        self.payloads
            .last()
            .copied()
            .or(self.recovery.map(|base| base.safe))
    }

    fn point(&self, number: u64) -> Option<BlockNumHash> {
        self.payloads
            .iter()
            .copied()
            .chain(self.recovery.map(|base| base.safe))
            .find(|point| point.number == number)
    }
}

impl Quorum {
    async fn recovery_proof(&self) -> Result<Option<RecoveryProof>> {
        let Some(engine) = self.execution_provider.get() else {
            return Ok(None);
        };
        let Some(safe) = block(engine, BlockNumberOrTag::Safe).await? else {
            return Ok(None);
        };
        let history = self.store.recovery_history().await?;
        let Some(tip) = history.tip() else {
            return Ok(None);
        };
        let Some(revision) = history.fence.or(history.recovery.map(|base| base.revision)) else {
            return Ok(None);
        };
        let overlap = safe.number.min(tip.number);
        let Some(sealed) = history.point(overlap) else {
            return Ok(None);
        };
        let Some(canonical) = block(engine, overlap.into()).await? else {
            return Ok(None);
        };
        let proof = RecoveryProof {
            revision,
            tip,
            canonical,
            safe,
        };
        // An empty journal already follows the safe chain if its checkpoint is still canonical.
        if (history.payloads.is_empty() && canonical == sealed)
            || !proof.replaces(tip, sealed)
            || !safe_is_current(engine, safe).await?
        {
            return Ok(None);
        }
        Ok(Some(proof))
    }

    pub(super) async fn try_recover_unsafe(&self) {
        let execution = *self.execution.borrow();
        if execution.verified_head.is_some()
            || execution
                .recheck_after
                .is_some_and(|retry| Instant::now() < retry)
        {
            return;
        }
        if let (Some(_), Some(reported)) = (execution.recheck_after, execution.reported_head) {
            match timeout(QUORUM_DEADLINE, self.execution_head_is_fenceable(reported)).await {
                Ok(Ok(true)) => {
                    self.update_execution(|state| {
                        if *state == execution {
                            state.verified_head = Some(reported);
                            state.recovery_eligible = false;
                            state.recheck_after = None;
                        }
                    });
                    return;
                }
                Ok(Ok(false)) => {}
                Ok(Err(_)) | Err(_) => {
                    metrics::counter!("worldchain.ha.recovery_fence_probe_failed").increment(1);
                }
            }
        }
        let proof = match timeout(QUORUM_DEADLINE, self.recovery_proof()).await {
            Ok(Ok(proof)) => proof,
            Ok(Err(_)) | Err(_) => {
                metrics::counter!("worldchain.ha.recovery_probe_failed").increment(1);
                None
            }
        };
        self.set_recovery_eligible(proof.is_some());
        let Some(proof) = proof else { return };
        if self.local_term().is_none() || !self.execution.borrow().recovery_eligible {
            return;
        }
        match self.write_entry(Command::RebaseUnsafe(proof)).await {
            Ok(reply) if reply.data == Applied::Accepted => {
                metrics::counter!("worldchain.ha.recovered_unsafe_suffix").increment(1);
                reth_tracing::tracing::info!(target: "world_chain::ha", node = self.id,
                    height = proof.safe.number, block = %proof.safe.hash,
                    "Reconciled the fleet journal against the derived L2 safe chain");
            }
            Ok(_) | Err(_) => {
                metrics::counter!("worldchain.ha.recovery_commit_failed").increment(1);
            }
        }
        // Replication also refreshes Raft's leader timer, even with idle heartbeats disabled.
        self.yield_for_recovery();
    }

    async fn execution_head_is_fenceable(&self, reported: B256) -> Result<bool> {
        let history = self.store.recovery_history().await?;
        if let Some(tip) = history.payloads.last() {
            return Ok(tip.hash == reported);
        }
        if let Some(recovery) = history.recovery {
            return Ok(self
                .verify_recovered_head(recovery, reported)
                .await?
                .is_some());
        }
        Ok(true)
    }

    pub(super) async fn acquire_fence(
        &self,
        execution_head: B256,
    ) -> Result<(ClientWriteResponse<Types>, Option<RecoveredFence>)> {
        let response = self
            .write_entry(Command::FenceAtHead { execution_head })
            .await?;
        if response.data != Applied::RecoveryRequired {
            return Ok((response, None));
        }
        let recovered = match timeout(
            QUORUM_DEADLINE,
            self.proposed_recovery_fence(execution_head),
        )
        .await
        {
            Ok(Ok(Some(recovered))) => recovered,
            Ok(Ok(None)) => return Ok((response, None)),
            Ok(Err(_)) | Err(_) => {
                metrics::counter!("worldchain.ha.recovery_fence_probe_failed").increment(1);
                return Ok((response, None));
            }
        };
        let response = self.write_entry(Command::FenceRecovered(recovered)).await?;
        Ok((response, Some(recovered)))
    }

    pub(super) async fn proposed_recovery_fence(
        &self,
        execution_head: B256,
    ) -> Result<Option<RecoveredFence>> {
        let history = self.store.recovery_history().await?;
        let Some(recovery) = history.recovery.filter(|_| history.payloads.is_empty()) else {
            return Ok(None);
        };
        self.verify_recovered_head(recovery, execution_head).await
    }

    async fn verify_recovered_head(
        &self,
        recovery: RecoveryCheckpoint,
        execution_head: B256,
    ) -> Result<Option<RecoveredFence>> {
        let engine = self
            .execution_provider
            .get()
            .ok_or_else(|| eyre!("local Engine unavailable"))?;
        let Some(safe) = block(engine, BlockNumberOrTag::Safe).await? else {
            return Ok(None);
        };
        let Some(head) = block(engine, BlockNumberOrTag::Latest).await? else {
            return Ok(None);
        };
        if head.hash != execution_head
            || head.number < safe.number
            || safe.number < recovery.safe.number
            || (safe.number == recovery.safe.number && safe != recovery.safe)
            || (head.number == safe.number && head != safe)
            || block(engine, recovery.safe.number.into()).await? != Some(recovery.safe)
            || !safe_is_current(engine, safe).await?
            || block(engine, BlockNumberOrTag::Latest).await? != Some(head)
        {
            return Ok(None);
        }
        Ok(Some(RecoveredFence {
            revision: recovery.revision,
            checkpoint: recovery.safe,
            execution_head: head,
        }))
    }
}

async fn safe_is_current(engine: &RootProvider<Optimism>, safe: BlockNumHash) -> Result<bool> {
    Ok(block(engine, safe.number.into()).await? == Some(safe)
        && block(engine, BlockNumberOrTag::Safe).await? == Some(safe))
}

async fn block(
    engine: &RootProvider<Optimism>,
    tag: BlockNumberOrTag,
) -> Result<Option<BlockNumHash>> {
    let block = engine
        .get_block_by_number(tag)
        .await
        .wrap_err("read local L2 block for fleet recovery")?;
    Ok(block
        .filter(|block| block.header.hash != B256::ZERO)
        .map(|block| BlockNumHash::new(block.header.inner.number, block.header.hash)))
}
