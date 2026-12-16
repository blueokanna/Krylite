#[path = "../../examples/support/mod.rs"]
mod file_storage;
mod mixed;
mod native;
#[cfg(all(windows, feature = "page-wal"))]
mod page_general;
#[cfg(all(windows, feature = "page-wal"))]
mod page_wal;
mod read_compute_write;
mod report;
mod sqlite_baseline;
mod steady;
mod support;

use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::{Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use file_storage::FileStorage;
use krylite::{Config, Database, Region, SharedDatabase, Statement, Storage, StorageError, Value};
use report::Sample;
use sqlite_baseline::Connection;
use support::{ScratchDir, block_on};

const CREATE: &str = "CREATE TABLE items (id INTEGER PRIMARY KEY, payload INTEGER)";
const INSERT: &str = "INSERT INTO items VALUES (?, ?)";
const READ: &str = "SELECT payload FROM items WHERE id = ?";
const READ_BATCH: &str = "SELECT id, payload FROM items WHERE id >= ? AND id <= ? ORDER BY id";
const COUNT: &str = "SELECT COUNT(*) FROM items";
const SEED: i64 = 4096;
const CHECKPOINT: &str = "PRAGMA wal_checkpoint(TRUNCATE)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pattern {
    Free,
    Fixed,
    Mixed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheduling {
    Direct,
    Serial,
    Adaptive,
}

#[derive(Clone, Copy)]
struct Workload {
    writers: usize,
    readers: usize,
    batches: usize,
    batch_size: usize,
    reads: usize,
    pattern: Pattern,
    scheduling: Scheduling,
}

impl Workload {
    fn validate(self) {
        assert!(
            self.writers
                .checked_add(self.readers)
                .is_some_and(|count| count > 0)
        );
        assert!(self.batch_size > 0);
        assert!(
            self.writers
                .checked_mul(self.batches)
                .and_then(|count| count.checked_mul(self.batch_size))
                .is_some_and(|rows| (rows as u64) < (i64::MAX - SEED) as u64),
            "write workload exceeds the rowid space"
        );
        assert!(self.writers == 0 || self.batches > 0);
        assert!(self.readers == 0 || self.reads > 0);
        let samples = self
            .readers
            .checked_mul(self.read_rounds())
            .and_then(|count| count.checked_mul(self.reads))
            .expect("read workload exceeds the sample count limit");
        if self.pattern != Pattern::Free {
            assert!(
                samples.checked_mul(self.batch_size).is_some(),
                "returned row count overflows usize"
            );
            assert!(
                self.writers > 0 && self.readers > 0 && self.batches > 0 && self.reads > 0,
                "mixed workloads require writers, readers, rounds, rows and queries"
            );
        }
        if self.pattern == Pattern::Fixed {
            assert!(
                self.batch_size <= SEED as usize,
                "fixed reads must fit the seed range"
            );
        }
    }

    fn read_rounds(self) -> usize {
        if self.pattern == Pattern::Free {
            1
        } else {
            self.batches
        }
    }

    fn expected_rows(self) -> u64 {
        SEED as u64 + (self.writers * self.batches * self.batch_size) as u64
    }
}

trait Session: Send {
    fn write(&mut self, start: i64, size: usize) -> u64;
    fn read(&mut self, id: i64) -> i64;
    fn read_batch(&mut self, start: i64, size: usize) -> bool;
    fn count(&mut self) -> u64;
    fn queue_waits(&self) -> u64 {
        0
    }
}

fn payload(id: i64) -> i64 {
    id.wrapping_mul(31).wrapping_add(7)
}

fn check_batch_row(start: i64, index: usize, id: i64, value: i64) {
    assert_eq!(id, start + index as i64, "wrong batch row key");
    assert_eq!(value, payload(id), "wrong batch row value");
}

fn complete_batch(expected: usize, actual: usize) -> bool {
    assert!(
        actual == 0 || actual == expected,
        "observed a partially committed batch ({actual}/{expected} rows)"
    );
    actual != 0
}

fn verify_contents(session: &mut impl Session, workload: Workload) {
    let count = workload.expected_rows();
    assert_eq!(session.count(), count);
    for offset in (0..count).step_by(256) {
        assert!(session.read_batch(offset as i64 + 1, (count - offset).min(256) as usize));
    }
}

struct BenchStorage<'a> {
    file: FileStorage,
    wal_syncs: Option<&'a Mutex<Vec<mixed::Window>>>,
}

impl Storage for BenchStorage<'_> {
    fn len(&mut self, region: Region) -> Result<u64, StorageError> {
        self.file.len(region)
    }

    fn read_exact(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), StorageError> {
        self.file.read_exact(region, offset, bytes)
    }

    fn write_all(&mut self, region: Region, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.file.write_all(region, offset, bytes)
    }

    fn truncate(&mut self, region: Region, len: u64) -> Result<(), StorageError> {
        self.file.truncate(region, len)
    }

    fn sync(&mut self, region: Region) -> Result<(), StorageError> {
        if let Some(wal_syncs) = self.wal_syncs.filter(|_| region == Region::Log) {
            let start = Instant::now();
            self.file.sync(region)?;
            let end = Instant::now();
            wal_syncs.lock().unwrap().push(mixed::Window { start, end });
        } else {
            self.file.sync(region)?;
        }
        Ok(())
    }

    fn publish_checkpoint(&mut self) -> Result<(), StorageError> {
        self.file.publish_checkpoint()
    }
}

struct Admission {
    capacity: usize,
    notifications: Mutex<()>,
    available: Condvar,
}

impl Admission {
    fn wait(&self, db: &SharedDatabase<BenchStorage<'_>>) {
        let _guard = self
            .available
            .wait_while(self.notifications.lock().unwrap(), |_| {
                db.pending_count() >= self.capacity
            })
            .unwrap();
    }

    fn notify(&self) {
        let _guard = self.notifications.lock().unwrap();
        self.available.notify_all();
    }
}

struct KryliteSession<'a, 'storage> {
    db: &'a SharedDatabase<BenchStorage<'storage>>,
    signal: &'a mpsc::SyncSender<()>,
    admission: &'a Admission,
    insert: Statement,
    read: Statement,
    batch: Statement,
    waits: u64,
}

impl KryliteSession<'_, '_> {
    fn wake_writer(&self) {
        match self.signal.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => {}
            Err(mpsc::TrySendError::Disconnected(())) => panic!("storage worker disconnected"),
        }
    }
}

impl Session for KryliteSession<'_, '_> {
    fn write(&mut self, start: i64, size: usize) -> u64 {
        let mut tx = self.db.begin();
        for id in start..start + size as i64 {
            self.insert
                .execute(&mut tx, &[Value::Integer(id), Value::Integer(payload(id))])
                .unwrap();
        }
        let pending = loop {
            match self.db.submit(tx) {
                Ok(pending) => break pending,
                Err(returned) => {
                    tx = returned;
                    self.wake_writer();
                    self.waits += 1;
                    self.admission.wait(self.db);
                }
            }
        };
        self.wake_writer();
        block_on(pending).unwrap();
        0
    }

    fn read(&mut self, id: i64) -> i64 {
        let mut value = None;
        self.read
            .query_each(&self.db.snapshot(), &[Value::Integer(id)], |row| {
                let Some(Value::Integer(payload)) = row.get(0) else {
                    panic!("incorrect payload type")
                };
                assert!(value.replace(*payload).is_none());
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        value.expect("missing query output")
    }

    fn count(&mut self) -> u64 {
        self.db.snapshot().count("items").unwrap()
    }

    fn read_batch(&mut self, start: i64, size: usize) -> bool {
        let snapshot = self.db.snapshot();
        let mut count = 0;
        self.batch
            .query_each(
                &snapshot,
                &[
                    Value::Integer(start),
                    Value::Integer(start + size as i64 - 1),
                ],
                |row| {
                    let (Some(Value::Integer(id)), Some(Value::Integer(value))) =
                        (row.get(0), row.get(1))
                    else {
                        panic!("incorrect batch result");
                    };
                    check_batch_row(start, count, *id, *value);
                    count += 1;
                    Ok(ControlFlow::Continue(()))
                },
            )
            .unwrap();
        complete_batch(size, count)
    }

    fn queue_waits(&self) -> u64 {
        self.waits
    }
}

fn bench_krylite(path: &Path, workload: Workload) -> Sample {
    let wal_syncs = Mutex::new(Vec::new());
    let defaults = Config::default();
    let grouped =
        workload.pattern != Pattern::Free || workload.writers > defaults.max_group_transactions;
    let default_group_size = if grouped {
        workload.writers.min(200)
    } else {
        defaults.max_group_transactions
    };
    let max_group_transactions =
        std::env::var("KRYLITE_WAL_GROUP_SIZE")
            .ok()
            .map_or(default_group_size, |value| {
                value
                    .parse()
                    .expect("KRYLITE_WAL_GROUP_SIZE must be a positive integer")
            });
    let config = Config {
        max_group_transactions,
        ..defaults
    };
    let storage = BenchStorage {
        file: FileStorage::open(path, path).unwrap(),
        wal_syncs: Some(&wal_syncs),
    };
    let mut db = Database::open(storage, config).unwrap();
    let mut tx = db.begin();
    Statement::prepare(CREATE)
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    db.commit(tx).unwrap();
    for first in (1..=SEED).step_by(128) {
        let mut seed = db.begin();
        for id in first..first + 128 {
            seed.insert(
                "items",
                vec![Value::Integer(id), Value::Integer(payload(id))],
            )
            .unwrap();
        }
        db.commit(seed).unwrap();
    }
    db.checkpoint().unwrap();
    wal_syncs.lock().unwrap().clear();
    let queue_capacity = std::env::var("KRYLITE_QUEUE_CAPACITY").ok().map_or_else(
        || {
            NonZeroUsize::new(if grouped {
                256
            } else {
                config.max_group_transactions
            })
            .unwrap()
        },
        |value| {
            value
                .parse()
                .expect("KRYLITE_QUEUE_CAPACITY must be a positive integer")
        },
    );
    let admission = Admission {
        capacity: queue_capacity.get(),
        notifications: Mutex::new(()),
        available: Condvar::new(),
    };
    let group_target = workload
        .writers
        .min(if workload.scheduling == Scheduling::Serial {
            1
        } else {
            usize::MAX
        })
        .min(config.max_group_transactions)
        .min(queue_capacity.get());
    let group_window = Duration::from_micros(std::env::var("KRYLITE_GROUP_WINDOW_US").ok().map_or(
        100,
        |value| {
            value
                .parse()
                .expect("KRYLITE_GROUP_WINDOW_US must be a nonnegative integer")
        },
    ));
    let db = SharedDatabase::with_queue_capacity(db, queue_capacity);
    let (groups, (mut sample, reads)) = std::thread::scope(|scope| {
        let (signal, notified) = mpsc::sync_channel(1);
        let db = &db;
        let admission = &admission;
        let writer = scope.spawn(move || {
            let mut groups = 0;
            while notified.recv().is_ok() {
                while db.pending_count() != 0 {
                    let started = Instant::now();
                    while db.pending_count() < group_target && started.elapsed() < group_window {
                        std::thread::yield_now();
                    }
                    groups += usize::from(db.try_flush_pending().unwrap() != 0);
                    admission.notify();
                }
            }
            groups
        });
        let reads = mixed::run(workload, false, || KryliteSession {
            db,
            signal: &signal,
            admission,
            insert: Statement::prepare(INSERT).unwrap(),
            read: Statement::prepare(READ).unwrap(),
            batch: Statement::prepare(READ_BATCH).unwrap(),
            waits: 0,
        });
        drop(signal);
        (writer.join().unwrap(), reads)
    });
    println!(
        "Krylite synced {groups} WAL groups for {} write transactions, queue {}, group limit {}, coalescing window {} us",
        workload.writers * workload.batches,
        queue_capacity,
        config.max_group_transactions,
        group_window.as_micros()
    );
    let syncs = wal_syncs.lock().unwrap();
    assert_eq!(syncs.len(), groups);
    sample.groups = groups;
    sample.inside_sync = mixed::reads_inside_wal_sync(&reads, &syncs);
    drop(syncs);
    let snapshot = db.snapshot();
    let verify = |reopened: &Database<FileStorage>| {
        assert_eq!(
            reopened.snapshot().integrity_root(),
            snapshot.integrity_root()
        );
        assert_eq!(reopened.snapshot().sequence(), snapshot.sequence());
        assert_eq!(
            reopened.snapshot().count("items").unwrap(),
            workload.expected_rows()
        );
    };
    if workload.pattern == Pattern::Mixed {
        drop(db);
        let mut reopened = Database::open(FileStorage::open(path, path).unwrap(), config).unwrap();
        verify(&reopened);
        let start = Instant::now();
        reopened.checkpoint().unwrap();
        sample.checkpoint = start.elapsed();
    } else {
        let start = Instant::now();
        db.try_checkpoint().unwrap();
        sample.checkpoint = start.elapsed();
        drop(db);
    }
    verify(&Database::open(FileStorage::open(path, path).unwrap(), config).unwrap());
    sample
}

struct SqliteSession(Connection);

impl Session for SqliteSession {
    fn write(&mut self, start: i64, size: usize) -> u64 {
        self.0
            .prepare_cached("BEGIN IMMEDIATE")
            .unwrap()
            .execute(&[])
            .unwrap();
        {
            let mut insert = self.0.prepare_cached(INSERT).unwrap();
            for id in start..start + size as i64 {
                assert_eq!(insert.execute(&[id, payload(id)]).unwrap(), 1);
            }
        }
        self.0
            .prepare_cached("COMMIT")
            .unwrap()
            .execute(&[])
            .unwrap();
        0
    }

    fn read(&mut self, id: i64) -> i64 {
        self.0
            .prepare_cached(READ)
            .unwrap()
            .one(&[id], |row| Ok(row.integer(0)))
            .unwrap()
    }

    fn count(&mut self) -> u64 {
        self.0.integer(COUNT, &[]).unwrap().try_into().unwrap()
    }

    fn read_batch(&mut self, start: i64, size: usize) -> bool {
        let mut statement = self.0.prepare_cached(READ_BATCH).unwrap();
        statement.bind(&[start, start + size as i64 - 1]).unwrap();
        let mut count = 0;
        while statement.next().unwrap() {
            check_batch_row(start, count, statement.integer(0), statement.integer(1));
            count += 1;
        }
        complete_batch(size, count)
    }
}

fn sqlite_session(mut conn: Connection) -> SqliteSession {
    conn.busy_timeout(Duration::from_secs(30)).unwrap();
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    for (sql, expected) in [("PRAGMA synchronous", 2), ("PRAGMA wal_autocheckpoint", 0)] {
        assert_eq!(conn.integer(sql, &[]).unwrap(), expected);
    }
    for sql in ["BEGIN IMMEDIATE", "COMMIT", INSERT, READ, READ_BATCH] {
        drop(conn.prepare_cached(sql).unwrap());
    }
    SqliteSession(conn)
}

fn sqlite_checkpoint(driver: &SqliteSession) {
    let busy = driver.0.integer(CHECKPOINT, &[]).unwrap();
    assert_eq!(busy, 0, "SQLite checkpoint was blocked");
}

fn bench_sqlite(path: &Path, workload: Workload) -> Sample {
    let conn = Connection::open(path).unwrap();
    assert_eq!(conn.text("PRAGMA journal_mode=WAL").unwrap(), "wal");
    conn.execute_batch(CREATE).unwrap();
    let mut driver = sqlite_session(conn);
    driver.write(1, SEED as usize);
    sqlite_checkpoint(&driver);
    let open = || sqlite_session(Connection::open_existing(path).unwrap());
    let (mut sample, _) = mixed::run(workload, true, open);
    let start = Instant::now();
    sqlite_checkpoint(&driver);
    sample.checkpoint = start.elapsed();
    drop(driver);
    verify_contents(&mut open(), workload);
    sample
}

#[cfg(any(feature = "turso", feature = "turso-preview"))]
mod turso_bench {
    use super::*;
    use crate::support::block_on;
    #[cfg(all(feature = "turso-preview", not(feature = "turso")))]
    use turso_pre as turso;
    #[cfg(all(feature = "turso-preview", feature = "turso"))]
    use turso_pre as _;

    struct TursoSession {
        conn: turso::Connection,
        insert: turso::Statement,
        read: turso::Statement,
        batch: turso::Statement,
        concurrent: bool,
    }

    impl TursoSession {
        async fn open(
            db: &turso::Database,
            concurrent: bool,
            controls_wal_checkpoint: bool,
        ) -> Self {
            let conn = db.connect().unwrap();
            conn.busy_timeout(Duration::from_secs(30)).unwrap();
            conn.execute("PRAGMA synchronous=FULL", ()).await.unwrap();
            assert_eq!(
                one_integer(conn.query("PRAGMA synchronous", ()).await.unwrap()).await,
                2
            );
            if controls_wal_checkpoint {
                conn.execute("PRAGMA wal_autocheckpoint=0", ())
                    .await
                    .unwrap();
                assert_eq!(
                    one_integer(conn.query("PRAGMA wal_autocheckpoint", ()).await.unwrap()).await,
                    0
                );
            }
            if concurrent {
                conn.execute("PRAGMA mvcc_checkpoint_threshold=-1", ())
                    .await
                    .unwrap();
                assert_eq!(
                    one_integer(
                        conn.query("PRAGMA mvcc_checkpoint_threshold", ())
                            .await
                            .unwrap()
                    )
                    .await,
                    -1
                );
            }
            let insert = conn.prepare(INSERT).await.unwrap();
            let read = conn.prepare(READ).await.unwrap();
            let batch = conn.prepare(READ_BATCH).await.unwrap();
            Self {
                conn,
                insert,
                read,
                batch,
                concurrent,
            }
        }
    }

    fn retryable(error: &turso::Error) -> bool {
        matches!(error, turso::Error::Busy(_) | turso::Error::BusySnapshot(_))
            || matches!(error, turso::Error::Error(message) if message.contains("conflict"))
    }

    async fn one_integer(mut rows: turso::Rows) -> i64 {
        let value = rows.next().await.unwrap().unwrap().get(0).unwrap();
        // Finish the statement before another query uses this connection's snapshot.
        assert!(rows.next().await.unwrap().is_none());
        value
    }

    impl Session for TursoSession {
        fn write(&mut self, start: i64, size: usize) -> u64 {
            let begin = if self.concurrent {
                "BEGIN CONCURRENT"
            } else {
                "BEGIN IMMEDIATE"
            };
            block_on(async {
                let mut retries = 0;
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let result = async {
                        self.conn.execute(begin, ()).await?;
                        for id in start..start + size as i64 {
                            self.insert.execute([id, payload(id)]).await?;
                        }
                        self.conn.execute("COMMIT", ()).await?;
                        Ok::<_, turso::Error>(())
                    }
                    .await;
                    match result {
                        Ok(()) => return retries,
                        Err(error) if retryable(&error) && Instant::now() < deadline => {
                            let _ = self.conn.execute("ROLLBACK", ()).await;
                            retries += 1;
                            std::thread::yield_now();
                        }
                        Err(error) => panic!("Turso transaction failed: {error}"),
                    }
                }
            })
        }

        fn read(&mut self, id: i64) -> i64 {
            block_on(async { one_integer(self.read.query([id]).await.unwrap()).await })
        }

        fn count(&mut self) -> u64 {
            block_on(async {
                let value = one_integer(self.conn.query(COUNT, ()).await.unwrap()).await;
                value.try_into().unwrap()
            })
        }

        fn read_batch(&mut self, start: i64, size: usize) -> bool {
            block_on(async {
                let mut rows = self
                    .batch
                    .query([start, start + size as i64 - 1])
                    .await
                    .unwrap();
                let mut count = 0;
                while let Some(row) = rows.next().await.unwrap() {
                    check_batch_row(start, count, row.get(0).unwrap(), row.get(1).unwrap());
                    count += 1;
                }
                complete_batch(size, count)
            })
        }
    }

    fn checkpoint(driver: &TursoSession) {
        block_on(async {
            let rows = driver.conn.query(CHECKPOINT, ()).await.unwrap();
            assert_eq!(one_integer(rows).await, 0, "Turso checkpoint was blocked");
        });
    }

    pub fn bench(path: &Path, workload: Workload, concurrent: bool) -> Sample {
        let mode = if concurrent { "mvcc" } else { "wal" };
        let (db, controls_wal_checkpoint) = block_on(async {
            let db = turso::Builder::new_local(path.to_str().unwrap())
                .build()
                .await
                .unwrap();
            let conn = db.connect().unwrap();
            let pragma = format!("PRAGMA journal_mode={mode}");
            let mut rows = conn.query(pragma, ()).await.unwrap();
            let actual: String = rows.next().await.unwrap().unwrap().get(0).unwrap();
            assert!(rows.next().await.unwrap().is_none());
            drop(rows);
            assert_eq!(actual, mode);
            let controls_wal_checkpoint = {
                let mut setting = conn.query("PRAGMA wal_autocheckpoint", ()).await.unwrap();
                setting.next().await.unwrap().is_some()
            };
            if !controls_wal_checkpoint {
                println!(
                    "Turso has no wal_autocheckpoint PRAGMA; using its built-in page-WAL policy"
                );
            }
            conn.execute(CREATE, ()).await.unwrap();
            (db, controls_wal_checkpoint)
        });
        let mut driver = block_on(TursoSession::open(&db, concurrent, controls_wal_checkpoint));
        driver.write(1, SEED as usize);
        checkpoint(&driver);
        let (mut sample, _) = mixed::run(workload, !concurrent, || {
            block_on(TursoSession::open(&db, concurrent, controls_wal_checkpoint))
        });
        let start = Instant::now();
        checkpoint(&driver);
        sample.checkpoint = start.elapsed();
        drop(driver);
        drop(db);
        let db = block_on(turso::Builder::new_local(path.to_str().unwrap()).build()).unwrap();
        verify_contents(
            &mut block_on(TursoSession::open(&db, concurrent, controls_wal_checkpoint)),
            workload,
        );
        sample
    }

    #[test]
    fn stable_sqlite_image_transfers_turso_rows_into_a_writable_native_table() {
        let dir = ScratchDir::new().unwrap();
        let source = dir.path().join("source.db");
        let image = dir.path().join("image.db");
        block_on(async {
            let db = turso::Builder::new_local(source.to_str().unwrap())
                .build()
                .await
                .unwrap();
            let connection = db.connect().unwrap();
            connection.execute(CREATE, ()).await.unwrap();
            connection.execute(INSERT, [5, 55]).await.unwrap();
            connection.execute(INSERT, [9, 99]).await.unwrap();
            assert_eq!(
                one_integer(connection.query(CHECKPOINT, ()).await.unwrap()).await,
                0
            );
        });
        let stock = Connection::open_existing(&source).unwrap();
        let mut vacuum = stock.prepare("VACUUM INTO ?1").unwrap();
        vacuum.bind_path(&image).unwrap();
        assert!(!vacuum.next().unwrap());
        drop(vacuum);
        drop(stock);

        let bytes = std::fs::read(image).unwrap();
        let mut reader = krylite::sqlite::SqliteReader::open(bytes.as_slice(), [0; 4096]).unwrap();
        let mut db = Database::open(krylite::MemoryStorage::default(), Config::default()).unwrap();
        krylite::sqlite::import_sqlite_table(&mut reader, "items", &mut db, "items", &mut [0; 512])
            .unwrap();
        let snapshot = db.snapshot();
        assert_eq!(snapshot.count("items"), Ok(2));
        assert_eq!(
            snapshot.get("items", 5),
            Ok(Some([Value::Integer(5), Value::Integer(55)].as_slice()))
        );
        assert_eq!(
            snapshot.get("items", 9),
            Ok(Some([Value::Integer(9), Value::Integer(99)].as_slice()))
        );
        let mut tx = db.begin();
        tx.delete("items", 9).unwrap();
        db.commit(tx).unwrap();
        assert_eq!(db.snapshot().count("items"), Ok(1));
    }
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let pattern = match args.first().map(String::as_str) {
        Some("native") => return native::run(),
        Some("native-validation") => return native::run_validation(),
        #[cfg(all(windows, feature = "page-wal"))]
        Some("page-wal") => return page_wal::run().expect("page WAL comparison"),
        #[cfg(all(windows, feature = "page-wal"))]
        Some("page-general") => return page_general::run(&args[1..]).expect("page-general"),
        #[cfg(not(all(windows, feature = "page-wal")))]
        Some(command @ ("page-wal" | "page-general")) => {
            panic!("{command} requires Windows and --features page-wal")
        }
        Some(command @ ("steady" | "read-compute-write")) => {
            let result = if command == "steady" {
                steady::run(std::env::args_os().skip(2))
            } else {
                read_compute_write::run(&args[1..])
            };
            if let Err(error) = result {
                eprintln!("{command}: {error}");
                std::process::exit(1);
            }
            return;
        }
        Some("fixed") => Pattern::Fixed,
        Some("mixed") => Pattern::Mixed,
        _ => Pattern::Free,
    };
    let is_mixed = pattern != Pattern::Free;
    let args = if is_mixed {
        &args[1..]
    } else {
        args.as_slice()
    };
    let backend = args.first().map_or("all", String::as_str);
    let number = |index, default| {
        args.get(index).map_or(default, |arg: &String| {
            arg.parse().expect("expected a nonnegative integer")
        })
    };
    let workload = Workload {
        writers: number(1, if is_mixed { 200 } else { 4 }),
        readers: number(2, if is_mixed { 200 } else { 4 }),
        batches: number(3, if is_mixed { 12 } else { 100 }),
        batch_size: number(4, if is_mixed { 8 } else { 16 }),
        reads: number(5, if is_mixed { 24 } else { 4000 }),
        pattern,
        scheduling: match std::env::var("KRYLITE_SCHEDULING").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("adaptive") => Scheduling::Adaptive,
            Ok("serial") => Scheduling::Serial,
            Ok("direct") => Scheduling::Direct,
            _ => panic!("KRYLITE_SCHEDULING must be adaptive, serial or direct"),
        },
    };
    assert!(
        args.len() <= 6,
        "expected [fixed|mixed] BACKEND [WRITERS READERS BATCHES ROWS READS]"
    );
    workload.validate();
    let temp = ScratchDir::new().unwrap();
    if is_mixed {
        println!(
            "{} writer workers and {} reader workers, {} synchronized rounds, {} rows per writer and {} queries per reader per round, {SEED} seeded rows, data at {}",
            workload.writers,
            workload.readers,
            workload.batches,
            workload.batch_size,
            workload.reads,
            temp.path().display()
        );
    } else {
        println!(
            "{} writers × {} batches × {} rows, {} readers × {} lookups, {SEED} seeded rows, data at {}",
            workload.writers,
            workload.batches,
            workload.batch_size,
            workload.readers,
            workload.reads,
            temp.path().display()
        );
    }
    report::compare(temp.path(), backend, workload);
}
