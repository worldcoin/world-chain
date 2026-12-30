use std::{
    io::{self, Cursor},
    ops::RangeBounds,
    path::Path,
    sync::Arc,
};

use openraft::{
    BasicNode, Entry, EntryPayload, LogState, RaftLogReader, RaftSnapshotBuilder, Snapshot,
    SnapshotMeta, StorageError, StorageIOError, StoredMembership, Vote,
    storage::{LogFlushed, RaftLogStorage, RaftStateMachine},
};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Applied, FleetState, Position, Types, admission::Proposal, recovery::RecoveryHistory};

const METADATA: TableDefinition<&str, &[u8]> = TableDefinition::new("world-chain-ha-metadata-v1");
const ENTRIES: TableDefinition<u64, &[u8]> = TableDefinition::new("world-chain-ha-entries-v1");
const IDENTITY: &str = "identity";
const VOTE: &str = "vote";
const PURGED: &str = "purged";
const STATE: &str = "state";
const SNAPSHOT: &str = "snapshot";
const EXPANSION: &str = "authorized-expansion";

type DatabaseError = Box<dyn std::error::Error + Send + Sync>;
type DatabaseResult<T> = Result<T, DatabaseError>;
type StorageResult<T> = Result<T, StorageError<u64>>;

#[derive(Clone)]
pub(super) struct Store(Arc<Database>);

#[derive(Default, Deserialize, Serialize)]
pub(super) struct State {
    pub(super) last_applied: Option<Position>,
    pub(super) membership: StoredMembership<u64, BasicNode>,
    pub fleet: FleetState,
}

#[derive(Deserialize, Serialize)]
struct StoredSnapshot {
    meta: SnapshotMeta<u64, BasicNode>,
    state: Box<serde_json::value::RawValue>,
}

#[expect(
    clippy::result_large_err,
    reason = "preserves OpenRaft's classified storage errors"
)]
impl Store {
    pub async fn open(path: &Path, identity: String) -> eyre::Result<Self> {
        let path = path.to_owned();
        let db = tokio::task::spawn_blocking(move || -> DatabaseResult<_> {
            std::fs::create_dir_all(&path)?;
            let database = Database::create(path.join("quorum.redb"))?;
            let transaction = database.begin_write()?;
            {
                let mut meta = transaction.open_table(METADATA)?;
                let saved: Option<String> = meta
                    .get(IDENTITY)?
                    .map(|row| decode(row.value()))
                    .transpose()?;
                if saved.as_ref().is_some_and(|saved| *saved != identity) {
                    return Err(io::Error::other(
                        "quorum storage belongs to another node or chain",
                    )
                    .into());
                }
                meta.insert(IDENTITY, serialize(&identity)?.as_slice())?;
                transaction.open_table(ENTRIES)?;
            }
            transaction.commit()?;
            Ok(database)
        })
        .await?
        .map_err(|error| eyre::eyre::eyre!("open quorum storage: {error}"))?;
        Ok(Self(Arc::new(db)))
    }

    pub(super) async fn read_meta<T: DeserializeOwned + Send + 'static>(
        &self,
        key: &'static str,
    ) -> StorageResult<Option<T>> {
        self.io(StorageIOError::read_state_machine, move |db| {
            let tx = db.begin_read()?;
            let meta = tx.open_table(METADATA)?;
            meta.get(key)?.map(|row| decode(row.value())).transpose()
        })
        .await
    }

    pub(super) async fn write_meta<T: Serialize + Send + 'static>(
        &self,
        key: &'static str,
        value: T,
    ) -> StorageResult<()> {
        self.io(StorageIOError::write_state_machine, move |db| {
            let transaction = db.begin_write()?;
            transaction
                .open_table(METADATA)?
                .insert(key, serialize(&value)?.as_slice())?;
            transaction.commit()?;
            Ok(())
        })
        .await
    }

    async fn io<T, F, E>(&self, classify: E, run: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Database) -> DatabaseResult<T> + Send + 'static,
        E: Fn(openraft::AnyError) -> StorageIOError<u64>,
    {
        let database = self.0.clone();
        let result = tokio::task::spawn_blocking(move || run(&database))
            .await
            .map_err(|error| classify(openraft::AnyError::new(&error)))?;
        result.map_err(|error| classify(openraft::AnyError::new(&io::Error::other(error))).into())
    }

    pub async fn state(&self) -> StorageResult<State> {
        Ok(self.read_meta(STATE).await?.unwrap_or_default())
    }

    pub(super) async fn recovery_history(&self) -> StorageResult<RecoveryHistory> {
        #[derive(Deserialize)]
        struct Summary {
            fleet: RecoveryHistory,
        }
        Ok(self
            .read_meta::<Summary>(STATE)
            .await?
            .map(|summary| summary.fleet)
            .unwrap_or_default())
    }

    pub async fn authorized_expansion(&self) -> StorageResult<Option<Proposal>> {
        self.read_meta(EXPANSION).await
    }
}

fn serialize<T: Serialize>(value: &T) -> DatabaseResult<Vec<u8>> {
    Ok(serde_json::to_vec(value)?)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> DatabaseResult<T> {
    Ok(serde_json::from_slice(bytes)?)
}

impl RaftLogReader<Types> for Store {
    async fn try_get_log_entries<R: RangeBounds<u64> + Clone + std::fmt::Debug + Send>(
        &mut self,
        range: R,
    ) -> StorageResult<Vec<Entry<Types>>> {
        let range = (range.start_bound().cloned(), range.end_bound().cloned());
        self.io(StorageIOError::read_logs, move |db| {
            let tx = db.begin_read()?;
            let table = tx.open_table(ENTRIES)?;
            table
                .range(range)?
                .map(|result| decode(result?.1.value()))
                .collect()
        })
        .await
    }
}

impl RaftLogStorage<Types> for Store {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> StorageResult<LogState<Types>> {
        self.io(StorageIOError::read_logs, move |db| {
            let tx = db.begin_read()?;
            let meta = tx.open_table(METADATA)?;
            let table = tx.open_table(ENTRIES)?;
            let last_purged_log_id = meta
                .get(PURGED)?
                .map(|row| decode(row.value()))
                .transpose()?;
            let last_log_id = table
                .last()?
                .map(|(_, row)| decode::<Entry<Types>>(row.value()).map(|entry| entry.log_id))
                .transpose()?
                .or(last_purged_log_id);
            Ok(LogState {
                last_purged_log_id,
                last_log_id,
            })
        })
        .await
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote<u64>) -> StorageResult<()> {
        self.write_meta(VOTE, *vote).await
    }

    async fn read_vote(&mut self) -> StorageResult<Option<Vote<u64>>> {
        self.read_meta(VOTE).await
    }

    async fn append<I>(&mut self, entries: I, callback: LogFlushed<Types>) -> StorageResult<()>
    where
        I: IntoIterator<Item = Entry<Types>> + Send,
        I::IntoIter: Send,
    {
        let entries: Vec<_> = entries.into_iter().collect();
        let result = self
            .io(StorageIOError::write_logs, move |db| {
                let transaction = db.begin_write()?;
                {
                    let mut table = transaction.open_table(ENTRIES)?;
                    for entry in entries {
                        table.insert(entry.log_id.index, serialize(&entry)?.as_slice())?;
                    }
                }
                transaction.commit()?;
                Ok(())
            })
            .await;
        callback.log_io_completed(
            result
                .as_ref()
                .map(|_| ())
                .map_err(|error| io::Error::other(error.to_string())),
        );
        result
    }

    async fn truncate(&mut self, log_id: Position) -> StorageResult<()> {
        self.io(StorageIOError::write_logs, move |db| {
            let transaction = db.begin_write()?;
            transaction
                .open_table(ENTRIES)?
                .retain_in(log_id.index.., |_, _| false)?;
            transaction.commit()?;
            Ok(())
        })
        .await
    }

    async fn purge(&mut self, log_id: Position) -> StorageResult<()> {
        self.io(StorageIOError::write_logs, move |db| {
            let transaction = db.begin_write()?;
            transaction
                .open_table(ENTRIES)?
                .retain_in(..=log_id.index, |_, _| false)?;
            transaction
                .open_table(METADATA)?
                .insert(PURGED, serialize(&log_id)?.as_slice())?;
            transaction.commit()?;
            Ok(())
        })
        .await
    }
}

impl RaftStateMachine<Types> for Store {
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> StorageResult<(Option<Position>, StoredMembership<u64, BasicNode>)> {
        let state = self.state().await?;
        Ok((state.last_applied, state.membership))
    }

    async fn apply<I>(&mut self, entries: I) -> StorageResult<Vec<Applied>>
    where
        I: IntoIterator<Item = Entry<Types>> + Send,
        I::IntoIter: Send,
    {
        let entries: Vec<_> = entries.into_iter().collect();
        self.io(StorageIOError::write_state_machine, move |db| {
            let transaction = db.begin_write()?;
            let replies = {
                let mut meta = transaction.open_table(METADATA)?;
                let mut state: State = meta
                    .get(STATE)?
                    .map(|row| decode(row.value()))
                    .transpose()?
                    .unwrap_or_default();
                let mut replies = Vec::with_capacity(entries.len());
                let already_authorized = state.fleet.expansion.is_some();
                for entry in entries {
                    state.last_applied = Some(entry.log_id);
                    replies.push(match entry.payload {
                        EntryPayload::Blank => Applied::Accepted,
                        EntryPayload::Membership(membership) => {
                            state.membership =
                                StoredMembership::new(state.last_applied, membership);
                            Applied::Accepted
                        }
                        EntryPayload::Normal(command) => state.fleet.apply(entry.log_id, command),
                    });
                }
                if !already_authorized && let Some(proposal) = state.fleet.expansion.as_ref() {
                    meta.insert(EXPANSION, serialize(proposal)?.as_slice())?;
                }
                meta.insert(STATE, serialize(&state)?.as_slice())?;
                replies
            };
            transaction.commit()?;
            Ok(replies)
        })
        .await
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn begin_receiving_snapshot(&mut self) -> StorageResult<Box<Cursor<Vec<u8>>>> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<u64, BasicNode>,
        snapshot: Box<Cursor<Vec<u8>>>,
    ) -> StorageResult<()> {
        let meta = meta.clone();
        self.io(StorageIOError::write_state_machine, move |db| {
            let bytes = snapshot.into_inner();
            let state: State = decode(&bytes)?;
            if state.last_applied != meta.last_log_id || state.membership != meta.last_membership {
                return Err(io::Error::other(
                    "quorum snapshot metadata disagrees with its contents",
                )
                .into());
            }
            let proposal = state.fleet.expansion;
            let state = serde_json::value::RawValue::from_string(String::from_utf8(bytes)?)?;
            let transaction = db.begin_write()?;
            {
                let mut table = transaction.open_table(METADATA)?;
                table.insert(STATE, state.get().as_bytes())?;
                if let Some(proposal) = proposal {
                    table.insert(EXPANSION, serialize(&proposal)?.as_slice())?;
                } else {
                    table.remove(EXPANSION)?;
                }
                table.insert(
                    SNAPSHOT,
                    serialize(&StoredSnapshot { meta, state })?.as_slice(),
                )?;
            }
            transaction.commit()?;
            Ok(())
        })
        .await
    }

    async fn get_current_snapshot(&mut self) -> StorageResult<Option<Snapshot<Types>>> {
        Ok(self
            .read_meta::<StoredSnapshot>(SNAPSHOT)
            .await?
            .map(|stored| Snapshot {
                meta: stored.meta,
                snapshot: Box::new(Cursor::new(stored.state.get().as_bytes().to_vec())),
            }))
    }
}

impl RaftSnapshotBuilder<Types> for Store {
    async fn build_snapshot(&mut self) -> StorageResult<Snapshot<Types>> {
        let state = self.state().await?;
        let meta = SnapshotMeta {
            snapshot_id: state
                .last_applied
                .map_or_else(|| "empty".to_owned(), |log| log.to_string()),
            last_log_id: state.last_applied,
            last_membership: state.membership.clone(),
        };
        let state = serde_json::value::to_raw_value(&state)
            .map_err(|error| StorageIOError::read_state_machine(openraft::AnyError::new(&error)))?;
        let snapshot = Box::new(Cursor::new(state.get().as_bytes().to_vec()));
        self.write_meta(
            SNAPSHOT,
            StoredSnapshot {
                meta: meta.clone(),
                state,
            },
        )
        .await?;
        Ok(Snapshot { meta, snapshot })
    }
}
