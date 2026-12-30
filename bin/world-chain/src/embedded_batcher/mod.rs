mod channel;
mod journal;
#[cfg(test)]
mod tests;
mod transaction;

use std::{
    collections::VecDeque,
    future::IntoFuture,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::embedded_ha::{Position, Quorum};
use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use alloy_primitives::{Address, B256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::TransactionRequest;
use channel::{
    BatchBlock, CALLDATA_FRAME_BYTES, MAX_CHANNEL_BYTES, OP_BLOB_DATA_BYTES, channel_id,
    encode_channel, frame_channel,
};
use eyre::eyre::{Result, ensure, eyre};
use journal::{
    ActiveChannel, DataAvailability, Identity, IncludedFrame, Journal, MAX_ATTEMPTS, MAX_BLOCKS,
    MAX_FRAMES, MAX_TRACKED_FRAMES, MAX_UNFINALIZED_CHANNELS, PendingTransaction, State,
};
use kona_genesis::RollupConfig;
use op_alloy_network::Optimism;
use reth_tracing::tracing::{info, warn};
use serde::Deserialize;
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use url::Url;
use world_chain_signer::{BatcherSigner, config::BatcherSignerConfig};

const RPC_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const REPRICE_AFTER: u64 = 12;
const RESEND_AFTER: u64 = 3;
const MAX_RPC_BACKOFF: Duration = Duration::from_secs(8);
const CONSENSUS_MARGIN: u64 = 2;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub signer_config: PathBuf,
    pub state_directory: PathBuf,
    da: DataAvailability,
    #[serde(default = "default_backlog")]
    max_backlog_blocks: u64,
    #[serde(default = "default_fee")]
    max_fee_gwei: u64,
}

const fn default_backlog() -> u64 {
    64
}
const fn default_fee() -> u64 {
    200
}

pub(super) struct Batcher {
    journal: Journal,
    quorum: Option<Quorum>,
    epoch: Option<u64>,
    checkpoint: Option<Position>,
    identity: Identity,
    l1: RootProvider,
    l2: RootProvider<Optimism>,
    rollup: Arc<RollupConfig>,
    signer: BatcherSigner,
    pause: watch::Sender<bool>,
    max_backlog: u64,
    fee_ceiling: u128,
    state: Option<State>,
    observed_l1: Option<BlockNumHash>,
    last_broadcast: Option<(B256, Instant)>,
}

#[derive(Clone, Copy)]
enum ChannelSlot {
    Active,
    Recovering(usize),
}

impl ChannelSlot {
    fn get(self, state: &State) -> Result<&ActiveChannel> {
        match self {
            Self::Active => state.active.as_ref(),
            Self::Recovering(index) => state.recovering.get(index),
        }
        .ok_or_else(|| unsafe_state("batch channel unavailable"))
    }

    fn get_mut(self, state: &mut State) -> Result<&mut ActiveChannel> {
        match self {
            Self::Active => state.active.as_mut(),
            Self::Recovering(index) => state.recovering.get_mut(index),
        }
        .ok_or_else(|| unsafe_state("batch channel unavailable"))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct UnsafeState(String);

fn unsafe_state(reason: impl Into<String>) -> eyre::Report {
    UnsafeState(reason.into()).into()
}

async fn rpc<T, E>(
    operation: &'static str,
    request: impl IntoFuture<Output = Result<T, E>>,
) -> Result<T> {
    timeout(RPC_TIMEOUT, request.into_future())
        .await
        .map_err(|_| eyre!("{operation} timed out"))?
        .map_err(|_| eyre!("{operation} failed"))
}

impl Batcher {
    pub(super) async fn prepare(
        config: Config,
        config_directory: &Path,
        l1_url: Url,
        l2: RootProvider<Optimism>,
        rollup: Arc<RollupConfig>,
        quorum: Option<Quorum>,
    ) -> Result<(Self, watch::Receiver<bool>)> {
        ensure!(
            config.max_backlog_blocks >= MAX_BLOCKS as u64,
            "batch backlog limit is too small"
        );
        ensure!(config.max_fee_gwei > 0, "batch fee cap must be positive");
        ensure!(
            rollup.seq_window_size > CONSENSUS_MARGIN,
            "batch sequencing window is too short"
        );
        let signer = BatcherSigner::new(BatcherSignerConfig::load(
            &config_directory.join(config.signer_config),
        )?)?;
        let journal = Journal::open(&config_directory.join(config.state_directory))?;
        let identity = Identity {
            l1_chain_id: rollup.l1_chain_id,
            l2_chain_id: rollup.l2_chain_id.id(),
            l2_genesis: rollup.genesis.l2.hash,
            inbox: rollup.batch_inbox_address,
            sender: signer.address(),
            da: config.da,
        };
        ensure!(
            identity.inbox != Address::ZERO,
            "batch inbox must be nonzero"
        );
        let l1 = RootProvider::new_http(l1_url);
        ensure!(
            rpc("read L1 chain ID", l1.get_chain_id()).await? == identity.l1_chain_id,
            "batcher L1 chain ID mismatch"
        );
        let state = if quorum.is_none() {
            journal.load(&identity)?
        } else {
            None
        };
        let (pause, receiver) = watch::channel(true);
        let batcher = Self {
            journal,
            quorum,
            epoch: None,
            checkpoint: None,
            identity,
            l1,
            l2,
            rollup,
            signer,
            pause,
            max_backlog: config.max_backlog_blocks,
            fee_ceiling: u128::from(config.max_fee_gwei) * 1_000_000_000,
            state,
            observed_l1: None,
            last_broadcast: None,
        };
        batcher.check_inbox_authority().await?;
        batcher.signer.health(Instant::now() + RPC_TIMEOUT).await?;
        Ok((batcher, receiver))
    }

    pub(super) async fn run(mut self, shutdown: CancellationToken) -> Result<()> {
        let mut backoff = POLL_INTERVAL;
        loop {
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                result = self.step() => result,
            };
            match result {
                Ok(()) => backoff = POLL_INTERVAL,
                Err(error) if error.is::<UnsafeState>() => return Err(error),
                Err(error) => {
                    warn!(target: "world_chain::batcher", %error, ?backoff, "Batch submission will retry");
                    metrics::counter!("worldchain.batcher.step_failures").increment(1);
                    backoff = (backoff * 2).min(MAX_RPC_BACKOFF);
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                _ = sleep(backoff) => {}
            }
        }
    }

    async fn check_inbox_authority(&self) -> Result<()> {
        let selector = alloy_primitives::keccak256(b"batcherHash()");
        let request = TransactionRequest::default()
            .to(self.rollup.l1_system_config_address)
            .input(selector[..4].to_vec().into());
        let hash = rpc("read L1 SystemConfig batcherHash", self.l1.call(request)).await?;
        let valid =
            hash.len() == 32 && hash[..12] == [0; 12] && hash[12..] == self.identity.sender[..];
        ensure!(
            valid,
            "batch signer does not match the authorized L1 SystemConfig sender"
        );
        Ok(())
    }

    async fn l1_block(&self, tag: BlockNumberOrTag) -> Result<(BlockNumHash, u64)> {
        let block = rpc("read L1 header", self.l1.get_block_by_number(tag))
            .await?
            .ok_or_else(|| eyre!("L1 header not available"))?;
        Ok((
            BlockNumHash::new(block.number(), block.header.hash),
            block.header.inner.timestamp,
        ))
    }

    async fn l2_block(&self, tag: BlockNumberOrTag) -> Result<BlockNumHash> {
        let block = rpc("read canonical L2 header", self.l2.get_block_by_number(tag))
            .await?
            .ok_or_else(|| eyre!("L2 header not available"))?;
        Ok(BlockNumHash::new(block.number(), block.header.hash))
    }

    async fn l1_canonical(&self, block: BlockNumHash) -> Result<bool> {
        let found = rpc(
            "read canonical L1 block",
            self.l1.get_block_by_number(block.number.into()),
        )
        .await?;
        Ok(found.is_some_and(|found| found.header.hash == block.hash))
    }

    async fn l2_canonical(&self, block: BlockNumHash) -> Result<bool> {
        let found = rpc(
            "read canonical L2 block",
            self.l2.get_block_by_number(block.number.into()),
        )
        .await?;
        let found = found.ok_or_else(|| {
            eyre!("canonical L2 height not available while reconciling batch work")
        })?;
        Ok(found.header.hash == block.hash)
    }

    async fn step(&mut self) -> Result<()> {
        let _work = match &self.quorum {
            Some(quorum) => quorum.signing_work().await,
            None => None,
        };
        if let Some(quorum) = &self.quorum {
            let Some(epoch) = quorum.epoch() else {
                self.epoch = None;
                metrics::gauge!("worldchain.batcher.pending_nonce").set(-1);
                return Ok(());
            };
            if self.epoch != Some(epoch) {
                let restored = quorum.load_batch_checkpoint(epoch).await?;
                let (checkpoint, state) = if let Some((position, journal)) = restored {
                    let state: State = serde_json::from_str(journal.get()).map_err(|error| {
                        unsafe_state(format!("decode replicated batch journal: {error}"))
                    })?;
                    state.validate(&self.identity).map_err(|error| {
                        unsafe_state(format!("restore replicated batch journal: {error}"))
                    })?;
                    (Some(position), Some(state))
                } else {
                    (None, None)
                };
                self.state = state;
                self.checkpoint = checkpoint;
                self.epoch = Some(epoch);
                self.observed_l1 = None;
                self.last_broadcast = None;
            }
        }
        let latest = self.l2_block(BlockNumberOrTag::Latest).await?;
        let safe = self.l2_block(BlockNumberOrTag::Safe).await?;
        if self.state.is_none() {
            if safe.hash == B256::ZERO || safe.number > latest.number {
                return Err(eyre!("waiting for the L2 safe head"));
            }
            let state = State::new(self.identity.clone(), safe);
            self.save(&state).await?;
            self.state = Some(state);
        }

        // Reinstall the state on a recoverable failure, including a failed submission response.
        let mut state = self
            .state
            .take()
            .ok_or_else(|| unsafe_state("batcher journal unavailable"))?;
        let result = self.advance(&mut state, latest, safe).await;
        metrics::gauge!("worldchain.batcher.pending_nonce").set(
            state
                .active
                .as_ref()
                .and_then(|active| active.pending.as_ref())
                .map_or(-1.0, |pending| pending.nonce as f64),
        );
        self.state = Some(state);
        result
    }

    fn check_lease(&self) -> Result<()> {
        if let Some(quorum) = &self.quorum {
            ensure!(
                self.epoch.is_some() && self.epoch == quorum.epoch(),
                "batcher sequencing lease expired"
            );
        }
        Ok(())
    }

    async fn save(&mut self, state: &State) -> Result<()> {
        if let Some(quorum) = &self.quorum {
            let epoch = self
                .epoch
                .ok_or_else(|| eyre!("batcher sequencing lease unavailable"))?;
            state
                .validate(&self.identity)
                .map_err(|error| unsafe_state(format!("validate batch checkpoint: {error}")))?;
            let document = serde_json::value::to_raw_value(state)?;
            match quorum
                .save_batch_checkpoint(epoch, self.checkpoint, document)
                .await
            {
                Ok(position) => self.checkpoint = Some(position),
                Err(error) => {
                    // A timed-out write may have committed; reload the replicated journal before retrying.
                    self.epoch = None;
                    return Err(error);
                }
            }
        }
        self.journal
            .save(state)
            .map_err(|error| unsafe_state(format!("persist batcher journal: {error:#}")))
    }

    fn update_backpressure(&self, covered: u64, latest: BlockNumHash) {
        let backlog = latest.number.saturating_sub(covered);
        metrics::gauge!("worldchain.batcher.unpublished_blocks").set(backlog as f64);
        let paused = *self.pause.borrow();
        let limit = if paused {
            self.max_backlog / 2
        } else {
            self.max_backlog
        };
        let pause = backlog >= limit;
        if paused != pause {
            self.pause.send_replace(pause);
            info!(target: "world_chain::batcher", pause, backlog, "Updated sequencing backpressure");
        }
    }

    async fn advance(
        &mut self,
        state: &mut State,
        latest: BlockNumHash,
        safe: BlockNumHash,
    ) -> Result<()> {
        self.update_backpressure(state.published().number.max(safe.number), latest);
        let (l1_tip, l1_time) = self.l1_block(BlockNumberOrTag::Latest).await?;
        let (l1_finalized, _) = self.l1_block(BlockNumberOrTag::Finalized).await?;
        let reconciled = self
            .reconcile(state, l1_tip, l1_finalized, safe, latest)
            .await;
        self.update_backpressure(state.published().number.max(safe.number), latest);
        if !reconciled? {
            return Ok(());
        }

        if state.active.is_none() {
            if let Some(recovered) = state.recovering.pop_front() {
                state.active = Some(recovered);
            } else {
                if state.completed.len() >= MAX_UNFINALIZED_CHANNELS {
                    return Err(eyre!(
                        "batcher is waiting for L1 finality before opening another channel"
                    ));
                }
                let mut parent = state.published();
                let safe_gap = parent.number < safe.number;
                if safe_gap {
                    self.verify_safe_anchor(safe).await?;
                    parent = safe;
                }
                if parent.number >= latest.number {
                    return Ok(());
                }
                let mut channel = self.build_channel(parent, latest, l1_tip).await?;
                channel.safe_gap = safe_gap;
                ensure!(
                    state.frame_count() + channel.frames.len() <= MAX_TRACKED_FRAMES,
                    "batcher frame retention is waiting for L1 finality"
                );
                state.active = Some(channel);
            }
            self.save(state).await?;
        }

        let active = state
            .active
            .as_mut()
            .ok_or_else(|| unsafe_state("active batch unavailable"))?;
        if active.abandoned {
            self.discard_obsolete(state, l1_tip).await?;
            return Ok(());
        }
        let last = active.last()?;
        if last.number > latest.number
            || !self.l2_canonical(active.parent).await?
            || !self.l2_canonical(last).await?
        {
            self.discard_obsolete(state, l1_tip).await?;
            return Ok(());
        }
        if active.included.len() == active.frames.len() {
            let active = state
                .active
                .take()
                .ok_or_else(|| unsafe_state("active batch unavailable"))?;
            state.completed.push(active);
            self.save(state).await?;
            info!(target: "world_chain::batcher", height = last.number, hash = %last.hash, "Published batch channel");
            return Ok(());
        }
        if active.pending.is_none()
            && let Some(replay) = active.replay.pop_front()
        {
            active.pending = Some(replay);
            self.save(state).await?;
        }
        let active = state
            .active
            .as_ref()
            .ok_or_else(|| unsafe_state("active batch unavailable"))?;
        let expired = l1_tip.number.saturating_add(CONSENSUS_MARGIN)
            >= active
                .first_epoch
                .saturating_add(self.rollup.seq_window_size)
            || active.included.first().is_some_and(|first| {
                l1_tip.number.saturating_add(CONSENSUS_MARGIN)
                    >= first
                        .block
                        .number
                        .saturating_add(self.rollup.channel_timeout(l1_time))
            });
        if expired {
            self.discard_obsolete(state, l1_tip).await?;
            return Ok(());
        }
        self.submit_frame(state, ChannelSlot::Active, l1_tip, false)
            .await?;
        Ok(())
    }

    async fn discard_obsolete(&mut self, state: &mut State, l1_tip: BlockNumHash) -> Result<bool> {
        let mut discarded = 0;
        for channel in state.active.iter_mut().chain(state.recovering.iter_mut()) {
            if !channel.abandoned {
                channel.abandoned = true;
                discarded += 1;
            }
        }
        if discarded > 0 {
            self.save(state).await?;
            metrics::counter!("worldchain.batcher.discarded_channels").increment(discarded);
            warn!(target: "world_chain::batcher", discarded, "Discarding obsolete L2 batch channels");
        }
        // Keep all channel parents until the entire obsolete suffix has settled its nonces.
        let slots = state
            .active
            .iter()
            .map(|_| ChannelSlot::Active)
            .chain((0..state.recovering.len()).map(ChannelSlot::Recovering))
            .collect::<Vec<_>>();
        for slot in slots {
            let channel = slot.get_mut(state)?;
            if channel.pending.is_none()
                && let Some(replay) = channel.replay.pop_front()
            {
                channel.pending = Some(replay);
                self.save(state).await?;
            }
            if slot.get(state)?.pending.is_some() {
                self.submit_frame(state, slot, l1_tip, true).await?;
                let channel = slot.get(state)?;
                if channel.pending.is_some() || !channel.replay.is_empty() {
                    return Ok(false);
                }
            }
        }
        if state.active.is_some() || !state.recovering.is_empty() {
            let settled = state
                .active
                .take()
                .into_iter()
                .chain(state.recovering.drain(..));
            state
                .completed
                .extend(settled.filter(|channel| !channel.included.is_empty()));
            self.save(state).await?;
        }
        Ok(true)
    }

    async fn verify_safe_anchor(&self, safe: BlockNumHash) -> Result<()> {
        ensure!(
            safe.hash != B256::ZERO && self.l2_canonical(safe).await?,
            "waiting for the current L2 safe head"
        );
        Ok(())
    }

    async fn rebase_anchor(&mut self, state: &mut State, safe: BlockNumHash) -> Result<()> {
        self.verify_safe_anchor(safe).await?;
        state.anchor = safe;
        self.save(state).await
    }

    async fn invalid_safe_gap(
        &self,
        previous: BlockNumHash,
        parent: BlockNumHash,
        safe: BlockNumHash,
    ) -> Result<bool> {
        Ok(parent.number > previous.number
            && (parent.number > safe.number || !self.l2_canonical(parent).await?))
    }

    async fn reconcile(
        &mut self,
        state: &mut State,
        l1_tip: BlockNumHash,
        finalized: BlockNumHash,
        safe: BlockNumHash,
        latest: BlockNumHash,
    ) -> Result<bool> {
        if state.is_idle() {
            if safe != state.anchor {
                self.rebase_anchor(state, safe).await?;
            }
            return Ok(true);
        }
        let l1_changed = match self.observed_l1 {
            Some(previous) if previous == l1_tip => false,
            Some(previous) if previous.number < l1_tip.number => {
                !self.l1_canonical(previous).await?
            }
            _ => true,
        };
        let anchor_replaced =
            state.anchor.number > safe.number || !self.l2_canonical(state.anchor).await?;
        if l1_changed || anchor_replaced {
            let mut keep_l1 = 0;
            let mut first_invalid_prefix = None;
            for channel in &state.completed {
                ensure!(
                    !channel.included.is_empty(),
                    unsafe_state("missing completed channel receipt")
                );
                let keep = self.canonical_inclusion_prefix(channel).await?;
                if keep != channel.included.len() {
                    first_invalid_prefix = Some(keep);
                    break;
                }
                keep_l1 += 1;
            }
            if let Some(first_invalid_prefix) = first_invalid_prefix {
                let mut retained_frames = vec![first_invalid_prefix];
                for channel in state.completed[keep_l1 + 1..]
                    .iter()
                    .chain(state.active.iter())
                    .chain(state.recovering.iter())
                {
                    retained_frames.push(self.canonical_inclusion_prefix(channel).await?);
                }
                let mut recovering: VecDeque<_> = state.completed.split_off(keep_l1).into();
                recovering.extend(state.active.take());
                recovering.append(&mut state.recovering);
                for (channel, keep) in recovering.iter_mut().zip(retained_frames) {
                    channel.rewind_l1(keep);
                }
                state.recovering = recovering;
                self.last_broadcast = None;
                self.save(state).await?;
                info!(target: "world_chain::batcher", height = state.published().number, "Requeued channels after L1 reorg");
            } else {
                let mut rewound = false;
                for channel in state.active.iter_mut().chain(state.recovering.iter_mut()) {
                    let keep = self.canonical_inclusion_prefix(channel).await?;
                    if keep != channel.included.len() {
                        channel.rewind_l1(keep);
                        rewound = true;
                    }
                }
                if rewound {
                    self.last_broadcast = None;
                    self.save(state).await?;
                }
            }
        }
        self.observed_l1 = Some(l1_tip);

        let mut keep_l2 = 0;
        if !anchor_replaced {
            keep_l2 = state.completed.len();
            for channel in state.completed.iter().rev() {
                if !channel.abandoned {
                    let last = channel.last()?;
                    if last.number <= latest.number && self.l2_canonical(last).await? {
                        break;
                    }
                }
                keep_l2 -= 1;
            }
            let mut previous = state.anchor;
            for (index, channel) in state.completed[..keep_l2].iter().enumerate() {
                if channel.abandoned {
                    continue;
                }
                if self
                    .invalid_safe_gap(previous, channel.parent, safe)
                    .await?
                {
                    keep_l2 = index;
                    break;
                }
                previous = channel.last()?;
            }
        }
        let replaced = state.completed[keep_l2..]
            .iter()
            .any(|channel| !channel.abandoned);
        if anchor_replaced || replaced {
            // These channels no longer cover L2 blocks, but their L1 receipts can still reorg.
            for channel in &mut state.completed[keep_l2..] {
                channel.abandoned = true;
            }
            if !self.discard_obsolete(state, l1_tip).await? {
                return Ok(false);
            }
            if anchor_replaced {
                self.rebase_anchor(state, safe).await?;
            } else {
                self.save(state).await?;
            }
            warn!(target: "world_chain::batcher", height = state.published().number, "Discarded superseded L2 batch coverage");
        }

        let mut previous = state.published();
        for channel in state.active.iter().chain(&state.recovering) {
            if channel.abandoned
                || self
                    .invalid_safe_gap(previous, channel.parent, safe)
                    .await?
            {
                if !self.discard_obsolete(state, l1_tip).await? {
                    return Ok(false);
                }
                break;
            }
            previous = channel.last()?;
        }

        let mut retire = 0;
        let mut anchor = state.anchor;
        let mut finalized_l2 = None;
        for channel in &state.completed {
            let last = channel
                .included
                .last()
                .ok_or_else(|| unsafe_state("missing completed channel receipt"))?;
            if last.block.number > finalized.number {
                break;
            }
            if !channel.abandoned {
                let end = channel.last()?;
                if end.number > safe.number {
                    break;
                }
                if channel.parent.number > anchor.number {
                    // Retain the gap until its parent is irreversible on L2 as well.
                    let finalized = match finalized_l2 {
                        Some(finalized) => finalized,
                        None => {
                            let finalized = self.l2_block(BlockNumberOrTag::Finalized).await?;
                            if finalized.hash == B256::ZERO || !self.l2_canonical(finalized).await?
                            {
                                break;
                            }
                            finalized_l2 = Some(finalized);
                            finalized
                        }
                    };
                    if channel.parent.number > finalized.number {
                        break;
                    }
                }
                anchor = end;
            }
            retire += 1;
        }
        if retire > 0 {
            state.anchor = anchor;
            state.completed.drain(..retire);
            self.save(state).await?;
        }
        if state.is_idle() && safe != state.anchor {
            self.rebase_anchor(state, safe).await?;
        }
        Ok(true)
    }

    async fn canonical_inclusion_prefix(&self, channel: &ActiveChannel) -> Result<usize> {
        let mut previous = None;
        for (index, frame) in channel.included.iter().enumerate() {
            if previous != Some(frame.block) && !self.l1_canonical(frame.block).await? {
                return Ok(index);
            }
            previous = Some(frame.block);
        }
        Ok(channel.included.len())
    }

    async fn build_channel(
        &self,
        parent: BlockNumHash,
        latest: BlockNumHash,
        l1: BlockNumHash,
    ) -> Result<ActiveChannel> {
        let mut blocks = Vec::new();
        let mut budget = 0;
        for offset in 1..=MAX_BLOCKS as u64 {
            let number = parent
                .number
                .checked_add(offset)
                .ok_or_else(|| eyre!("L2 block height overflow"))?;
            if number > latest.number {
                break;
            }
            let block = rpc(
                "read full canonical L2 block",
                self.l2.get_block_by_number(number.into()).full(),
            )
            .await?
            .ok_or_else(|| eyre!("L2 block disappeared while forming a batch"))?;
            let block = BatchBlock::from_canonical_block(block, &self.rollup)?;
            ensure!(
                block.block.number == number,
                "L2 returned an unexpected block height"
            );
            let size = alloy_rlp::Encodable::length(&block.batch) + 10;
            if budget + size > MAX_CHANNEL_BYTES && !blocks.is_empty() {
                break;
            }
            budget += size;
            blocks.push(block);
        }
        let first = blocks
            .first()
            .ok_or_else(|| eyre!("no canonical L2 blocks available for batching"))?;
        let last = blocks
            .last()
            .ok_or_else(|| eyre!("no canonical L2 blocks available for batching"))?;
        ensure!(
            first.batch.parent_hash == parent.hash && self.l2_canonical(last.block).await?,
            "canonical L2 changed while forming a batch channel"
        );
        ensure!(
            l1.number.saturating_add(CONSENSUS_MARGIN)
                < first
                    .batch
                    .epoch_num
                    .saturating_add(self.rollup.seq_window_size),
            "oldest unpublished block can no longer be submitted within its sequencing window"
        );
        let nonce = self.next_nonce().await?;
        let id = channel_id(first.block.hash, last.block.hash, nonce);
        let framed = frame_channel(
            &encode_channel(&blocks, self.rollup.block_time)?,
            id,
            match self.identity.da {
                DataAvailability::Calldata => CALLDATA_FRAME_BYTES,
                DataAvailability::Blob => OP_BLOB_DATA_BYTES,
            },
        )?;
        ensure!(
            framed.len() <= MAX_FRAMES,
            "batch channel requires too many L1 frames"
        );
        Ok(ActiveChannel {
            parent,
            safe_gap: false,
            first_epoch: first.batch.epoch_num,
            blocks: blocks.iter().map(|block| block.block).collect(),
            frames: framed,
            included: Vec::new(),
            replay: VecDeque::new(),
            pending: None,
            abandoned: false,
        })
    }

    async fn next_nonce(&self) -> Result<u64> {
        let canonical = rpc(
            "read current L1 nonce",
            self.l1.get_transaction_count(self.identity.sender).latest(),
        )
        .await?;
        let pending = rpc(
            "read pending L1 nonce",
            self.l1
                .get_transaction_count(self.identity.sender)
                .pending(),
        )
        .await?;
        if pending != canonical {
            return Err(unsafe_state(
                "unknown pending L1 transaction for the batch signer",
            ));
        }
        Ok(canonical)
    }

    async fn observe_pending(
        &mut self,
        state: &mut State,
        slot: ChannelSlot,
        l1_tip: BlockNumHash,
    ) -> Result<PendingStatus> {
        let active = slot.get(state)?;
        let Some(pending) = &active.pending else {
            return Ok(PendingStatus::Missing);
        };
        for attempt in pending.attempts.iter().rev() {
            let receipt = rpc(
                "read batch receipt",
                self.l1.get_transaction_receipt(attempt.hash),
            )
            .await?;
            if let Some(receipt) = receipt {
                ensure!(
                    receipt.transaction_hash == attempt.hash,
                    "L1 returned a different transaction receipt"
                );
                let number = receipt
                    .block_number
                    .ok_or_else(|| eyre!("batch receipt has no L1 height"))?;
                let hash = receipt
                    .block_hash
                    .ok_or_else(|| eyre!("batch receipt has no L1 hash"))?;
                let block = BlockNumHash::new(number, hash);
                // Reconciliation can only detect reorgs covered by its sampled tip.
                if block.number > l1_tip.number
                    || (block.number == l1_tip.number && block != l1_tip)
                {
                    return Ok(PendingStatus::OutsideView);
                }
                if !self.l1_canonical(block).await? {
                    continue;
                }
                self.verify_l1_view(l1_tip).await?;
                if !receipt.status() {
                    return Err(unsafe_state("batch transaction reverted on canonical L1"));
                }
                let active = slot.get_mut(state)?;
                let transaction = active
                    .pending
                    .take()
                    .ok_or_else(|| unsafe_state("pending receipt has no transaction"))?;
                active.included.push(IncludedFrame { block, transaction });
                self.last_broadcast = None;
                self.save(state).await?;
                return Ok(PendingStatus::Included);
            }
        }
        let current = rpc(
            "reconcile L1 signer nonce",
            self.l1.get_transaction_count(self.identity.sender).latest(),
        )
        .await?;
        if current > pending.nonce {
            return Err(eyre!(
                "L1 signer nonce advanced without a canonical receipt for a known attempt"
            ));
        }
        if current < pending.nonce {
            return Err(eyre!("L1 reorg left an earlier nonce to reconcile"));
        }
        Ok(PendingStatus::Waiting)
    }

    async fn verify_submission_anchor(&self, state: &State) -> Result<()> {
        let gap = state
            .active
            .iter()
            .chain(state.completed.iter().rev())
            .find(|channel| channel.safe_gap && !channel.abandoned);
        if let Some(gap) = gap {
            let safe = self.l2_block(BlockNumberOrTag::Safe).await?;
            ensure!(
                safe.hash != B256::ZERO
                    && safe.number >= gap.parent.number
                    && self.l2_canonical(gap.parent).await?
                    && self.l2_block(BlockNumberOrTag::Safe).await? == safe,
                "L2 safe head no longer covers the batch channel parent"
            );
        }
        Ok(())
    }

    async fn submit_frame(
        &mut self,
        state: &mut State,
        slot: ChannelSlot,
        l1_tip: BlockNumHash,
        cancellation: bool,
    ) -> Result<PendingStatus> {
        if !cancellation {
            self.verify_submission_anchor(state).await?;
        }
        self.check_inbox_authority().await?;
        let status = self.observe_pending(state, slot, l1_tip).await?;
        if matches!(status, PendingStatus::Included | PendingStatus::OutsideView)
            || status == PendingStatus::Missing && cancellation
        {
            return Ok(status);
        }
        let active = slot.get(state)?;
        let frame = active
            .frames
            .get(active.included.len())
            .ok_or_else(|| unsafe_state("active batch frame missing"))?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        if let Some(pending) = &active.pending
            && let Some(last) = pending.attempts.last()
        {
            let cancelling = cancellation && !last.cancellation;
            let max_attempts = if cancellation {
                MAX_ATTEMPTS
            } else {
                MAX_ATTEMPTS - 1
            };
            let reprice = (cancelling || now.saturating_sub(last.signed_at) >= REPRICE_AFTER)
                && pending.attempts.len() < max_attempts;
            if cancelling && !reprice {
                return Err(unsafe_state(
                    "no attempts remain for neutral nonce replacement",
                ));
            }
            if !reprice {
                if self.last_broadcast.is_none_or(|(hash, at)| {
                    hash != last.hash || at.elapsed() >= Duration::from_secs(RESEND_AFTER)
                }) {
                    transaction::check_attempt(&self.identity, pending.nonce, frame, last)?;
                    let (hash, wire) = (last.hash, last.wire.clone());
                    self.send_frame(state, slot, l1_tip, cancellation, hash, &wire)
                        .await?;
                }
                return Ok(PendingStatus::Waiting);
            }
        }
        let nonce = if let Some(pending) = &active.pending {
            pending.nonce
        } else {
            self.next_nonce().await?
        };
        if cancellation
            && active
                .pending
                .as_ref()
                .is_some_and(|pending| pending.attempts.is_empty())
        {
            let active = slot.get_mut(state)?;
            active.pending = None;
            self.save(state).await?;
            return Ok(PendingStatus::Missing);
        }
        if self.quorum.is_some() && active.pending.is_none() {
            let active = slot.get_mut(state)?;
            active.pending = Some(PendingTransaction {
                nonce,
                attempts: Vec::new(),
            });
            self.save(state).await?;
        }
        let active = slot.get(state)?;
        let frame = active
            .frames
            .get(active.included.len())
            .ok_or_else(|| unsafe_state("active batch frame missing"))?;
        let previous = active
            .pending
            .as_ref()
            .and_then(|pending| pending.attempts.last());
        let attempt = transaction::sign_attempt(
            &self.l1,
            &self.signer,
            &self.identity,
            nonce,
            frame,
            previous,
            self.fee_ceiling,
            now,
            cancellation,
            || self.check_lease(),
        )
        .await?;
        let active = slot.get_mut(state)?;
        let hash = attempt.hash;
        let wire = attempt.wire.clone();
        let pending = active.pending.get_or_insert_with(|| PendingTransaction {
            nonce,
            attempts: Vec::new(),
        });
        if let Some(previous) = pending.attempts.last_mut() {
            previous.wire = Default::default();
        }
        pending.attempts.push(attempt);
        self.save(state).await?;
        self.send_frame(state, slot, l1_tip, cancellation, hash, &wire)
            .await?;
        Ok(PendingStatus::Waiting)
    }

    async fn verify_l1_view(&self, tip: BlockNumHash) -> Result<()> {
        ensure!(
            self.l1_canonical(tip).await?,
            "L1 changed during batch processing"
        );
        Ok(())
    }

    async fn send_frame(
        &mut self,
        state: &State,
        slot: ChannelSlot,
        l1_tip: BlockNumHash,
        cancellation: bool,
        hash: B256,
        bytes: &[u8],
    ) -> Result<()> {
        self.verify_l1_view(l1_tip).await?;
        self.check_inbox_authority().await?;
        if !cancellation {
            self.verify_submission_anchor(state).await?;
            let channel = slot.get(state)?;
            let end = channel.last()?;
            ensure!(
                self.l2_canonical(channel.parent).await? && self.l2_canonical(end).await?,
                "L2 canonical chain changed before batch submission"
            );
        }
        self.check_lease()?;
        self.last_broadcast = Some((hash, Instant::now()));
        let sent = rpc(
            "broadcast signed L1 batch",
            self.l1.send_raw_transaction(bytes),
        )
        .await?;
        if *sent.tx_hash() != hash {
            return Err(unsafe_state(
                "L1 RPC returned a different hash for the signed batch",
            ));
        }
        metrics::counter!("worldchain.batcher.broadcasts").increment(1);
        info!(target: "world_chain::batcher", tx_hash = %hash, "Broadcast L1 batch transaction");
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PendingStatus {
    Missing,
    Included,
    OutsideView,
    Waiting,
}
