use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, Bytes};
use eyre::eyre::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

const MAX_JOURNAL_BYTES: u64 = 80 * 1024 * 1024;
pub(super) const MAX_TRACKED_FRAMES: usize = 128;
pub(super) const MAX_UNFINALIZED_CHANNELS: usize = 96;
pub(super) const MAX_ATTEMPTS: usize = 6;
pub(super) const MAX_FRAMES: usize = 96;
pub(super) const MAX_BLOCKS: usize = 32;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DataAvailability {
    Calldata,
    Blob,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    pub l1_chain_id: u64,
    pub l2_chain_id: u64,
    pub l2_genesis: B256,
    pub inbox: Address,
    pub sender: Address,
    pub da: DataAvailability,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    version: u8,
    pub identity: Identity,
    pub anchor: BlockNumHash,
    pub completed: Vec<ActiveChannel>,
    pub recovering: VecDeque<ActiveChannel>,
    pub active: Option<ActiveChannel>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ActiveChannel {
    pub parent: BlockNumHash,
    // The parent was already safe beyond the preceding published block.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub safe_gap: bool,
    pub blocks: Vec<BlockNumHash>,
    pub first_epoch: u64,
    pub frames: Vec<Bytes>,
    pub included: Vec<IncludedFrame>,
    pub replay: VecDeque<PendingTransaction>,
    pub pending: Option<PendingTransaction>,
    #[serde(default)]
    pub abandoned: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IncludedFrame {
    pub block: BlockNumHash,
    pub transaction: PendingTransaction,
}

impl ActiveChannel {
    pub fn last(&self) -> Result<BlockNumHash> {
        self.blocks
            .last()
            .copied()
            .ok_or_else(|| eyre::eyre::eyre!("batch channel has no L2 blocks"))
    }

    pub fn rewind_l1(&mut self, keep: usize) {
        let suffix = self.included.split_off(keep);
        let mut replay: VecDeque<_> = suffix.into_iter().map(|frame| frame.transaction).collect();
        replay.extend(self.pending.take());
        replay.append(&mut self.replay);
        self.replay = replay;
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PendingTransaction {
    pub nonce: u64,
    // Keep every signed candidate so a later receipt can resolve the nonce.
    pub attempts: Vec<Attempt>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attempt {
    pub hash: B256,
    pub wire: Bytes,
    pub signed_at: u64,
    #[serde(default)]
    pub cancellation: bool,
}

impl State {
    pub fn new(identity: Identity, anchor: BlockNumHash) -> Self {
        Self {
            version: 2,
            identity,
            anchor,
            completed: Vec::new(),
            recovering: VecDeque::new(),
            active: None,
        }
    }

    pub fn published(&self) -> BlockNumHash {
        self.completed
            .iter()
            .rev()
            .find(|channel| !channel.abandoned)
            .and_then(|channel| channel.blocks.last().copied())
            .unwrap_or(self.anchor)
    }

    pub fn is_idle(&self) -> bool {
        self.completed.is_empty() && self.active.is_none() && self.recovering.is_empty()
    }

    pub fn frame_count(&self) -> usize {
        self.completed
            .iter()
            .chain(self.active.iter())
            .chain(self.recovering.iter())
            .map(|channel| channel.frames.len())
            .sum()
    }

    pub fn validate(&self, identity: &Identity) -> Result<()> {
        ensure!(self.version == 2, "unsupported batcher state version");
        ensure!(
            &self.identity == identity,
            "batcher state belongs to another route, chain, sender or DA mode"
        );
        ensure!(
            self.completed.len() + self.recovering.len() + usize::from(self.active.is_some())
                <= MAX_UNFINALIZED_CHANNELS,
            "batcher journal exceeds unfinalized channel limit"
        );
        ensure!(
            self.frame_count() <= MAX_TRACKED_FRAMES,
            "batcher journal exceeds frame retention limit"
        );
        let mut previous = self.anchor;
        let mut obsolete_parent = None;
        for (index, channel) in self
            .completed
            .iter()
            .chain(self.active.iter())
            .chain(self.recovering.iter())
            .enumerate()
        {
            ensure!(
                !channel.blocks.is_empty() && channel.blocks.len() <= MAX_BLOCKS,
                "invalid batch channel block count"
            );
            ensure!(
                channel.abandoned
                    || channel.parent == previous
                    || obsolete_parent == Some(channel.parent)
                    || channel.safe_gap && channel.parent.number > previous.number,
                "overlapping or conflicting batch channels"
            );
            let mut last = channel.parent;
            for block in &channel.blocks {
                ensure!(
                    last.number.checked_add(1) == Some(block.number),
                    "non-contiguous batch block journal"
                );
                last = *block;
            }
            if channel.abandoned {
                // Older recovery queues still name the abandoned predecessor until nonce settlement.
                obsolete_parent = (index >= self.completed.len()).then_some(last);
            } else {
                previous = last;
                obsolete_parent = None;
            }
            ensure!(
                !channel.frames.is_empty() && channel.frames.len() <= MAX_FRAMES,
                "invalid batch frame list"
            );
            let recorded = channel.included.len()
                + channel.replay.len()
                + usize::from(channel.pending.is_some());
            ensure!(
                recorded <= channel.frames.len(),
                "too many transaction records for batch channel"
            );
            if index < self.completed.len() {
                ensure!(
                    if channel.abandoned {
                        !channel.included.is_empty()
                            && channel.pending.is_none()
                            && channel.replay.is_empty()
                    } else {
                        channel.included.len() == channel.frames.len()
                    },
                    "invalid completed batch transaction records"
                );
            }
            ensure!(
                channel
                    .included
                    .iter()
                    .all(|frame| !frame.transaction.attempts.is_empty()),
                "included batch is missing its signed attempt"
            );
            for transaction in channel
                .included
                .iter()
                .map(|frame| &frame.transaction)
                .chain(channel.pending.iter())
                .chain(channel.replay.iter())
            {
                ensure!(
                    transaction.attempts.len() <= MAX_ATTEMPTS,
                    "invalid batch attempt list"
                );
                ensure!(
                    transaction
                        .attempts
                        .last()
                        .is_none_or(|attempt| !attempt.wire.is_empty()),
                    "latest signed batch attempt has no wire bytes"
                );
            }
        }
        Ok(())
    }
}

pub(super) struct Journal {
    path: PathBuf,
    directory: File,
    _owner: File,
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self> {
        fs::create_dir_all(path).wrap_err("create batcher state directory")?;
        let owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.join("sender.lock"))
            .wrap_err("open batcher sender lock")?;
        owner
            .try_lock()
            .wrap_err("batcher state is already owned by another process")?;
        let directory = File::open(path).wrap_err("open batcher state directory")?;
        Ok(Self {
            path: path.to_path_buf(),
            directory,
            _owner: owner,
        })
    }

    pub fn load(&self, identity: &Identity) -> Result<Option<State>> {
        let file = match File::open(self.path.join("batcher.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).wrap_err("open batcher journal"),
        };
        ensure!(
            file.metadata()?.len() <= MAX_JOURNAL_BYTES,
            "batcher journal exceeds byte limit"
        );
        let state: State =
            serde_json::from_reader(BufReader::new(file.take(MAX_JOURNAL_BYTES + 1)))
                .wrap_err("read batcher journal")?;
        state.validate(identity)?;
        Ok(Some(state))
    }

    /// The caller can broadcast a signed attempt only after this durable write succeeds.
    pub fn save(&self, state: &State) -> Result<()> {
        state.validate(&state.identity)?;
        let mut temporary =
            NamedTempFile::new_in(&self.path).wrap_err("create batcher journal replacement")?;
        serde_json::to_writer(temporary.as_file_mut(), state).wrap_err("encode batcher journal")?;
        ensure!(
            temporary.as_file().metadata()?.len() <= MAX_JOURNAL_BYTES,
            "batcher journal exceeds byte limit"
        );
        temporary
            .as_file_mut()
            .flush()
            .wrap_err("flush batcher journal")?;
        temporary
            .as_file()
            .sync_all()
            .wrap_err("sync batcher journal")?;
        temporary
            .persist(self.path.join("batcher.json"))
            .wrap_err("replace batcher journal")?;
        self.directory
            .sync_all()
            .wrap_err("sync batcher state directory")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphaned_nonces_precede_pending_and_other_replay_work() {
        let make_pending = |nonce| PendingTransaction {
            nonce,
            attempts: vec![Attempt {
                hash: B256::repeat_byte(3),
                wire: vec![nonce as u8; 2].into(),
                signed_at: 20,
                cancellation: false,
            }],
        };
        let mut channel = ActiveChannel {
            parent: BlockNumHash::new(1, B256::repeat_byte(1)),
            safe_gap: false,
            blocks: vec![BlockNumHash::new(2, B256::repeat_byte(2))],
            first_epoch: 3,
            frames: vec![Bytes::new(); 4],
            included: [12, 13]
                .into_iter()
                .map(|nonce| IncludedFrame {
                    block: BlockNumHash::new(nonce + 1, B256::repeat_byte(4)),
                    transaction: make_pending(nonce),
                })
                .collect(),
            pending: Some(make_pending(14)),
            replay: VecDeque::from([make_pending(15)]),
            abandoned: false,
        };
        channel.rewind_l1(1);
        assert_eq!(channel.included[0].transaction.nonce, 12);
        assert!(channel.pending.is_none());
        assert_eq!(
            channel
                .replay
                .iter()
                .map(|job| job.nonce)
                .collect::<Vec<_>>(),
            [13, 14, 15]
        );
        assert_eq!(channel.replay[0].attempts[0].wire.as_ref(), &[13; 2]);
    }

    #[test]
    fn one_owner_and_durable_pending_nonce() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let identity = Identity {
            l1_chain_id: 23,
            l2_chain_id: 24,
            l2_genesis: B256::repeat_byte(1),
            inbox: Address::repeat_byte(3),
            sender: Address::repeat_byte(4),
            da: DataAvailability::Calldata,
        };
        let journal = Journal::open(dir.path())?;
        assert!(Journal::open(dir.path()).is_err());
        assert!(journal.load(&identity)?.is_none());

        let anchor = BlockNumHash::new(1, B256::repeat_byte(5));
        let next = BlockNumHash::new(2, B256::repeat_byte(6));
        let mut state = State::new(identity.clone(), anchor);
        state.active = Some(ActiveChannel {
            parent: anchor,
            safe_gap: false,
            blocks: vec![next],
            first_epoch: 7,
            frames: vec![vec![0, 1].into()],
            included: Vec::new(),
            replay: VecDeque::new(),
            pending: Some(PendingTransaction {
                nonce: 8,
                attempts: vec![Attempt {
                    hash: B256::repeat_byte(9),
                    wire: vec![2].into(),
                    signed_at: 10,
                    cancellation: false,
                }],
            }),
            abandoned: false,
        });
        journal.save(&state)?;
        drop(journal);

        let journal = Journal::open(dir.path())?;
        let mut other = identity.clone();
        other.inbox = Address::repeat_byte(11);
        assert!(journal.load(&other).is_err());
        let restored = journal.load(&identity)?.expect("state after restart");
        assert_eq!(restored.published(), anchor);
        let pending = restored
            .active
            .expect("active channel")
            .pending
            .expect("pending nonce");
        assert_eq!(pending.nonce, 8);
        assert_eq!(pending.attempts[0].hash, B256::repeat_byte(9));
        Ok(())
    }
}
