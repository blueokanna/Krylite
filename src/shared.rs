use alloc::{collections::VecDeque, vec::Vec};
use core::{
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

use spin::{Mutex, RwLock};

use crate::{Commit, Database, Error, Result, Shared, Snapshot, Storage, Transaction};

#[derive(Default)]
struct Completion {
    result: Option<Result<Commit>>,
    waker: Option<Waker>,
}

/// Awaitable completion for an accepted write. Progress is driven by `try_flush_pending`.
pub struct PendingCommit(Shared<Mutex<Completion>>);

impl PendingCommit {
    pub fn poll(&self) -> Option<Result<Commit>> {
        self.0.lock().result
    }

    fn finish(self, result: Result<Commit>) {
        let waker = {
            let mut completion = self.0.lock();
            completion.result = Some(result);
            completion.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Future for PendingCommit {
    type Output = Result<Commit>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let waker = context.waker().clone();
        let mut completion = self.0.lock();
        if let Some(result) = completion.result {
            return Poll::Ready(result);
        }
        let previous = completion.waker.replace(waker);
        drop(completion);
        drop(previous);
        Poll::Pending
    }
}

// A single publisher writes only to the inactive slot. Even if a reader is
// preempted while cloning, new readers can continue using the active slot.
// In particular, they never retry against a pending read-to-write upgrade.
struct Published {
    slots: [RwLock<Option<Snapshot>>; 2],
    active: AtomicUsize,
}

impl Published {
    fn new(initial: Snapshot) -> Self {
        Self {
            slots: [RwLock::new(Some(initial)), RwLock::new(None)],
            active: AtomicUsize::new(0),
        }
    }

    fn load(&self) -> Snapshot {
        loop {
            let index = self.active.load(Ordering::Acquire);
            if let Some(slot) = self.slots[index].try_read()
                && index == self.active.load(Ordering::Acquire)
                && let Some(snapshot) = slot.as_ref()
            {
                return snapshot.clone();
            }
            core::hint::spin_loop();
        }
    }

    // Publish before taking the old slot so that new readers can proceed while
    // an in-flight reader finishes cloning the old snapshot.
    fn publish(&self, next: Snapshot) -> Option<Snapshot> {
        let previous = self.active.load(Ordering::Relaxed);
        let index = previous ^ 1;
        *self.slots[index].write() = Some(next);
        self.active.store(index, Ordering::Release);
        self.slots[previous].write().take()
    }
}

/// Concurrent snapshot publication with a bounded many-producer commit queue.
/// Readers and producers never acquire the storage writer lock.
pub struct SharedDatabase<S> {
    current: Published,
    writer: Mutex<Database<S>>,
    pending: Mutex<VecDeque<(Transaction, PendingCommit)>>,
    queue_capacity: usize,
    group_capacity: usize,
}

impl<S: Storage> SharedDatabase<S> {
    pub fn new(database: Database<S>) -> Self {
        let capacity = NonZeroUsize::new(database.config().max_group_transactions)
            .expect("validated database configuration");
        Self::with_queue_capacity(database, capacity)
    }

    /// Size the waiting queue independently of the number of transactions per WAL sync.
    pub fn with_queue_capacity(database: Database<S>, capacity: NonZeroUsize) -> Self {
        let group_capacity = database.config().max_group_transactions;
        Self {
            current: Published::new(database.snapshot()),
            writer: Mutex::new(database),
            pending: Mutex::new(VecDeque::new()),
            queue_capacity: capacity.get(),
            group_capacity,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.current.load()
    }

    pub fn begin(&self) -> Transaction {
        Transaction::new(self.snapshot())
    }

    /// Number of queued transactions, excluding a group already owned by the writer.
    pub fn pending_count(&self) -> usize {
        self.pending.lock().len()
    }

    /// Returns ownership of `tx` when the queue is full.
    pub fn submit(&self, tx: Transaction) -> core::result::Result<PendingCommit, Transaction> {
        let completion = Shared::new(Mutex::new(Completion::default()));
        let mut pending = self.pending.lock();
        if pending.len() >= self.queue_capacity {
            return Err(tx);
        }
        pending.push_back((tx, PendingCommit(completion.clone())));
        Ok(PendingCommit(completion))
    }

    /// Drive one group. `Busy` means another caller owns the storage writer.
    pub fn try_flush_pending(&self) -> Result<usize> {
        let mut writer = self.writer.try_lock().ok_or(Error::Busy)?;
        let group: Vec<_> = {
            let mut pending = self.pending.lock();
            let count = pending.len().min(self.group_capacity);
            pending.drain(..count).collect()
        };
        let count = group.len();
        if count != 0 {
            let mut completions = Vec::with_capacity(count);
            let previous = writer.sequence();
            let results = writer.commit_batch(group.into_iter().map(|(tx, completion)| {
                completions.push(completion);
                tx
            }));
            let old = if previous != writer.sequence() {
                self.current.publish(writer.snapshot())
            } else {
                None
            };
            drop(writer);
            drop(old);
            for (completion, result) in completions.into_iter().zip(results) {
                completion.finish(result);
            }
        }
        Ok(count)
    }

    pub fn try_checkpoint_if_needed(&self) -> Result<bool> {
        self.writer
            .try_lock()
            .ok_or(Error::Busy)?
            .checkpoint_if_needed()
    }

    pub fn try_checkpoint(&self) -> Result<()> {
        self.writer.try_lock().ok_or(Error::Busy)?.checkpoint()
    }
}

impl<S> Drop for SharedDatabase<S> {
    fn drop(&mut self) {
        for (_, completion) in self.pending.get_mut().drain(..) {
            completion.finish(Err(Error::Closed));
        }
    }
}
