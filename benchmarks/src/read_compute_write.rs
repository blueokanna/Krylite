use std::fs::File;
use std::hint::black_box;
use std::io;
use std::path::Path;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use krylite::sqlite::FileDatabase;
use rusqlite::{Connection, ErrorCode, params};

use crate::mixed::Window;
use crate::report::{latencies, repetitions};
use crate::steady::{Result, open_krylite_file, open_sqlite, sqlite_checkpoint};

const KEYS_PER_WORKER: usize = 64;
const LEDGER_ROWS: usize = 16 * KEYS_PER_WORKER;
const COMPUTE: Duration = Duration::from_millis(2);
const RETRY_LIMIT: Duration = Duration::from_secs(120);
const RETRY_DELAY: Duration = Duration::from_millis(1);
const CREATE: &str = "CREATE TABLE ledger (id INTEGER PRIMARY KEY, generation INTEGER NOT NULL, value INTEGER NOT NULL)";
const SEED: &str = "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id < ?) INSERT INTO ledger SELECT id, 0, id*31+7 FROM ids";
const READ: &str = "SELECT generation, value FROM ledger WHERE id = ?";
const WRITE: &str = "UPDATE ledger SET generation = generation + 1, value = ? WHERE id = ?";
const SCAN: &str = "SELECT id, generation, value FROM ledger ORDER BY id";
const BEGIN: &str = "BEGIN IMMEDIATE";

#[derive(Clone, Copy)]
struct Load {
    workers: usize,
    per_worker: usize,
}

#[derive(Default)]
struct Sample {
    windows: Vec<Window>,
    retries: usize,
    retried_requests: usize,
}

fn next_value(value: i64, id: i64) -> i64 {
    (value.rotate_left(13) ^ id.wrapping_mul(31)).wrapping_add(7) & i64::MAX
}

fn compute(value: i64, id: i64) -> i64 {
    let deadline = Instant::now() + COMPUTE;
    loop {
        let updated = black_box(next_value(black_box(value), id));
        if Instant::now() >= deadline {
            return updated;
        }
    }
}

fn require(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::other(message).into())
    }
}

fn verify_ledger(load: Load, mut next_row: impl FnMut() -> Result<Option<[i64; 3]>>) -> Result<()> {
    for index in 0..LEDGER_ROWS {
        let id = index as i64 + 1;
        let slot = index % KEYS_PER_WORKER;
        let generation = if index / KEYS_PER_WORKER < load.workers {
            load.per_worker
                .saturating_sub(slot)
                .div_ceil(KEYS_PER_WORKER)
        } else {
            0
        };
        let mut value = crate::payload(id);
        for _ in 0..generation {
            value = next_value(value, id);
        }
        let expected = [id, generation as i64, value];
        let actual = next_row()?;
        if actual != Some(expected) {
            return Err(
                io::Error::other(format!("ledger expected {expected:?}, read {actual:?}")).into(),
            );
        }
    }
    require(next_row()?.is_none(), "ledger has unexpected extra rows")
}

fn worker(
    load: Load,
    index: usize,
    mut attempt: impl FnMut(i64, i64) -> Result<bool>,
) -> Result<Sample> {
    let mut sample = Sample {
        windows: Vec::with_capacity(load.per_worker),
        ..Sample::default()
    };
    for step in 0..load.per_worker {
        let id = (index * KEYS_PER_WORKER + step % KEYS_PER_WORKER + 1) as i64;
        let generation = (step / KEYS_PER_WORKER) as i64;
        let start = Instant::now();
        let mut retries = 0;
        while !attempt(id, generation)? {
            retries += 1;
            let elapsed = start.elapsed();
            if elapsed >= RETRY_LIMIT {
                return Err(io::Error::other(format!(
                    "worker {index}, request {step}, key {id}: retry budget exhausted after {retries} attempts in {elapsed:?}"
                ))
                .into());
            }
            thread::sleep(RETRY_DELAY);
        }
        sample.windows.push(Window {
            start,
            end: Instant::now(),
        });
        sample.retries += retries;
        sample.retried_requests += usize::from(retries > 0);
    }
    Ok(sample)
}

fn measure<C: Send>(
    sessions: Vec<C>,
    work: impl Fn(C, usize, &Barrier) -> Result<Sample> + Sync,
) -> Result<Sample> {
    let start = Barrier::new(sessions.len());
    thread::scope(|scope| {
        let handles: Vec<_> = sessions
            .into_iter()
            .enumerate()
            .map(|(index, session)| {
                let (work, start) = (&work, &start);
                scope.spawn(move || work(session, index, start))
            })
            .collect();
        let mut total = Sample::default();
        for handle in handles {
            let sample = handle
                .join()
                .map_err(|_| io::Error::other("benchmark worker panicked"))??;
            total.windows.extend(sample.windows);
            total.retries += sample.retries;
            total.retried_requests += sample.retried_requests;
        }
        Ok(total)
    })
}

enum SqliteSession {
    Krylite(FileDatabase),
    Direct(Connection),
}

impl SqliteSession {
    fn open(path: &Path, via_krylite: bool) -> Result<Self> {
        if via_krylite {
            Ok(Self::Krylite(open_krylite_file(path)?))
        } else {
            Ok(Self::Direct(open_sqlite(path)?))
        }
    }

    fn connection(&self) -> &Connection {
        match self {
            Self::Krylite(db) => db.connection(),
            Self::Direct(conn) => conn,
        }
    }
}

fn sqlite_trial(path: &Path, load: Load, via_krylite: bool) -> Result<(Sample, Duration)> {
    File::create_new(path)?;
    let admin = SqliteSession::open(path, via_krylite)?;
    admin.connection().execute(CREATE, [])?;
    admin.connection().execute(SEED, [LEDGER_ROWS as i64])?;
    sqlite_checkpoint(admin.connection())?;

    let sessions = (0..load.workers)
        .map(|_| {
            let session = SqliteSession::open(path, via_krylite)?;
            session.connection().busy_timeout(Duration::ZERO)?;
            Ok(session)
        })
        .collect::<Result<Vec<_>>>()?;
    let sample = measure(sessions, |session, index, start| {
        let conn = session.connection();
        let statements = (|| -> rusqlite::Result<_> {
            Ok((
                conn.prepare(BEGIN)?,
                conn.prepare(READ)?,
                conn.prepare(WRITE)?,
                conn.prepare("COMMIT")?,
            ))
        })();
        start.wait();
        let (mut begin, mut read, mut write, mut commit) = statements?;
        worker(load, index, |id, expected| {
            let result = (|| -> Result<()> {
                begin.execute([])?;
                let (generation, value): (i64, i64) =
                    read.query_one([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
                require(generation == expected, "read an unexpected generation")?;
                let updated = compute(value, id);
                require(
                    write.execute(params![updated, id])? == 1,
                    "expected one updated row",
                )?;
                commit.execute([])?;
                Ok(())
            })();
            match result {
                Ok(()) => Ok(true),
                Err(error)
                    if error
                        .downcast_ref::<rusqlite::Error>()
                        .is_some_and(|error| {
                            matches!(
                                error.sqlite_error_code(),
                                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                            )
                        }) =>
                {
                    if !conn.is_autocommit() {
                        conn.execute_batch("ROLLBACK")?;
                    }
                    Ok(false)
                }
                Err(error) => Err(error),
            }
        })
    })?;
    let checkpoint_start = Instant::now();
    sqlite_checkpoint(admin.connection())?;
    let checkpoint = checkpoint_start.elapsed();
    drop(admin);

    let reopened = SqliteSession::open(path, via_krylite)?;
    let mut scan = reopened.connection().prepare(SCAN)?;
    let mut rows = scan.query([])?;
    verify_ledger(load, || {
        Ok(rows
            .next()?
            .map(|row| -> rusqlite::Result<_> { Ok([row.get(0)?, row.get(1)?, row.get(2)?]) })
            .transpose()?)
    })?;
    Ok((sample, checkpoint))
}

#[cfg(feature = "turso-preview")]
mod turso {
    use super::*;
    use crate::steady::{configure_turso, integer, verify_turso_journal};
    use futures_lite::future::block_on;
    use turso_pre::{Builder, Database, Error};

    const BEGIN_CONCURRENT: &str = "BEGIN CONCURRENT";
    const CHECKPOINT: &str = "PRAGMA wal_checkpoint(TRUNCATE)";

    async fn connect(db: &Database, mvcc: bool) -> Result<turso_pre::Connection> {
        let conn = db.connect()?;
        verify_turso_journal(
            &conn,
            "PRAGMA journal_mode",
            if mvcc { "mvcc" } else { "wal" },
        )
        .await?;
        configure_turso(&conn, !mvcc).await?;
        conn.busy_timeout(Duration::ZERO)?;
        Ok(conn)
    }

    async fn checkpoint(conn: &turso_pre::Connection) -> Result<()> {
        require(
            integer(conn.query(CHECKPOINT, ()).await?).await? == 0,
            "Turso checkpoint was busy",
        )
    }

    async fn probe_mvcc(db: &Database) -> Result<()> {
        let first = connect(db, true).await?;
        let second = connect(db, true).await?;
        for (conn, id) in [(&first, 1_i64), (&second, KEYS_PER_WORKER as i64 + 1)] {
            conn.execute(BEGIN_CONCURRENT, ()).await?;
            require(
                conn.execute(WRITE, [0, id]).await? == 1,
                "MVCC probe did not update its key",
            )?;
        }
        for conn in [first, second] {
            conn.execute("ROLLBACK", ()).await?;
        }
        Ok(())
    }

    pub(super) fn trial(path: &Path, load: Load, mvcc: bool) -> Result<(Sample, Duration)> {
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::other("Turso requires a UTF-8 path"))?;
        let (db, admin, sessions) = block_on(async {
            let db = Builder::new_local(path).build().await?;
            let conn = db.connect()?;
            let (pragma, mode) = if mvcc {
                ("PRAGMA journal_mode=mvcc", "mvcc")
            } else {
                ("PRAGMA journal_mode=WAL", "wal")
            };
            verify_turso_journal(&conn, pragma, mode).await?;
            configure_turso(&conn, !mvcc).await?;
            conn.execute(CREATE, ()).await?;
            conn.execute(SEED, [LEDGER_ROWS as i64]).await?;
            checkpoint(&conn).await?;
            if mvcc {
                probe_mvcc(&db).await.map_err(|error| {
                    io::Error::other(format!("overlapping Turso MVCC writes failed: {error}"))
                })?;
            }
            let mut sessions = Vec::new();
            let begin = if mvcc { BEGIN_CONCURRENT } else { BEGIN };
            for _ in 0..load.workers {
                let worker = connect(&db, mvcc).await?;
                let statements = (
                    worker.prepare(begin).await?,
                    worker.prepare(READ).await?,
                    worker.prepare(WRITE).await?,
                    worker.prepare("COMMIT").await?,
                );
                sessions.push((worker, statements));
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((db, conn, sessions))
        })?;
        let sample = measure(
            sessions,
            |(conn, (mut begin, mut read, mut write, mut commit)), index, start| {
                start.wait();
                worker(load, index, |id, expected| {
                    block_on(async {
                        let result = async {
                            begin.execute(()).await?;
                            let mut rows = read.query([id]).await?;
                            let row = rows
                                .next()
                                .await?
                                .ok_or_else(|| io::Error::other("missing ledger key"))?;
                            let (generation, value) = (row.get::<i64>(0)?, row.get::<i64>(1)?);
                            require(
                                generation == expected && rows.next().await?.is_none(),
                                "read an unexpected generation or duplicate key",
                            )?;
                            drop(rows);
                            let updated = compute(value, id);
                            require(
                                write.execute([updated, id]).await? == 1,
                                "expected one updated row",
                            )?;
                            commit.execute(()).await?;
                            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
                        }
                        .await;
                        match result {
                    Ok(()) => Ok(true),
                    Err(error) if error.downcast_ref::<Error>().is_some_and(|error| {
                        matches!(error, Error::Busy(_) | Error::BusySnapshot(_))
                            || matches!(error, Error::Error(message) if message.contains("conflict"))
                    }) => {
                        if !conn.is_autocommit()? {
                            conn.execute("ROLLBACK", ()).await?;
                        }
                        Ok(false)
                    }
                    Err(error) => Err(error),
                }
                    })
                })
            },
        )?;
        let start = Instant::now();
        block_on(checkpoint(&admin))?;
        let checkpoint_time = start.elapsed();
        drop((admin, db));

        block_on(async {
            let db = Builder::new_local(path).build().await?;
            let conn = connect(&db, mvcc).await?;
            let mut rows = conn.query(SCAN, ()).await?;
            verify_ledger(load, || {
                block_on(async {
                    Ok(rows
                        .next()
                        .await?
                        .map(|row| -> turso_pre::Result<_> {
                            Ok([row.get(0)?, row.get(1)?, row.get(2)?])
                        })
                        .transpose()?)
                })
            })?;
            Ok((sample, checkpoint_time))
        })
    }
}

pub fn run(args: &[String]) -> Result<()> {
    type Driver = fn(&Path, Load) -> Result<(Sample, Duration)>;
    let drivers: &[(&str, Driver)] = &[
        ("krylite-file", |path, load| sqlite_trial(path, load, true)),
        ("sqlite", |path, load| sqlite_trial(path, load, false)),
        #[cfg(feature = "turso-preview")]
        ("turso-wal", |path, load| turso::trial(path, load, false)),
        #[cfg(feature = "turso-preview")]
        ("turso-mvcc", |path, load| turso::trial(path, load, true)),
    ];
    let backend = args.first().map_or("all", String::as_str);
    let worker_counts: &[usize] = match args.get(1).map(String::as_str) {
        None | Some("all") => &[1, 4, 16],
        Some("1") => &[1],
        Some("4") => &[4],
        Some("16") => &[16],
        _ => &[],
    };
    let per_worker = args
        .get(2)
        .map_or(Ok(128), |count| count.parse::<usize>())?;
    require(
        args.len() <= 3 && !worker_counts.is_empty() && (1..=10_000).contains(&per_worker),
        "read-compute-write [all|krylite-file|sqlite|turso-wal|turso-mvcc] [all|1|4|16] [transactions per worker: 1–10000]",
    )?;
    let drivers: Vec<_> = drivers
        .iter()
        .copied()
        .filter(|(name, _)| backend == "all" || backend == *name)
        .collect();
    require(
        !drivers.is_empty(),
        "unknown backend or missing --features turso-preview",
    )?;
    let warmups = repetitions("KRYLITE_WARMUPS", 1);
    let trials = repetitions("KRYLITE_TRIALS", 4);
    require(trials > 0, "KRYLITE_TRIALS must be positive")?;
    let total_runs = warmups
        .checked_add(trials)
        .ok_or_else(|| io::Error::other("too many trials"))?;
    let base = std::env::var_os("KRYLITE_BENCH_DIR").unwrap_or_else(|| ".".into());
    let base = std::path::absolute(base)?;
    println!(
        "backend,workers,transactions_per_worker,trial,position,transactions,elapsed_ns,tx_per_s,p50_us,p95_us,p99_us,retries,retried_requests,checkpoint_us,verified_rows"
    );
    for &workers in worker_counts {
        let load = Load {
            workers,
            per_worker,
        };
        for iteration in 0..total_runs {
            let trial = (iteration + 1).saturating_sub(warmups);
            for position in 0..drivers.len() {
                let (name, run) = drivers[(position + iteration) % drivers.len()];
                let dir = tempfile::Builder::new().prefix("rcw-").tempdir_in(&base)?;
                let (sample, checkpoint) =
                    run(&dir.path().join("ledger.db"), load).map_err(|error| {
                        io::Error::other(format!(
                            "{name}, {workers} workers, trial {trial}: {error}"
                        ))
                    })?;
                if trial == 0 {
                    continue;
                }
                let start = sample
                    .windows
                    .iter()
                    .map(|window| window.start)
                    .min()
                    .unwrap();
                let end = sample
                    .windows
                    .iter()
                    .map(|window| window.end)
                    .max()
                    .unwrap();
                let elapsed = end - start;
                let transactions = sample.windows.len();
                let [p50, p95, p99] = latencies(&sample.windows);
                println!(
                    "{name},{workers},{per_worker},{trial},{},{transactions},{},{:.2},{p50:.2},{p95:.2},{p99:.2},{},{},{:.2},{LEDGER_ROWS}",
                    position + 1,
                    elapsed.as_nanos(),
                    transactions as f64 / elapsed.as_secs_f64(),
                    sample.retries,
                    sample.retried_requests,
                    checkpoint.as_secs_f64() * 1e6,
                );
            }
        }
    }
    Ok(())
}
