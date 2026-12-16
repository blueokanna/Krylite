use alloc::{collections::VecDeque, vec::Vec};
use core::{
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

use crate::lock::{Mutex, RwLock};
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

const PUBLICATION_SLOTS: usize = 3;

struct Published {
    slots: [RwLock<Option<Snapshot>>; PUBLICATION_SLOTS],
    active: AtomicUsize,
}

impl Published {
    fn new(initial: Snapshot) -> Self {
        Self {
            slots: [
                RwLock::new(Some(initial)),
                RwLock::new(None),
                RwLock::new(None),
            ],
            active: AtomicUsize::new(0),
        }
    }

    fn load(&self) -> Snapshot {
        loop {
            let index = self.active.load(Ordering::Acquire);
            let snapshot = self.slots[index].try_read().and_then(|slot| {
                if index == self.active.load(Ordering::Acquire) {
                    slot.as_ref().cloned()
                } else {
                    None
                }
            });
            if index != self.active.load(Ordering::Acquire) {
                drop(self.retire(index));
            }
            if let Some(snapshot) = snapshot {
                return snapshot;
            }
            core::hint::spin_loop();
        }
    }

    fn retire(&self, index: usize) -> Option<Snapshot> {
        let mut slot = self.slots[index].try_write()?;
        if index == self.active.load(Ordering::Acquire) {
            return None;
        }
        slot.take()
    }

    fn publish(&self, next: Snapshot) -> [Option<Snapshot>; 2] {
        let previous = self.active.load(Ordering::Relaxed);
        loop {
            for offset in 1..PUBLICATION_SLOTS {
                let index = (previous + offset) % PUBLICATION_SLOTS;
                if let Some(mut slot) = self.slots[index].try_write() {
                    let obsolete = slot.replace(next);
                    // Retiring readers must see the new active index when they acquire this slot.
                    self.active.store(index, Ordering::Release);
                    drop(slot);
                    return [obsolete, self.retire(previous)];
                }
            }
            core::hint::spin_loop();
        }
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
            let old =
                (previous != writer.sequence()).then(|| self.current.publish(writer.snapshot()));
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

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, thread, time::Duration};

    use super::*;
    use crate::model::State;

    #[test]
    fn publishes_twice_while_a_reader_holds_the_original_slot() {
        let initial = Snapshot::new(State::default(), Shared::new(()));
        let retired = initial.downgrade();
        let first = initial.advance(State {
            sequence: 1,
            ..State::default()
        });
        let second = initial.advance(State {
            sequence: 2,
            ..State::default()
        });
        let published = Published::new(initial);
        let original_reader = published.slots[0].try_read().unwrap();
        let (done, progress) = mpsc::channel();

        thread::scope(|scope| {
            let published = &published;
            scope.spawn(move || {
                drop(published.publish(first));
                drop(published.publish(second));
                done.send(published.load().sequence()).unwrap();
            });
            let result = progress.recv_timeout(Duration::from_secs(5));
            drop(original_reader);
            assert_eq!(result, Ok(2));
        });
        drop(published.retire(0));
        assert!(retired.upgrade().is_none());
    }
}
