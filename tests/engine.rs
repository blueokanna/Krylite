use std::collections::BTreeMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use krylite::{
    Config, Database, Error, MemoryStorage, Output, Region, SharedDatabase, Statement, Storage,
    StorageError, Transaction, Value,
};

const CREATE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, value INTEGER)";

fn sql(tx: &mut Transaction, query: &str) -> Output {
    Statement::prepare(query).unwrap().execute(tx, &[]).unwrap()
}

fn create<S: Storage>(db: &mut Database<S>) {
    let mut tx = db.begin();
    sql(&mut tx, CREATE);
    db.commit(tx).unwrap();
}

fn insert(tx: &mut Transaction, key: i64, value: i64) {
    tx.insert("t", vec![Value::Integer(key), Value::Integer(value)])
        .unwrap();
}

#[test]
fn disjoint_writers_merge_while_write_skew_and_phantoms_conflict() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    create(&mut db);
    let before = db.snapshot();
    let (mut a, mut b) = (before.begin(), before.begin());
    insert(&mut a, 1, 10);
    insert(&mut b, 2, 20);
    assert!(
        db.commit_batch([a, b])
            .into_iter()
            .all(|result| result.is_ok())
    );
    assert_eq!(before.count("t"), Ok(0));

    let (mut a, mut b) = (db.begin(), db.begin());
    assert!(a.get("t", 2).unwrap().is_some());
    assert!(b.get("t", 1).unwrap().is_some());
    a.delete("t", 1).unwrap();
    b.delete("t", 2).unwrap();
    let results = db.commit_batch([a, b]);
    assert!(results[0].is_ok());
    assert_eq!(results[1], Err(Error::Conflict));

    let (mut range, mut writer) = (db.begin(), db.begin());
    assert_eq!(
        range.scan("t", 5..=7, false, |_, _| ControlFlow::Break(())),
        Ok(ControlFlow::Continue(()))
    );
    insert(&mut range, 4, 40);
    insert(&mut writer, 6, 60);
    db.commit(writer).unwrap();
    assert_eq!(db.commit(range), Err(Error::Conflict));

    let (mut range, mut disjoint) = (db.begin(), db.begin());
    let _ = range
        .scan("t", 2..=6, false, |_, _| ControlFlow::<()>::Continue(()))
        .unwrap();
    insert(&mut range, 8, 80);
    insert(&mut disjoint, i64::MIN, 90);
    insert(&mut disjoint, 7, 70);
    db.commit(disjoint).unwrap();
    assert!(db.commit(range).is_ok());

    let (mut absent, mut ddl) = (db.begin(), db.begin());
    assert_eq!(absent.get("new_table", 1), Err(Error::NoSuchTable));
    sql(&mut ddl, "CREATE TABLE new_table (id INTEGER PRIMARY KEY)");
    db.commit(ddl).unwrap();
    assert_eq!(db.commit(absent), Err(Error::Conflict));

    let other = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    assert_eq!(db.commit(other.begin()), Err(Error::ForeignTransaction));
}

#[test]
fn early_range_exit_validates_only_the_observed_prefix_or_suffix() {
    fn run(descending: bool, changed: i64, read_full_range_first: bool) -> krylite::Result<()> {
        let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
        create(&mut db);
        let mut seed = db.begin();
        insert(&mut seed, 5, 50);
        db.commit(seed).unwrap();

        let mut reader = db.begin();
        if read_full_range_first {
            assert_eq!(reader.count_range("t", 1..=9), Ok(1));
        }
        assert_eq!(
            reader.scan("t", 1..=9, descending, |key, _| ControlFlow::Break(key)),
            Ok(ControlFlow::Break(5))
        );
        insert(&mut reader, 20, 20);
        let mut writer = db.begin();
        insert(&mut writer, changed, 0);
        db.commit(writer).unwrap();
        db.commit(reader).map(|_| ())
    }

    assert_eq!(run(false, 8, false), Ok(()));
    assert_eq!(run(false, 2, false), Err(Error::Conflict));
    assert_eq!(run(true, 2, false), Ok(()));
    assert_eq!(run(true, 8, false), Err(Error::Conflict));
    assert_eq!(run(false, 8, true), Err(Error::Conflict));
}

#[test]
fn large_point_read_sets_validate_across_changed_tree_shapes() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    create(&mut db);
    let mut seed = db.begin();
    for key in (-128..=128).step_by(2) {
        insert(&mut seed, key, key);
    }
    db.commit(seed).unwrap();

    let base = db.snapshot();
    let observe_shared_keys = || {
        let mut tx = base.begin();
        for key in (-128..128).step_by(2).filter(|&key| key != 0) {
            assert!(tx.get("t", key).unwrap().is_some());
        }
        assert!(tx.get("t", -129).unwrap().is_none());
        tx
    };
    let mut disjoint = observe_shared_keys();
    for key in 500..564 {
        insert(&mut disjoint, key, key);
    }
    let mut inserted = observe_shared_keys();
    assert!(inserted.get("t", -127).unwrap().is_none());
    let mut replaced = observe_shared_keys();
    assert!(replaced.get("t", 0).unwrap().is_some());
    let mut deleted = observe_shared_keys();
    assert!(deleted.get("t", 128).unwrap().is_some());

    let mut writer = db.begin();
    insert(&mut writer, i64::MIN, -1);
    insert(&mut writer, -127, -127);
    writer
        .replace("t", vec![Value::Integer(0), Value::Integer(0)])
        .unwrap();
    assert!(writer.delete("t", 128).unwrap());
    insert(&mut writer, i64::MAX, 1);
    db.commit(writer).unwrap();

    assert!(db.commit(disjoint).is_ok());
    assert_eq!(db.commit(inserted), Err(Error::Conflict));
    assert_eq!(db.commit(replaced), Err(Error::Conflict));
    assert_eq!(db.commit(deleted), Err(Error::Conflict));
    assert!(db.snapshot().get("t", 500).unwrap().is_some());
}

#[test]
fn checkpoint_streams_large_values_from_only_the_current_version() {
    let config = Config {
        checkpoint_buffer_bytes: 31,
        ..Config::default()
    };
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    let original = (0..5013).map(|i| (i % 253) as u8).collect::<Vec<_>>();
    let mut tx = db.begin();
    sql(
        &mut tx,
        "CREATE TABLE blobs (id INTEGER PRIMARY KEY, data BLOB)",
    );
    tx.insert("blobs", vec![Value::Integer(1), Value::Blob(original)])
        .unwrap();
    db.commit(tx).unwrap();
    let pinned = db.snapshot();

    let mut tx = db.begin();
    tx.delete("blobs", 1).unwrap();
    let current = (0..9127).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    tx.insert(
        "blobs",
        vec![Value::Integer(2), Value::Blob(current.clone())],
    )
    .unwrap();
    db.commit(tx).unwrap();
    let root = db.snapshot().integrity_root();
    db.checkpoint().unwrap();
    let reopened = Database::open(db.into_storage(), config)
        .unwrap()
        .snapshot();
    assert_eq!(reopened.integrity_root(), root);
    assert_eq!(reopened.get("blobs", 1), Ok(None));
    assert_eq!(
        reopened.get("blobs", 2).unwrap().unwrap()[1],
        Value::Blob(current)
    );
    assert!(pinned.get("blobs", 1).unwrap().is_some());
}

#[test]
fn merkle_root_is_order_independent_and_matches_wal_and_checkpoint_recovery() {
    let config = Config {
        checkpoint_buffer_bytes: 37,
        hot_log_bytes: 1,
        ..Config::default()
    };
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    let mut reverse = Database::open(MemoryStorage::default(), config).unwrap();
    create(&mut db);
    create(&mut reverse);
    let mut key = 0_u64;
    let mut reference = BTreeMap::new();
    for index in 0..1200 {
        key = key.wrapping_mul(6364136223846793005).wrapping_add(1);
        reference.insert(key as i64, index);
    }
    reference.insert(i64::MIN, 10);
    reference.insert(i64::MAX, 20);
    let mut forward_tx = db.begin();
    let mut reverse_tx = reverse.begin();
    for (&key, &value) in &reference {
        insert(&mut forward_tx, key, value);
    }
    for (&key, &value) in reference.iter().rev() {
        insert(&mut reverse_tx, key, value);
    }
    db.commit(forward_tx).unwrap();
    reverse.commit(reverse_tx).unwrap();
    assert_eq!(
        db.snapshot().integrity_root(),
        reverse.snapshot().integrity_root()
    );
    let mut deletion = db.begin();
    for key in reference.keys().copied().step_by(3).collect::<Vec<_>>() {
        assert_eq!(deletion.delete("t", key), Ok(true));
        reference.remove(&key);
    }
    db.commit(deletion).unwrap();
    let root = db.snapshot().integrity_root();
    let mut db = Database::open(db.into_storage(), config).unwrap();
    assert_eq!(db.snapshot().integrity_root(), root);
    assert_eq!(db.checkpoint_if_needed(), Ok(true));
    assert_eq!(db.hot_log_bytes(), 0);
    let db = Database::open(db.into_storage(), config).unwrap();
    assert_eq!(db.snapshot().integrity_root(), root);
    let mut actual = Vec::new();
    let _ = db
        .snapshot()
        .scan("T", i64::MIN..=i64::MAX, true, |key, row| {
            actual.push((key, row[1].clone()));
            ControlFlow::<()>::Continue(())
        })
        .unwrap();
    assert_eq!(
        actual,
        reference
            .into_iter()
            .rev()
            .map(|(key, value)| (key, Value::Integer(value)))
            .collect::<Vec<_>>()
    );
}

#[derive(Clone, Default)]
enum Fault {
    #[default]
    None,
    LogCut(u64),
    LogSync,
    PublishBefore,
    PublishAfter,
    LogReset,
    BlockLogSync(Arc<Barrier>, Arc<Barrier>),
}

#[derive(Default)]
struct FaultStorage {
    inner: MemoryStorage,
    fault: Arc<Mutex<Fault>>,
    log_syncs: usize,
}

impl Storage for FaultStorage {
    fn len(&mut self, region: Region) -> Result<u64, StorageError> {
        self.inner.len(region)
    }
    fn read_exact(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), StorageError> {
        self.inner.read_exact(region, offset, bytes)
    }
    fn write_all(&mut self, region: Region, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        if let Fault::LogCut(cut) = *self.fault.lock().unwrap()
            && region == Region::Log
            && offset + bytes.len() as u64 > cut
        {
            let count = cut.saturating_sub(offset) as usize;
            if count != 0 {
                self.inner.write_all(region, offset, &bytes[..count])?;
            }
            return Err(StorageError(90));
        }
        self.inner.write_all(region, offset, bytes)
    }
    fn truncate(&mut self, region: Region, len: u64) -> Result<(), StorageError> {
        if region == Region::Log && matches!(*self.fault.lock().unwrap(), Fault::LogReset) {
            return Err(StorageError(90));
        }
        self.inner.truncate(region, len)
    }
    fn sync(&mut self, region: Region) -> Result<(), StorageError> {
        if region == Region::Log {
            self.log_syncs += 1;
            let fault = self.fault.lock().unwrap().clone();
            match fault {
                Fault::LogSync => return Err(StorageError(90)),
                Fault::BlockLogSync(entered, release) => {
                    entered.wait();
                    release.wait();
                }
                _ => {}
            }
        }
        self.inner.sync(region)
    }
    fn publish_checkpoint(&mut self) -> Result<(), StorageError> {
        match *self.fault.lock().unwrap() {
            Fault::PublishBefore => Err(StorageError(90)),
            Fault::PublishAfter => {
                self.inner.publish_checkpoint()?;
                Err(StorageError(90))
            }
            _ => self.inner.publish_checkpoint(),
        }
    }
}

#[test]
fn every_torn_append_prefix_recovers_the_previous_group() {
    let mut baseline = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    create(&mut baseline);
    let before = baseline.hot_log_bytes();
    let baseline = baseline.into_storage();
    let mut complete = Database::open(baseline.clone(), Config::default()).unwrap();
    let mut tx = complete.begin();
    insert(&mut tx, 1, 7);
    complete.commit(tx).unwrap();
    for cut in before..complete.hot_log_bytes() {
        let mut db = Database::open(
            FaultStorage {
                inner: baseline.clone(),
                ..FaultStorage::default()
            },
            Config::default(),
        )
        .unwrap();
        let previous = db.snapshot();
        let storage = db.into_storage();
        let handle = storage.fault.clone();
        db = Database::open(storage, Config::default()).unwrap();
        *handle.lock().unwrap() = Fault::LogCut(cut);
        let mut tx = db.begin();
        insert(&mut tx, 1, 7);
        assert_eq!(db.commit(tx), Err(Error::Indeterminate(StorageError(90))));
        assert_eq!(db.commit(db.begin()), Err(Error::Poisoned));
        assert_eq!(db.snapshot().integrity_root(), previous.integrity_root());
        *handle.lock().unwrap() = Fault::None;
        let recovered = Database::open(db.into_storage(), Config::default()).unwrap();
        assert_eq!(recovered.snapshot().count("t"), Ok(0), "cut at {cut}");
        assert_eq!(recovered.hot_log_bytes(), before);
    }
}

#[test]
fn failed_sync_is_indeterminate_and_corrupt_complete_frames_fail_closed() {
    let storage = FaultStorage::default();
    let fault = storage.fault.clone();
    let mut db = Database::open(storage, Config::default()).unwrap();
    create(&mut db);
    *fault.lock().unwrap() = Fault::LogSync;
    let mut tx = db.begin();
    insert(&mut tx, 1, 7);
    assert_eq!(db.commit(tx), Err(Error::Indeterminate(StorageError(90))));
    assert_eq!(db.snapshot().count("t"), Ok(0));
    *fault.lock().unwrap() = Fault::None;
    let storage = db.into_storage();
    let recovered = Database::open(storage, Config::default()).unwrap();
    assert_eq!(recovered.snapshot().count("t"), Ok(1));
    let mut storage = recovered.into_storage();
    let last = storage.len(Region::Log).unwrap() - 1;
    let mut byte = [0];
    storage.read_exact(Region::Log, last, &mut byte).unwrap();
    storage
        .write_all(Region::Log, last, &[byte[0] ^ 1])
        .unwrap();
    assert!(matches!(
        Database::open(storage, Config::default()),
        Err(Error::Corrupt)
    ));
}

#[test]
fn checkpoint_recovers_when_publication_or_log_reset_is_interrupted() {
    for interruption in [Fault::PublishBefore, Fault::PublishAfter, Fault::LogReset] {
        let storage = FaultStorage::default();
        let fault = storage.fault.clone();
        let mut db = Database::open(storage, Config::default()).unwrap();
        create(&mut db);
        db.checkpoint().unwrap();
        let mut tx = db.begin();
        insert(&mut tx, 2, 3);
        db.commit(tx).unwrap();
        let snapshot = db.snapshot();
        *fault.lock().unwrap() = interruption;
        assert_eq!(db.checkpoint(), Err(Error::Storage(StorageError(90))));
        *fault.lock().unwrap() = Fault::None;
        let mut db = Database::open(db.into_storage(), Config::default()).unwrap();
        assert_eq!(db.snapshot().sequence(), snapshot.sequence());
        assert_eq!(db.snapshot().integrity_root(), snapshot.integrity_root());
        let mut tx = db.begin();
        insert(&mut tx, 4, 5);
        db.commit(tx).unwrap();
        let db = Database::open(db.into_storage(), Config::default()).unwrap();
        assert_eq!(db.snapshot().count("t"), Ok(2));
    }
}

#[test]
fn group_commits_publish_only_after_sync_and_queue_remains_live() {
    struct WakeFlag(AtomicBool);
    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    let storage = FaultStorage::default();
    let fault = storage.fault.clone();
    let mut db = Database::open(storage, Config::default()).unwrap();
    create(&mut db);
    let shared = SharedDatabase::new(db);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    *fault.lock().unwrap() = Fault::BlockLogSync(entered.clone(), release.clone());
    let mut left = shared.begin();
    let mut right = shared.begin();
    insert(&mut left, 1, 10);
    insert(&mut right, 2, 20);
    let mut left = shared.submit(left).ok().unwrap();
    let right = shared.submit(right).ok().unwrap();
    let woke = Arc::new(WakeFlag(AtomicBool::new(false)));
    let waker = Waker::from(woke.clone());
    let mut context = Context::from_waker(&waker);
    assert_eq!(
        Future::poll(Pin::new(&mut left), &mut context),
        Poll::Pending
    );
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| shared.try_flush_pending());
        entered.wait();
        let old = shared.snapshot();
        assert_eq!(old.count("t"), Ok(0));
        assert_eq!(left.poll(), None);
        assert_eq!(right.poll(), None);
        assert_eq!(shared.try_flush_pending(), Err(Error::Busy));
        let mut queued = shared.begin();
        insert(&mut queued, 3, 30);
        let queued = shared.submit(queued).ok().unwrap();
        *fault.lock().unwrap() = Fault::None;
        release.wait();
        assert_eq!(writer.join().unwrap(), Ok(2));
        assert_eq!(old.count("t"), Ok(0));
        assert_eq!(shared.snapshot().count("t"), Ok(2));
        assert!(left.poll().unwrap().is_ok());
        assert!(woke.0.load(Ordering::Acquire));
        assert!(right.poll().unwrap().is_ok());
        assert_eq!(shared.try_flush_pending(), Ok(1));
        assert!(queued.poll().unwrap().is_ok());
        assert_eq!(shared.snapshot().count("t"), Ok(3));
    });
}

#[test]
fn waiting_queue_can_exceed_the_wal_group_size() {
    let config = Config {
        max_group_transactions: 2,
        ..Config::default()
    };
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    create(&mut db);
    let shared = SharedDatabase::with_queue_capacity(db, NonZeroUsize::new(5).unwrap());
    let mut receipts = Vec::new();
    for key in 1..=5 {
        let mut tx = shared.begin();
        insert(&mut tx, key, key * 10);
        receipts.push(shared.submit(tx).ok().unwrap());
    }
    let mut tx = shared.begin();
    insert(&mut tx, 6, 60);
    let mut returned = shared.submit(tx).err().expect("queue is full");
    assert_eq!(
        returned.get("t", 6).unwrap(),
        Some(&[Value::Integer(6), Value::Integer(60)][..])
    );
    assert_eq!(shared.pending_count(), 5);
    assert_eq!(shared.try_flush_pending(), Ok(2));
    assert_eq!(shared.pending_count(), 3);
    assert!(receipts[0].poll().unwrap().is_ok());
    assert!(receipts[1].poll().unwrap().is_ok());
    assert!(receipts[2..].iter().all(|receipt| receipt.poll().is_none()));
    receipts.push(shared.submit(returned).ok().unwrap());
    assert_eq!(shared.try_flush_pending(), Ok(2));
    assert_eq!(shared.try_flush_pending(), Ok(2));
    assert_eq!(shared.try_flush_pending(), Ok(0));
    assert_eq!(shared.snapshot().count("t"), Ok(6));
    assert_eq!(
        receipts
            .iter()
            .map(|receipt| receipt.poll().unwrap().unwrap().sequence)
            .collect::<Vec<_>>(),
        [2, 3, 4, 5, 6, 7]
    );
}

#[test]
fn two_hundred_waiting_writers_and_pinned_readers_preserve_snapshot_boundaries() {
    let storage = FaultStorage::default();
    let fault = storage.fault.clone();
    let mut db = Database::open(storage, Config::default()).unwrap();
    create(&mut db);
    let shared = SharedDatabase::with_queue_capacity(db, NonZeroUsize::new(200).unwrap());
    let receipts: Vec<_> = (1..=200)
        .map(|key| {
            let mut tx = shared.begin();
            insert(&mut tx, key, key);
            shared.submit(tx).ok().unwrap()
        })
        .collect();
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    *fault.lock().unwrap() = Fault::BlockLogSync(entered.clone(), release.clone());
    let readers = std::thread::scope(|scope| {
        let writer = scope.spawn(|| shared.try_flush_pending());
        entered.wait();
        let readers: Vec<_> = (0..200).map(|_| shared.snapshot()).collect();
        let hidden = readers.iter().all(|snapshot| snapshot.count("t") == Ok(0));
        let pending = receipts.iter().all(|receipt| receipt.poll().is_none());
        *fault.lock().unwrap() = Fault::None;
        release.wait();
        assert_eq!(writer.join().unwrap(), Ok(64));
        assert!(hidden && pending);
        readers
    });
    assert_eq!(shared.pending_count(), 136);
    assert_eq!(shared.snapshot().count("t"), Ok(64));
    assert_eq!(shared.try_flush_pending(), Ok(64));
    assert_eq!(shared.try_flush_pending(), Ok(64));
    assert_eq!(shared.try_flush_pending(), Ok(8));
    assert_eq!(shared.snapshot().count("t"), Ok(200));
    assert!(readers.iter().all(|snapshot| snapshot.count("t") == Ok(0)));
    for (offset, receipt) in receipts.iter().enumerate() {
        assert_eq!(receipt.poll().unwrap().unwrap().sequence, offset as u64 + 2);
    }
}

#[test]
fn rebased_multi_key_edit_matches_replay_across_sign_boundary() {
    let config = Config::default();
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    create(&mut db);
    let mut seed = db.begin();
    for key in [i64::MIN, -55, -4, -2, -1, 0, 2, 3, 95, i64::MAX] {
        insert(&mut seed, key, 20);
    }
    db.commit(seed).unwrap();

    let mut first = db.begin();
    let mut second = db.begin();
    first.delete("t", -2).unwrap();
    insert(&mut first, -3, 30);
    insert(&mut first, 1, 10);
    for key in [i64::MIN, -4, -1, 0, 3, i64::MAX] {
        assert!(second.delete("t", key).unwrap());
    }
    for key in [i64::MIN + 1, -53, -50, -5, 5, 6, i64::MAX - 1] {
        insert(&mut second, key, 40);
    }
    second
        .replace("t", vec![Value::Integer(2), Value::Integer(99)])
        .unwrap();
    assert!(
        db.commit_batch([first, second])
            .iter()
            .all(|result| result.is_ok())
    );
    let before = db.snapshot();
    let replayed = Database::open(db.into_storage(), config)
        .unwrap()
        .snapshot();
    assert_eq!(before.integrity_root(), replayed.integrity_root());
    let mut keys = Vec::new();
    let _ = replayed
        .scan("t", i64::MIN..=i64::MAX, false, |key, _| {
            keys.push(key);
            ControlFlow::<()>::Continue(())
        })
        .unwrap();
    assert_eq!(
        keys,
        [
            i64::MIN + 1,
            -55,
            -53,
            -50,
            -5,
            -3,
            1,
            2,
            5,
            6,
            95,
            i64::MAX - 1
        ]
    );
}

#[test]
fn per_transaction_limits_isolate_rejected_writers() {
    let config = Config {
        max_transaction_bytes: 80,
        max_group_transactions: 2,
        ..Config::default()
    };
    let mut db = Database::open(FaultStorage::default(), config).unwrap();
    create(&mut db);
    let mut large = db.begin();
    large
        .replace("t", vec![Value::Integer(1), Value::Blob(vec![0; 100])])
        .unwrap();
    let mut a = db.begin();
    let mut b = db.begin();
    insert(&mut a, 2, 20);
    insert(&mut b, 3, 30);
    let results = db.commit_batch([large, a, b]);
    assert_eq!(results[0], Err(Error::Limit));
    assert!(results[1].is_ok());
    assert!(results[2].is_ok());
    assert_eq!(db.snapshot().count("t"), Ok(2));
    assert_eq!(db.into_storage().log_syncs, 3);
}

#[test]
fn mixed_edits_match_ordered_map_across_views_replay_and_checkpoints() {
    let config = Config {
        checkpoint_buffer_bytes: 31,
        ..Config::default()
    };
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    create(&mut db);
    let mut expected = BTreeMap::new();
    let mut seed = 11_u64;
    for round in 0..48 {
        let mut tx = db.begin();
        for step in 0..128 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let key = ((seed >> 16) % 257) as i64 - 128;
            let value = seed as i64;
            match seed >> 61 {
                0 | 1 => assert_eq!(
                    tx.delete("t", key).unwrap(),
                    expected.remove(&key).is_some()
                ),
                2 => {
                    let key = expected.last_key_value().map_or(1, |(&key, _)| key + 1);
                    assert_eq!(
                        tx.insert("t", vec![Value::Null, Value::Integer(value)]),
                        Ok(key)
                    );
                    expected.insert(key, value);
                }
                3 => {
                    if let Some((largest, _)) = expected.pop_last() {
                        assert!(tx.delete("t", largest).unwrap());
                    }
                }
                _ => {
                    tx.replace("t", vec![Value::Integer(key), Value::Integer(value)])
                        .unwrap();
                    expected.insert(key, value);
                }
            }
            let actual = tx.get("t", key).unwrap().map(|row| row[1].clone());
            assert_eq!(actual, expected.get(&key).copied().map(Value::Integer));
            if step % 17 == 16 {
                let end = key + 40;
                let count = expected.range(key..=end).count() as u64;
                assert_eq!(tx.count_range("t", key..=end), Ok(count));
            }
        }
        db.commit(tx).unwrap();
        let root = db.snapshot().integrity_root();
        if round % 7 == 6 {
            db.checkpoint().unwrap();
        }
        db = Database::open(db.into_storage(), config).unwrap();
        let snapshot = db.snapshot();
        assert_eq!(snapshot.integrity_root(), root);
        let mut actual = BTreeMap::new();
        let _ = snapshot
            .scan("t", i64::MIN..=i64::MAX, false, |key, row| {
                let Value::Integer(value) = row[1] else {
                    panic!("integer payload expected")
                };
                actual.insert(key, value);
                ControlFlow::<()>::Continue(())
            })
            .unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn hot_key_conflicts_retry_without_lost_increments() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    create(&mut db);
    let mut initial = db.begin();
    insert(&mut initial, 1, 0);
    db.commit(initial).unwrap();
    let mut remaining = 64;
    while remaining != 0 {
        let contenders: Vec<_> = (0..remaining)
            .map(|_| {
                let mut tx = db.begin();
                let Value::Integer(counter) = tx.get("t", 1).unwrap().unwrap()[1] else {
                    unreachable!()
                };
                tx.replace("t", vec![Value::Integer(1), Value::Integer(counter + 1)])
                    .unwrap();
                tx
            })
            .collect();
        let results = db.commit_batch(contenders);
        assert!(results[0].is_ok());
        assert!(
            results[1..]
                .iter()
                .all(|result| *result == Err(Error::Conflict))
        );
        remaining -= 1;
    }
    let db = Database::open(db.into_storage(), Config::default()).unwrap();
    assert_eq!(
        db.snapshot().get("t", 1).unwrap().unwrap()[1],
        Value::Integer(64)
    );
}

#[test]
fn idle_publication_releases_unpinned_versions() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    create(&mut db);
    let shared = SharedDatabase::new(db);
    let retired = shared.snapshot().downgrade();
    let mut tx = shared.begin();
    insert(&mut tx, 1, 10);
    let receipt = shared.submit(tx).ok().unwrap();
    assert_eq!(shared.try_flush_pending(), Ok(1));
    assert!(receipt.poll().unwrap().is_ok());
    assert!(retired.upgrade().is_none());

    let pinned = shared.snapshot();
    let weak = pinned.downgrade();
    let mut tx = shared.begin();
    tx.delete("t", 1).unwrap();
    let receipt = shared.submit(tx).ok().unwrap();
    assert_eq!(shared.try_flush_pending(), Ok(1));
    assert!(receipt.poll().unwrap().is_ok());
    assert_eq!(shared.snapshot().count("t"), Ok(0));
    assert_eq!(weak.upgrade().unwrap().get("t", 1), pinned.get("t", 1));
    assert_eq!(pinned.count("t"), Ok(1));
    drop(pinned);
    assert!(weak.upgrade().is_none());
}

#[test]
fn publication_advances_under_continuous_snapshot_acquisition() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    create(&mut db);
    let db = SharedDatabase::new(db);
    let stop = AtomicBool::new(false);
    let ready = Barrier::new(17);
    let completed = AtomicUsize::new(0);
    let (done, progress) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| {
                let mut previous = 1;
                ready.wait();
                while !stop.load(Ordering::Acquire) {
                    let snapshot = db.snapshot();
                    assert!(snapshot.sequence() >= previous);
                    assert_eq!(snapshot.count("t"), Ok(snapshot.sequence() - 1));
                    previous = snapshot.sequence();
                }
            });
        }
        let shared = &db;
        let start = &ready;
        let completed = &completed;
        scope.spawn(move || {
            start.wait();
            for key in 1..=256 {
                let mut tx = shared.begin();
                insert(&mut tx, key, key);
                let receipt = shared.submit(tx).ok().unwrap();
                assert_eq!(shared.try_flush_pending(), Ok(1));
                assert_eq!(receipt.poll().unwrap().unwrap().sequence, key as u64 + 1);
                completed.store(key as usize, Ordering::Relaxed);
            }
            let _ = done.send(());
        });
        let result = progress.recv_timeout(Duration::from_secs(15));
        let sequence = db.snapshot().sequence();
        let completed = completed.load(Ordering::Relaxed);
        stop.store(true, Ordering::Release);
        assert!(
            result.is_ok(),
            "publication timed out at sequence {sequence} after {completed} receipts: {result:?}"
        );
    });
    assert_eq!(db.snapshot().count("t"), Ok(256));
}

#[test]
fn memory_storage_rejects_unrepresentable_lengths_without_changing_the_prefix() {
    let mut storage = MemoryStorage::default();
    storage.write_all(Region::Log, 0, b"abc").unwrap();
    assert!(storage.truncate(Region::Log, u64::MAX).is_err());
    assert!(storage.write_all(Region::Log, u64::MAX - 1, b"z").is_err());
    assert_eq!(storage.len(Region::Log), Ok(3));
    let mut bytes = [0; 3];
    storage.read_exact(Region::Log, 0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"abc");
}

#[test]
fn replay_respects_repeated_keys_and_table_changes_inside_one_frame() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    sql(&mut tx, CREATE);
    sql(
        &mut tx,
        "CREATE TABLE u (id INTEGER PRIMARY KEY, flag TEXT)",
    );
    for key in -300..=300 {
        insert(&mut tx, key, key);
    }
    db.commit(tx).unwrap();
    let mut first = db.begin();
    let mut second = db.begin();
    sql(&mut first, "INSERT INTO u VALUES (1,'first')");
    sql(&mut first, "DELETE FROM t WHERE id >= 0");
    sql(&mut second, "UPDATE t SET value=5 WHERE id < 0");
    sql(&mut second, "INSERT INTO u VALUES (2,'second')");
    let mut third = db.begin();
    insert(&mut third, 400, 123);
    third.delete("t", 400).unwrap();
    let mut fourth = db.begin();
    insert(&mut fourth, 400, 321);
    assert!(
        db.commit_batch([first, second, third, fourth])
            .iter()
            .all(Result::is_ok)
    );
    let snapshot = db.snapshot();
    let reopened = Database::open(db.into_storage(), Config::default())
        .unwrap()
        .snapshot();
    assert_eq!(snapshot.integrity_root(), reopened.integrity_root());
    assert_eq!(reopened.count("u"), Ok(2));
    assert_eq!(reopened.count("t"), Ok(301));
    assert_eq!(
        reopened.get("t", 400).unwrap().unwrap()[1],
        Value::Integer(321)
    );
}
