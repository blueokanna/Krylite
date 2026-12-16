use alloc::{vec, vec::Vec};

use crate::blake3;
use crate::codec::{self, CHECKPOINT_MAGIC, Frame, HEADER, LOG_MAGIC, MAX_LOG_FRAME_BYTES, Reader};
use crate::model::State;
use crate::{Error, Region, Result, Shared, Snapshot, Storage, StorageError, Transaction};

/// Resource limits for commit groups, recovery, and checkpoints.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Maximum encoded WAL payload contributed by one transaction, in bytes.
    pub max_transaction_bytes: usize,
    /// Maximum number of submitted transactions processed in one WAL group.
    pub max_group_transactions: usize,
    /// Streaming I/O buffer size for checkpoint generation and native recovery.
    pub checkpoint_buffer_bytes: usize,
    /// WAL size at which `should_checkpoint` starts signaling the host.
    pub hot_log_bytes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_transaction_bytes: 256 * 1024,
            max_group_transactions: 64,
            checkpoint_buffer_bytes: 16 * 1024,
            hot_log_bytes: 16 * 1024 * 1024,
        }
    }
}

impl Config {
    fn validate(self) -> Result<()> {
        if self.max_transaction_bytes == 0
            || self.max_group_transactions == 0
            || self.checkpoint_buffer_bytes == 0
            || self.checkpoint_buffer_bytes > MAX_LOG_FRAME_BYTES
            || self
                .max_transaction_bytes
                .checked_mul(self.max_group_transactions)
                .is_none_or(|bytes| bytes > MAX_LOG_FRAME_BYTES)
        {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}

/// A completed commit and its sequence within the database.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Commit {
    /// Read-only commits report the sequence of the state they validated against.
    pub sequence: u64,
}

/// Single-owner storage engine. Snapshots and transaction preparation are owned views.
pub struct Database<S> {
    storage: S,
    config: Config,
    snapshot: Snapshot,
    log_bytes: u64,
    wal_buffer: Vec<u8>,
    poisoned: bool,
}

fn recover<S: Storage>(storage: &mut S, buffer_size: usize) -> Result<(State, u64)> {
    let mut bytes = [0; HEADER];
    let mut buffer = vec![0; buffer_size];
    let mut state = State::default();
    let checkpoint_len = storage.len(Region::Checkpoint)?;
    if checkpoint_len != 0 {
        if checkpoint_len < HEADER as u64 {
            return Err(Error::Corrupt);
        }
        storage.read_exact(Region::Checkpoint, 0, &mut bytes)?;
        let frame = Frame::decode(&bytes, CHECKPOINT_MAGIC)?;
        if frame.previous != 0 || frame.len != checkpoint_len - HEADER as u64 {
            return Err(Error::Corrupt);
        }
        let mut reader = Reader::new(
            storage,
            Region::Checkpoint,
            HEADER as u64,
            checkpoint_len,
            &mut buffer,
        );
        reader.checkpoint(&mut state)?;
        reader.finish(&frame.digest)?;
        if frame.root != state.root() {
            return Err(Error::Corrupt);
        }
        state.sequence = frame.sequence;
    }

    let checkpoint_sequence = state.sequence;
    let length = storage.len(Region::Log)?;
    let mut offset = 0;
    let mut last = None;
    while length - offset >= HEADER as u64 {
        storage.read_exact(Region::Log, offset, &mut bytes)?;
        let frame = Frame::decode(&bytes, LOG_MAGIC)?;
        if frame.previous >= frame.sequence
            || frame.len == 0
            || frame.len > MAX_LOG_FRAME_BYTES as u64
            || last.is_some_and(|last| frame.previous != last)
            || (last.is_none() && frame.previous > checkpoint_sequence)
        {
            return Err(Error::Corrupt);
        }
        let start = offset + HEADER as u64;
        if frame.len > length - start {
            break;
        }
        let end = start + frame.len;
        let mut reader = Reader::new(storage, Region::Log, start, end, &mut buffer);
        if frame.sequence <= checkpoint_sequence {
            reader.skip()?;
            reader.finish(&frame.digest)?;
            if frame.sequence == checkpoint_sequence && frame.root != state.root() {
                return Err(Error::Corrupt);
            }
        } else {
            if frame.previous != state.sequence {
                return Err(Error::Corrupt);
            }
            reader.replay(&mut state)?;
            reader.finish(&frame.digest)?;
            if frame.root != state.root() {
                return Err(Error::Corrupt);
            }
            state.sequence = frame.sequence;
        }
        last = Some(frame.sequence);
        offset = end;
    }
    if state.sequence == checkpoint_sequence {
        offset = 0;
    }
    if offset != length {
        storage.truncate(Region::Log, offset)?;
        storage.sync(Region::Log)?;
    }
    Ok((state, offset))
}

impl<S: Storage> Database<S> {
    /// Open storage, validate the checkpoint and WAL, and truncate a torn tail.
    /// The storage adapter must provide exclusive access to all three regions.
    pub fn open(mut storage: S, config: Config) -> Result<Self> {
        config.validate()?;
        let (state, log_bytes) = recover(&mut storage, config.checkpoint_buffer_bytes)?;
        Ok(Self {
            storage,
            config,
            snapshot: Snapshot::new(state, Shared::new(())),
            log_bytes,
            wal_buffer: Vec::new(),
            poisoned: false,
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.clone()
    }

    pub(crate) fn sequence(&self) -> u64 {
        self.snapshot.sequence()
    }

    pub fn begin(&self) -> Transaction {
        self.snapshot.begin()
    }

    pub fn config(&self) -> Config {
        self.config
    }

    pub fn hot_log_bytes(&self) -> u64 {
        self.log_bytes
    }

    pub fn should_checkpoint(&self) -> bool {
        self.log_bytes != 0 && self.log_bytes >= self.config.hot_log_bytes
    }

    pub fn into_storage(self) -> S {
        self.storage
    }

    /// Validate and commit one transaction. On [`Error::Conflict`], rerun the
    /// transaction against a fresh snapshot. On [`Error::Indeterminate`], reopen
    /// storage and reconcile the outcome before retrying the operation.
    pub fn commit(&mut self, tx: Transaction) -> Result<Commit> {
        let mut result = Vec::new();
        self.commit_group(core::iter::once(tx), &mut result);
        result.pop().expect("one result per transaction")
    }

    /// Groups compatible writers in input order. Each group uses one WAL sync.
    /// Each rejected writer has its own result and contributes no changes.
    pub fn commit_batch(
        &mut self,
        transactions: impl IntoIterator<Item = Transaction>,
    ) -> Vec<Result<Commit>> {
        let mut results = Vec::new();
        let mut transactions = transactions.into_iter().peekable();
        while transactions.peek().is_some() {
            self.commit_group(
                transactions
                    .by_ref()
                    .take(self.config.max_group_transactions),
                &mut results,
            );
        }
        results
    }

    fn commit_group(
        &mut self,
        txs: impl Iterator<Item = Transaction>,
        results: &mut Vec<Result<Commit>>,
    ) {
        if self.poisoned {
            results.extend(txs.map(|_| Err(Error::Poisoned)));
            return;
        }
        let first_result = results.len();
        let previous = self.sequence();
        self.wal_buffer.clear();
        self.wal_buffer.resize(HEADER, 0);
        let mut candidate = None;
        for tx in txs {
            let current = candidate.as_ref().unwrap_or(self.snapshot.state());
            let sequence = current.sequence;
            let result = if !tx.base.same_database(&self.snapshot) {
                Err(Error::ForeignTransaction)
            } else {
                tx.validate(current).and_then(|()| {
                    if !tx.dirty() {
                        return Ok(Commit { sequence });
                    }
                    let sequence = sequence.checked_add(1).ok_or(Error::Limit)?;
                    codec::encode_transaction(
                        &tx,
                        &mut self.wal_buffer,
                        self.config.max_transaction_bytes,
                    )?;
                    let candidate = candidate.get_or_insert_with(|| self.snapshot.state().clone());
                    tx.apply(candidate);
                    candidate.sequence = sequence;
                    Ok(Commit { sequence })
                })
            };
            results.push(result);
        }
        let Some(candidate) = candidate else { return };
        let snapshot = self.snapshot.advance(candidate);
        let frame = Frame {
            len: (self.wal_buffer.len() - HEADER) as u64,
            previous,
            sequence: snapshot.sequence(),
            root: snapshot.integrity_root(),
            digest: *blake3::hash(&self.wal_buffer[HEADER..]).as_bytes(),
        };
        match self.append(&frame) {
            Ok(()) => self.snapshot = snapshot,
            Err(error) => {
                for result in &mut results[first_result..] {
                    if result.is_ok() {
                        *result = Err(error);
                    }
                }
            }
        }
    }

    fn append(&mut self, frame: &Frame) -> Result<()> {
        let end = self
            .log_bytes
            .checked_add(self.wal_buffer.len() as u64)
            .ok_or(Error::Limit)?;
        self.wal_buffer[..HEADER].copy_from_slice(&frame.encode(LOG_MAGIC));
        let result = (|| -> core::result::Result<(), StorageError> {
            self.storage
                .write_all(Region::Log, self.log_bytes, &self.wal_buffer)?;
            self.storage.sync(Region::Log)
        })();
        if let Err(error) = result {
            self.poisoned = true;
            return Err(Error::Indeterminate(error));
        }
        self.log_bytes = end;
        Ok(())
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if self.log_bytes == 0 {
            return Ok(());
        }
        codec::write_checkpoint(
            &mut self.storage,
            self.snapshot.state(),
            self.snapshot.integrity_root(),
            self.config.checkpoint_buffer_bytes,
        )?;
        if let Err(error) = self
            .storage
            .truncate(Region::Log, 0)
            .and_then(|()| self.storage.sync(Region::Log))
        {
            self.poisoned = true;
            return Err(Error::Storage(error));
        }
        self.log_bytes = 0;
        Ok(())
    }

    pub fn checkpoint_if_needed(&mut self) -> Result<bool> {
        if self.should_checkpoint() {
            self.checkpoint()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
