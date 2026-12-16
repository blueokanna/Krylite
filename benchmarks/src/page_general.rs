//! Single-client SQL on independent copies of the same checkpointed SQLite image.
use std::collections::BTreeMap;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant};

use krylite::sqlite::windows::{ExclusiveGuard, ReadGuard};
use krylite::sqlite::{ReadAt, SqliteWriteBatch};
use krylite::{Statement, Value};

use crate::sqlite_baseline::{self, Connection};
use crate::steady::{self, Result};
use crate::support::{ScratchDir, block_on};

const ROWS: i64 = 16_384;
const ACCOUNTS: i64 = 128;
const PAGE: usize = 4096;
const PIN: &str = "SELECT count(*) FROM sqlite_schema";
const HEADER: &str = "profile,workload,round,position,engine,seed_rows,operations,rows,elapsed_ns,commit_ns,wal_bytes";
const HELP: &str = r"page-general [--smoke]
From benchmarks on an idle local Windows disk, run in PowerShell
cargo run --release --locked --features page-wal -- page-general | Set-Content -Encoding ascii page-general.csv

Each engine gets a fresh copy of a checkpointed 4096-byte-page database for every
workload and round. The seed has 16,384 three-integer items, an index on account_id
and 112 accounts. Every eighth account is absent. Inputs use a fixed permutation.
One discarded warmup precedes nine measured rounds with rotating engine order.
  point            4096 distinct primary-key hits
  range             256 ordered scans of 64 consecutive primary keys
  inner_join        same ranges joined to accounts, 56 matches per scan
  left_join         same ranges, 56 matches and 8 NULL ratings per scan
  insert_indexed    append 256 consecutive keys
  update_indexed    change both account_id and amount for 256 distinct keys
  delete_indexed    remove the same 256 keys from a fresh seed
Smoke runs one reduced round with 32 points, 4 scans per query type and 16 writes per batch.

Read batches time binding, execution and ordered result consumption in one pinned
snapshot. Each write batch times one transaction from begin through synchronous WAL
commit. SQL preparation, file open, close, checkpoint and verification are excluded.
SQLite and Turso preview use FULL WAL, 8 MiB cache and no automatic checkpoints.
Krylite uses offline Windows guards, an 8 MiB reader buffer and a 2048 dirty-page limit.
Locking, caches, query plans, driver costs and sync implementations differ. This
single-client test makes no cold-cache, concurrency or crash-durability claims.

Use only complete successful full runs (189 records). Report median elapsed_ns by
workload and engine. operations counts statements and rows counts returned or changed
rows. commit_ns is included in elapsed_ns. wal_bytes is measured before close. Both
are zero for reads. Throughput in statements per second is operations * 1e9 / elapsed_ns.";

// Retain the query ordinal as well as each row so misplaced query boundaries fail verification.
type Output = Vec<(usize, i64, i64, Option<i64>)>;
type Items = BTreeMap<i64, (i64, i64)>;

enum Expected {
    Read(Output),
    Write(Items),
}

struct Batch<const N: usize> {
    name: &'static str,
    sql: &'static str,
    args: Vec<[i64; N]>,
    expected: Expected,
}

struct Timing {
    elapsed: Duration,
    commit: Duration,
    wal_bytes: u64,
}

impl Timing {
    fn read(start: Instant) -> Self {
        Self {
            elapsed: start.elapsed(),
            commit: Duration::ZERO,
            wal_bytes: 0,
        }
    }

    fn write(
        start: Instant,
        commit: Instant,
        wal_size: impl FnOnce() -> Result<u64>,
    ) -> Result<Self> {
        let end = Instant::now();
        Ok(Self {
            elapsed: end - start,
            commit: end - commit,
            wal_bytes: wal_size()?,
        })
    }
}

fn wal_bytes(path: &Path) -> Result<u64> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    Ok(fs::metadata(wal)?.len())
}

fn krylite<const N: usize>(path: &Path, batch: &Batch<N>, out: &mut Output) -> Result<Timing> {
    let statement = Statement::prepare(batch.sql)?;
    let mut scratch = [0; PAGE];
    if matches!(batch.expected, Expected::Read(_)) {
        let mut guard = ReadGuard::open(path)?;
        let snapshot = guard.snapshot(&mut scratch, &mut [])?;
        let mut reader = snapshot.into_reader(vec![0; 8 * 1024 * 1024])?;
        let mut query = statement.prepare_sqlite(&mut reader, &mut scratch)?;
        let start = Instant::now();
        for (i, args) in batch.args.iter().enumerate() {
            query.query(&args.map(Value::Integer), &mut scratch, |row| {
                let [Value::Integer(id), Value::Integer(amount), third] = row else {
                    return Err(krylite::Error::InvalidValue);
                };
                let value = match third {
                    Value::Null => None,
                    Value::Integer(n) => Some(*n),
                    _ => return Err(krylite::Error::InvalidValue),
                };
                out.push((i, *id, *amount, value));
                Ok(ControlFlow::Continue(()))
            })?;
        }
        return Ok(Timing::read(start));
    }

    let mut guard = ExclusiveGuard::open(path)?;
    let (mut main, mut wal) = guard.files();
    let salt = RandomState::new().hash_one(path);
    let salt = [salt as u32, (salt >> 32) as u32];
    let start = Instant::now();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], salt, 2048)?;
    for args in &batch.args {
        assert_eq!(
            tx.execute(&statement, &args.map(Value::Integer), &mut scratch)?,
            1
        );
    }
    let commit = Instant::now();
    tx.commit()?;
    Timing::write(start, commit, || {
        Ok(wal.byte_len().map_err(krylite::Error::from)?)
    })
}

fn sqlite<const N: usize>(path: &Path, batch: &Batch<N>, out: &mut Output) -> Result<Timing> {
    let conn = steady::open_sqlite(path)?;
    let mut stmt = conn.prepare(batch.sql)?;
    if matches!(batch.expected, Expected::Read(_)) {
        conn.execute_batch("BEGIN")?;
        conn.integer(PIN, &[])?;
        let start = Instant::now();
        for (i, args) in batch.args.iter().enumerate() {
            stmt.bind(args)?;
            while stmt.next()? {
                out.push((
                    i,
                    stmt.integer(0),
                    stmt.integer(1),
                    stmt.optional_integer(2),
                ));
            }
            stmt.reset()?;
        }
        let timing = Timing::read(start);
        conn.execute_batch("COMMIT")?;
        return Ok(timing);
    }

    let mut begin = conn.prepare("BEGIN IMMEDIATE")?;
    let mut end = conn.prepare("COMMIT")?;
    let start = Instant::now();
    begin.execute(&[])?;
    for args in &batch.args {
        assert_eq!(stmt.execute(args)?, 1);
    }
    let commit = Instant::now();
    end.execute(&[])?;
    Timing::write(start, commit, || wal_bytes(path))
}

async fn turso<const N: usize>(path: &Path, batch: &Batch<N>, out: &mut Output) -> Result<Timing> {
    let db = turso_pre::Builder::new_local(path.to_str().ok_or("non-UTF-8 path")?)
        .build()
        .await?;
    let conn = db.connect()?;
    steady::verify_turso_journal(&conn, "PRAGMA journal_mode=WAL", "wal").await?;
    steady::configure_turso(&conn, true).await?;
    let mut stmt = conn.prepare(batch.sql).await?;
    if matches!(batch.expected, Expected::Read(_)) {
        conn.execute("BEGIN", ()).await?;
        steady::integer(conn.query(PIN, ()).await?).await?;
        let start = Instant::now();
        for (i, args) in batch.args.iter().enumerate() {
            let mut rows = stmt.query(*args).await?;
            while let Some(row) = rows.next().await? {
                let value = match row.get_value(2)? {
                    turso_pre::Value::Null => None,
                    turso_pre::Value::Integer(n) => Some(n),
                    _ => return Err("unexpected Turso column type".into()),
                };
                out.push((i, row.get(0)?, row.get(1)?, value));
            }
        }
        let timing = Timing::read(start);
        conn.execute("COMMIT", ()).await?;
        return Ok(timing);
    }

    let mut begin = conn.prepare("BEGIN IMMEDIATE").await?;
    let mut end = conn.prepare("COMMIT").await?;
    let start = Instant::now();
    begin.execute(()).await?;
    for args in &batch.args {
        assert_eq!(stmt.execute(*args).await?, 1);
    }
    let commit = Instant::now();
    end.execute(()).await?;
    Timing::write(start, commit, || wal_bytes(path))
}

fn seed(path: &Path) -> Result<()> {
    let conn = Connection::open(path)?;
    conn.execute_batch(&format!(
        "PRAGMA page_size={PAGE}; PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL;
         BEGIN IMMEDIATE;
         CREATE TABLE accounts(id INTEGER PRIMARY KEY, rating INTEGER NOT NULL);
         CREATE TABLE items(id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL, amount INTEGER NOT NULL);
         CREATE INDEX items_account ON items(account_id);
         WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<{ACCOUNTS})
         INSERT INTO accounts SELECT i, 1000+17*i FROM ids WHERE i%8!=0;
         WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<{ROWS})
         INSERT INTO items SELECT i, (i-1)%{ACCOUNTS}+1, 31*i+7 FROM ids;
         COMMIT;"
    ))?;
    steady::sqlite_checkpoint(&conn)
}

fn verify_image(path: &Path, expected: &Items) -> Result<()> {
    let conn = Connection::open_existing(path)?;
    assert_eq!(conn.text("PRAGMA integrity_check")?, "ok");
    let mut accounts = conn.prepare("SELECT id,rating FROM accounts ORDER BY id")?;
    for id in (1..=ACCOUNTS).filter(|id| id % 8 != 0) {
        assert!(accounts.next()?);
        assert_eq!(
            (accounts.integer(0), accounts.integer(1)),
            (id, 1000 + 17 * id)
        );
    }
    assert!(!accounts.next()?);
    let mut items =
        conn.prepare("SELECT id,account_id,amount FROM items NOT INDEXED ORDER BY id")?;
    for (&id, &(account, amount)) in expected {
        assert!(items.next()?);
        assert_eq!(
            (items.integer(0), items.integer(1), items.integer(2)),
            (id, account, amount)
        );
    }
    assert!(!items.next()?);
    let mut keys: Vec<_> = expected
        .iter()
        .map(|(&id, &(account, _))| (account, id))
        .collect();
    keys.sort_unstable();
    let mut index = conn.prepare(
        "SELECT account_id,id FROM items INDEXED BY items_account ORDER BY account_id,id",
    )?;
    for key in keys {
        assert!(index.next()?);
        assert_eq!((index.integer(0), index.integer(1)), key);
    }
    assert!(!index.next()?);
    Ok(())
}

impl<const N: usize> Batch<N> {
    fn run(&self, seed: &Path, smoke: bool) -> Result<()> {
        let engines = ["krylite", "sqlite", "turso-preview"];
        let profile = if smoke { "smoke" } else { "full" };
        let rounds = if smoke { 1..=1 } else { 0..=9 };
        let operations = self.args.len();
        let rows = match &self.expected {
            Expected::Read(rows) => rows.len(),
            Expected::Write(_) => operations,
        };
        for round in rounds {
            for position in 1..=engines.len() {
                let engine = engines[(round + position - 1) % engines.len()];
                let dir = ScratchDir::under(seed.parent().unwrap())?;
                let path = dir.path().join("trial.db");
                fs::copy(seed, &path)?;
                let mut out = Output::with_capacity(rows);
                let timing = match engine {
                    "krylite" => krylite(&path, self, &mut out),
                    "sqlite" => sqlite(&path, self, &mut out),
                    _ => block_on(turso(&path, self, &mut out)),
                }
                .map_err(|error| format!("{} round {round} {engine}: {error}", self.name))?;
                match &self.expected {
                    Expected::Read(expected) => {
                        assert_eq!(out.len(), expected.len(), "{} {engine}", self.name);
                        for (actual, wanted) in out.iter().zip(expected) {
                            assert_eq!(actual, wanted, "{} {engine}", self.name);
                        }
                    }
                    Expected::Write(expected) => verify_image(&path, expected)?,
                }
                if round > 0 {
                    println!(
                        "{profile},{},{round},{position},{engine},{ROWS},{operations},{rows},{},{},{}",
                        self.name,
                        timing.elapsed.as_nanos(),
                        timing.commit.as_nanos(),
                        timing.wal_bytes
                    );
                }
            }
        }
        Ok(())
    }
}

fn item(id: i64) -> (i64, i64) {
    ((id - 1) % ACCOUNTS + 1, 31 * id + 7)
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let smoke = match args {
        [] => false,
        [arg] if arg == "--smoke" => true,
        [arg] if arg == "--help" => {
            println!("{HELP}\n{HEADER}");
            return Ok(());
        }
        _ => return Err("usage: page-general [--smoke|--help]".into()),
    };
    let dir = ScratchDir::new()?;
    let path = dir.path().join("seed.db");
    seed(&path)?;
    let items: Items = (1..=ROWS).map(|id| (id, item(id))).collect();
    verify_image(&path, &items)?;
    eprintln!(
        "SQLite {}. Single client, 4096-byte pages, synchronous WAL commits. See page-general --help for methodology.",
        sqlite_baseline::version()
    );
    println!("{HEADER}");

    // Fixed Fisher-Yates permutation, independent of process RNG, platform and engine order.
    let mut ids: Vec<_> = (1..=ROWS).collect();
    let mut state = 0x5eed_1234_u32;
    for i in (1..ids.len()).rev() {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        ids.swap(i, ((u64::from(state) * (i as u64 + 1)) >> 32) as usize);
    }
    let (points, scans, writes) = if smoke { (32, 4, 16) } else { (4096, 256, 256) };
    let point_ids = &ids[..points];
    Batch {
        name: "point",
        sql: "SELECT id,amount,account_id FROM items WHERE id=?",
        args: point_ids.iter().map(|&id| [id]).collect(),
        expected: Expected::Read(
            point_ids
                .iter()
                .enumerate()
                .map(|(i, &id)| {
                    let (account, amount) = items[&id];
                    (i, id, amount, Some(account))
                })
                .collect(),
        ),
    }
    .run(&path, smoke)?;

    let ranges: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| id + 63 <= ROWS)
        .take(scans)
        .map(|id| [id, id + 63])
        .collect();
    enum Scan {
        Range,
        InnerJoin,
        LeftJoin,
    }
    for (name, sql, scan) in [
        (
            "range",
            "SELECT id,amount,account_id FROM items WHERE id>=? AND id<=? ORDER BY id",
            Scan::Range,
        ),
        (
            "inner_join",
            "SELECT i.id,i.amount,a.rating FROM items i JOIN accounts a ON i.account_id=a.id WHERE i.id>=? AND i.id<=? ORDER BY i.id",
            Scan::InnerJoin,
        ),
        (
            "left_join",
            "SELECT i.id,i.amount,a.rating FROM items i LEFT JOIN accounts a ON i.account_id=a.id WHERE i.id>=? AND i.id<=? ORDER BY i.id",
            Scan::LeftJoin,
        ),
    ] {
        let mut expected = Output::new();
        for (i, &[lo, hi]) in ranges.iter().enumerate() {
            for (&id, &(account, amount)) in items.range(lo..=hi) {
                let value = match scan {
                    Scan::Range => Some(account),
                    _ if account % 8 != 0 => Some(1000 + 17 * account),
                    Scan::LeftJoin => None,
                    Scan::InnerJoin => continue,
                };
                expected.push((i, id, amount, value));
            }
        }
        Batch {
            name,
            sql,
            args: ranges.clone(),
            expected: Expected::Read(expected),
        }
        .run(&path, smoke)?;
    }

    let mut inserted = items.clone();
    let mut updated = items.clone();
    let mut deleted = items;
    let mut inserts = Vec::new();
    let mut updates = Vec::new();
    for (offset, &id) in ids[..writes].iter().enumerate() {
        let new_id = ROWS + 1 + offset as i64;
        let (account, amount) = item(new_id);
        inserted.insert(new_id, (account, amount));
        inserts.push([new_id, account, amount]);
        let (account, amount) = updated.get_mut(&id).unwrap();
        *account = *account % ACCOUNTS + 1;
        *amount += 1;
        updates.push([*account, *amount, id]);
        deleted.remove(&id);
    }
    Batch {
        name: "insert_indexed",
        sql: "INSERT INTO items VALUES (?,?,?)",
        args: inserts,
        expected: Expected::Write(inserted),
    }
    .run(&path, smoke)?;
    Batch {
        name: "update_indexed",
        sql: "UPDATE items SET account_id=?,amount=? WHERE id=?",
        args: updates,
        expected: Expected::Write(updated),
    }
    .run(&path, smoke)?;
    Batch {
        name: "delete_indexed",
        sql: "DELETE FROM items WHERE id=?",
        args: ids[..writes].iter().map(|&id| [id]).collect(),
        expected: Expected::Write(deleted),
    }
    .run(&path, smoke)
}
