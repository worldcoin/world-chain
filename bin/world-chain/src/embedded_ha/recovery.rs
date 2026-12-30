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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UnsafeReset {
    pub revision: u64,
    pub tip: BlockNumHash,
    pub head: BlockNumHash,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(crate) struct ResetProof {
    pub revision: Position,
    pub tip: BlockNumHash,
    pub safe: BlockNumHash,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) struct RecoveryCheckpoint {
    pub revision: Position,
    pub safe: BlockNumHash,
    pub first_parent: Option<BlockNumHash>,
    #[serde(default)]
    pub allow_unsafe_parent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct RecoveredFence {
    pub revision: Position,
    pub checkpoint: BlockNumHash,
    pub execution_head: BlockNumHash,
    #[serde(default)]
    pub verified_safe: Option<BlockNumHash>,
}

// Read only block identities. The same durable state can hold large payloads and a batch journal.
#[derive(Default, Deserialize)]
pub(super) struct RecoveryHistory {
    pub payloads: Vec<BlockNumHash>,
    pub fence: Option<Position>,
    #[serde(default)]
    pub recovery: Option<RecoveryCheckpoint>,
    #[serde(default)]
    pub reset_pending: Option<Position>,
}

impl RecoveryHistory {
    pub(super) fn safe_reset_revision(&self) -> Option<Position> {
        self.reset_pending.or_else(|| {
            self.recovery
                .filter(|base| !base.allow_unsafe_parent && self.payloads.is_empty())
                .map(|base| base.revision)
        })
    }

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
    async fn recovery_proof(
        &self,
        mut reset: Option<UnsafeReset>,
    ) -> Result<Option<(Command, BlockNumHash)>> {
        let Some(engine) = self.execution_provider.get() else {
            return Ok(None);
        };
        let history = self.store.recovery_history().await?;
        if history.reset_pending.is_some() {
            return Ok(None);
        }
        if let Some(witness) = reset
            && (history
                .fence
                .is_none_or(|fence| fence.index < witness.revision)
                || history
                    .recovery
                    .is_some_and(|base| base.revision.index > witness.revision)
                || !history.payloads.contains(&witness.tip))
        {
            // A rebase may be durable even if its acknowledgement timed out.
            self.clear_unsafe_reset(witness);
            reset = None;
        }
        let Some(tip) = history.tip() else {
            return Ok(None);
        };
        let Some(revision) = history.fence.or(history.recovery.map(|base| base.revision)) else {
            return Ok(None);
        };
        let Some(safe) = block(engine, BlockNumberOrTag::Safe).await? else {
            return Ok(None);
        };
        if let Some(reset) = reset {
            if safe == reset.tip && safe_is_current(engine, safe).await? {
                // Derivation restored the exact sealed tip while recovery was waiting.
                self.clear_unsafe_reset(reset);
                return Ok(None);
            } else if safe.number < tip.number {
                let latest = block(engine, BlockNumberOrTag::Latest).await?;
                if let Some(latest) = latest.filter(|latest| latest.number >= reset.head.number) {
                    let reset_head = block(engine, reset.head.number.into()).await?;
                    let tip_restored = latest.number >= reset.tip.number
                        && block(engine, reset.tip.number.into()).await? == Some(reset.tip);
                    if safe.number <= latest.number
                        && safe_is_current(engine, safe).await?
                        && block(engine, BlockNumberOrTag::Latest).await? == Some(latest)
                    {
                        if reset_head == Some(reset.head) && !tip_restored {
                            // Revalidate the witness against the current fence on the same sealed tip.
                            let proof = ResetProof {
                                revision,
                                tip,
                                safe,
                            };
                            return Ok(Some((Command::ResetUnsafe(proof), safe)));
                        }
                        if tip_restored || reset_head.is_some_and(|head| head != reset.head) {
                            self.clear_unsafe_reset(reset);
                        }
                    }
                }
            }
        }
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
        Ok(Some((Command::RebaseUnsafe(proof), safe)))
    }

    fn clear_unsafe_reset(&self, reset: UnsafeReset) {
        self.update_execution(|state| {
            if state.unsafe_reset == Some(reset) {
                state.unsafe_reset = None;
            }
        });
    }

    pub(super) async fn try_recover_unsafe(&self) {
        let mut execution = *self.execution.borrow();
        if execution.verified_head.is_some()
            || execution
                .recheck_after
                .is_some_and(|retry| Instant::now() < retry)
        {
            return;
        }
        let local_term = self.local_term();
        if execution.awaiting_engine_reset {
            if execution.reset_commit_term.is_some() && local_term != execution.reset_commit_term {
                self.update_execution(|state| {
                    if *state == execution {
                        state.reset_commit_term = None;
                    }
                });
            }
            return;
        }
        if execution.reset_commit_term.is_some() && local_term != execution.reset_commit_term {
            self.defer_recovery(execution.reset_commit_term);
            return;
        }
        if execution.unsafe_reset.is_some()
            && execution.reset_commit_term.is_none()
            && let Some(term) = local_term
        {
            self.update_execution(|state| {
                if *state == execution {
                    state.reset_commit_term = Some(term);
                }
            });
            execution = *self.execution.borrow();
        }
        if execution.unsafe_reset.is_none()
            && let (Some(_), Some(reported)) = (execution.recheck_after, execution.reported_head)
        {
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
        let proof =
            match timeout(QUORUM_DEADLINE, self.recovery_proof(execution.unsafe_reset)).await {
                Ok(Ok(proof)) => proof,
                Ok(Err(_)) | Err(_) => {
                    metrics::counter!("worldchain.ha.recovery_probe_failed").increment(1);
                    None
                }
            };
        self.set_recovery_eligible(proof.is_some());
        let current = *self.execution.borrow();
        if let Some((command, safe)) = proof
            && current.recovery_eligible
            && (!matches!(&command, Command::ResetUnsafe(_))
                || current.unsafe_reset == execution.unsafe_reset)
            && self.local_term().is_some_and(|term| {
                execution
                    .reset_commit_term
                    .is_none_or(|expected| term == expected)
            })
        {
            match self.write_entry(command).await {
                Ok(reply) if reply.data == Applied::Accepted => {
                    if let Some(reset) = execution.unsafe_reset {
                        self.clear_unsafe_reset(reset);
                    }
                    metrics::counter!("worldchain.ha.recovered_unsafe_suffix").increment(1);
                    reth_tracing::tracing::info!(target: "world_chain::ha", node = self.id,
                        height = safe.number, block = %safe.hash,
                        "Reconciled the fleet journal against the derived L2 safe chain");
                }
                Ok(_) | Err(_) => {
                    metrics::counter!("worldchain.ha.recovery_commit_failed").increment(1);
                }
            }
        } else if execution.reset_commit_term.is_none() {
            return;
        }
        self.defer_recovery(execution.reset_commit_term);
    }

    async fn execution_head_is_fenceable(&self, reported: B256) -> Result<bool> {
        let history = self.store.recovery_history().await?;
        if history.reset_pending.is_some() {
            return Ok(false);
        }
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
        let mut response = self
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
            Ok(Ok(None)) => {
                if timeout(QUORUM_DEADLINE, self.store.recovery_history())
                    .await??
                    .safe_reset_revision()
                    .is_some()
                {
                    response.data = Applied::EngineResetRequired;
                }
                return Ok((response, None));
            }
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
        if history.reset_pending.is_some() {
            return Ok(None);
        }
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
            || (!recovery.allow_unsafe_parent && head != safe)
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
            verified_safe: Some(safe),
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
