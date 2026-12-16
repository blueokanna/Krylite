use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use krylite::sqlite::{FileConfig, FileDatabase, ReadAt, SqliteImageWriter, WriteImage};
use krylite::{Affinity, Column, Schema, StorageError, Value};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, config::DbConfig, params};

const ROWS: i64 = 65_536;
const CACHE_KIB: i64 = 8192;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CHECKPOINT_EVERY: u64 = 256;
const UPDATE: &str = "UPDATE entry SET generation = generation + 1 WHERE id = ?";
const JOIN: &str = "SELECT e.id, a.name, length(e.payload) FROM entry AS e JOIN account AS a ON a.id = e.account_id WHERE e.account_id = ? AND e.id >= ? ORDER BY e.id LIMIT 1";
const TOTAL: &str = "SELECT sum(generation) FROM entry";
const CHECKPOINT: &str = "PRAGMA wal_checkpoint(TRUNCATE)";

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn run(args: impl Iterator<Item = OsString>) -> Result<()> {
    let args: Vec<_> = args.collect();
    match args.as_slice() {
        [mode, path] if mode == "seed" => seed(Path::new(path)),
        [mode, path] if mode == "image" => stream_image(Path::new(path)),
        [backend, path, seconds] => {
            let seconds = seconds
                .to_str()
                .and_then(|s| s.parse().ok())
                .filter(|s| (1..=600).contains(s))
                .ok_or_else(usage)?;
            let path = Path::new(path);
            let duration = Duration::from_secs(seconds);
            match backend.to_str() {
                Some("krylite-file") => sqlite(path, duration, true),
                Some("sqlite") => sqlite(path, duration, false),
                Some("turso") => turso(path, duration),
                _ => Err(usage().into()),
            }
        }
        _ => Err(usage().into()),
    }
}

fn usage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "steady <seed|image> <new-db> | steady <krylite-file|sqlite|turso> <seed-copy> <seconds: 1–600>",
    )
}

fn seed(path: &Path) -> Result<()> {
    OpenOptions::new().write(true).create_new(true).open(path)?;
    let conn = open_sqlite(path)?;
    conn.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE account(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
         CREATE TABLE entry(id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL REFERENCES account(id), generation INTEGER NOT NULL CHECK(generation >= 0), payload BLOB NOT NULL);
         CREATE INDEX entry_account_id ON entry(account_id, id);
         WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i < 256)
         INSERT INTO account SELECT i, 'account-' || i FROM ids;
         WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i < 65536)
         INSERT INTO entry SELECT i, (i-1)%256+1, 0, zeroblob(3072) FROM ids;
         COMMIT;",
    )?;
    sqlite_checkpoint(&conn)?;
    drop(conn);
    let conn = open_sqlite(path)?;
    let (rows, valid_rows, payload_bytes) = conn.query_row(
        "SELECT count(*), sum(account_id = (id-1)%256+1 AND generation = 0 AND payload = zeroblob(3072)), sum(length(payload)) FROM entry",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
    )?;
    verify(
        (rows, valid_rows, payload_bytes) == (ROWS, ROWS, ROWS * 3072),
        "seed rows differ after reopen",
    )?;
    verify(
        conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))? == "ok",
        "seed integrity check failed",
    )?;
    drop(conn);
    println!(
        "seed_bytes={},seed_rows={rows},payload_bytes={payload_bytes},sqlite_version={}",
        path.metadata()?.len(),
        rusqlite::version()
    );
    Ok(())
}

struct FileImage {
    file: File,
    writes: u64,
}

impl WriteImage for FileImage {
    fn set_len(&mut self, size: u64) -> std::result::Result<(), StorageError> {
        self.file.set_len(size).map_err(|_| StorageError(1))
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> std::result::Result<(), StorageError> {
        self.file
            .seek(io::SeekFrom::Start(offset))
            .map_err(|_| StorageError(2))?;
        self.file.write_all(bytes).map_err(|_| StorageError(3))?;
        self.writes += 1;
        Ok(())
    }

    fn sync(&mut self) -> std::result::Result<(), StorageError> {
        self.file.sync_all().map_err(|_| StorageError(4))
    }
}

struct GeneratedBlob;

const BLOB_BYTES: usize = 192 * 1024 * 1024;

impl GeneratedBlob {
    fn byte(offset: usize) -> u8 {
        (offset / 4093) as u8
    }
}

impl ReadAt for GeneratedBlob {
    fn byte_len(&self) -> std::result::Result<u64, StorageError> {
        Ok(BLOB_BYTES as u64)
    }

    fn read_exact_at(
        &mut self,
        offset: u64,
        bytes: &mut [u8],
    ) -> std::result::Result<(), StorageError> {
        let offset = usize::try_from(offset).map_err(|_| StorageError(5))?;
        if offset > BLOB_BYTES || bytes.len() > BLOB_BYTES - offset {
            return Err(StorageError(5));
        }
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = Self::byte(offset + index);
        }
        Ok(())
    }
}

fn stream_image(path: &Path) -> Result<()> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut sink = FileImage { file, writes: 0 };
    let schema = Schema::new(
        vec![
            Column::new("id", Affinity::Integer),
            Column::new("data", Affinity::Blob),
        ],
        0,
    )?;
    let start = Instant::now();
    let mut image = SqliteImageWriter::begin(&mut sink, 4096, BLOB_BYTES + 32)?;
    image.add_table("items", &schema, |rows| {
        rows.append_blob(1, &[Value::Null, Value::Null], 1, &mut GeneratedBlob)
    })?;
    image.finish()?;
    let elapsed = start.elapsed();
    let writes = sink.writes;
    drop(sink);

    let sqlite = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    verify(
        sqlite.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))? == "ok",
        "generated SQLite image failed integrity check",
    )?;
    let blob = sqlite.blob_open("main", "items", "data", 1, true)?;
    verify(blob.len() == BLOB_BYTES, "unexpected BLOB length")?;
    let mut buffer = [0; 64 * 1024];
    for offset in (0..BLOB_BYTES).step_by(buffer.len()) {
        blob.read_at_exact(&mut buffer, offset)?;
        verify(
            buffer
                .iter()
                .enumerate()
                .all(|(index, &byte)| byte == GeneratedBlob::byte(offset + index)),
            "generated BLOB bytes differ after reopen",
        )?;
    }
    println!(
        "image_bytes={},blob_bytes={BLOB_BYTES},writes={writes},write_and_sync_seconds={:.3}",
        path.metadata()?.len(),
        elapsed.as_secs_f64()
    );
    Ok(())
}

fn verify(matches: bool, message: &'static str) -> Result<()> {
    if matches {
        Ok(())
    } else {
        Err(io::Error::other(message).into())
    }
}

fn p99_us(samples: &mut [Duration]) -> String {
    if samples.is_empty() {
        return "n/a".into();
    }
    let rank = (samples.len() * 99).div_ceil(100) - 1;
    let (_, value, _) = samples.select_nth_unstable(rank);
    format!("{:.2}", value.as_secs_f64() * 1e6)
}

fn measure(
    duration: Duration,
    mut request: impl FnMut(i64, i64, &str, bool) -> Result<Option<Duration>>,
) -> Result<(u64, String)> {
    let warmup = Duration::from_secs(5);
    let mut commits = 0;
    let mut latencies = Vec::new();
    let mut with_checkpoint = Vec::new();
    let mut without_checkpoint = Vec::new();
    let mut checkpoints = Vec::new();
    let mut report = String::new();
    for (duration, measured) in [(warmup, false), (duration, true)] {
        let start = Instant::now();
        let mut completed = 0;
        let mut elapsed;
        loop {
            let request_start = Instant::now();
            let id = ((commits * 40_503) % ROWS as u64) as i64 + 1;
            let account = (id - 1) % 256 + 1;
            let checkpoint = request(
                id,
                account,
                &format!("account-{account}"),
                (commits + 1) % CHECKPOINT_EVERY == 0,
            )?;
            commits += 1;
            completed += 1;
            if measured {
                let latency = request_start.elapsed();
                latencies.push(latency);
                if let Some(checkpoint) = checkpoint {
                    with_checkpoint.push(latency);
                    checkpoints.push(checkpoint);
                } else {
                    without_checkpoint.push(latency);
                }
            }
            elapsed = start.elapsed();
            if elapsed >= duration {
                break;
            }
        }
        if measured {
            report = format!(
                "seconds={:.3},transactions={},transactions_per_s={:.2},p99_us={},p99_without_checkpoint_us={},p99_with_checkpoint_us={},checkpoint_p99_us={},checkpoints={}",
                elapsed.as_secs_f64(),
                completed,
                completed as f64 / elapsed.as_secs_f64(),
                p99_us(&mut latencies),
                p99_us(&mut without_checkpoint),
                p99_us(&mut with_checkpoint),
                p99_us(&mut checkpoints),
                checkpoints.len()
            );
        }
    }
    Ok((commits, report))
}

pub(crate) fn sqlite_checkpoint(conn: &Connection) -> Result<()> {
    let status = conn.query_row(CHECKPOINT, [], |row| row.get::<_, i64>(0))?;
    verify(status == 0, "SQLite checkpoint was busy")
}

pub(crate) fn open_sqlite(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
    conn.pragma_update(None, "temp_store", "FILE")?;
    conn.pragma_update(None, "mmap_size", 0)?;
    conn.pragma_update(None, "cache_size", -CACHE_KIB)?;
    let journal: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    verify(
        journal.eq_ignore_ascii_case("wal"),
        "SQLite did not enter WAL mode",
    )?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    verify_sqlite_settings(&conn)?;
    Ok(conn)
}

fn verify_sqlite_settings(conn: &Connection) -> Result<()> {
    for (pragma, expected) in [
        ("synchronous", 2),
        ("cache_size", -CACHE_KIB),
        ("foreign_keys", 1),
        ("wal_autocheckpoint", 0),
        ("page_size", 4096),
    ] {
        verify(
            conn.pragma_query_value(None, pragma, |row| row.get::<_, i64>(0))? == expected,
            "SQLite configuration differs from benchmark requirements",
        )?;
    }
    Ok(())
}

pub(crate) fn open_krylite_file(path: &Path) -> Result<FileDatabase> {
    let db = FileDatabase::open(
        path,
        FileConfig {
            cache_kib: CACHE_KIB as u32,
            busy_timeout_ms: BUSY_TIMEOUT.as_millis() as u32,
            wal_autocheckpoint_pages: 0,
        },
    )?;
    verify_sqlite_settings(db.connection())?;
    Ok(db)
}

fn with_sqlite<T>(
    path: &Path,
    via_krylite: bool,
    run: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    if via_krylite {
        run(open_krylite_file(path)?.connection_mut())
    } else {
        run(&mut open_sqlite(path)?)
    }
}

fn sqlite(path: &Path, duration: Duration, via_krylite: bool) -> Result<()> {
    let (commits, report) = with_sqlite(path, via_krylite, |conn| sqlite_workload(conn, duration))?;
    with_sqlite(path, via_krylite, |reopened| {
        verify(
            reopened.query_row(TOTAL, [], |row| row.get::<_, i64>(0))? == commits as i64,
            "SQLite reopen count differs from committed updates",
        )
    })?;
    println!("{report}");
    Ok(())
}

fn sqlite_workload(conn: &mut Connection, duration: Duration) -> Result<(u64, String)> {
    verify(
        conn.query_row(TOTAL, [], |row| row.get::<_, i64>(0))? == 0,
        "run requires a fresh seed copy",
    )?;
    let (commits, report) = measure(duration, |id, account, name, checkpoint| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify(
            tx.prepare_cached(UPDATE)?.execute([id])? == 1,
            "SQLite did not update one row",
        )?;
        let row = tx
            .prepare_cached(JOIN)?
            .query_row(params![account, id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
        verify(
            (row.0, row.1.as_str(), row.2) == (id, name, 3072),
            "SQLite JOIN returned unexpected data",
        )?;
        tx.commit()?;
        if checkpoint {
            let start = Instant::now();
            sqlite_checkpoint(conn)?;
            return Ok(Some(start.elapsed()));
        }
        Ok(None)
    })?;
    sqlite_checkpoint(conn)?;
    Ok((commits, report))
}

#[cfg(feature = "turso-preview")]
pub(crate) async fn integer(mut rows: turso_pre::Rows) -> Result<i64> {
    let value = rows
        .next()
        .await?
        .ok_or_else(|| io::Error::other("Turso returned no row"))?
        .get(0)?;
    verify(rows.next().await?.is_none(), "Turso returned excess rows")?;
    Ok(value)
}

#[cfg(feature = "turso-preview")]
async fn open_turso(path: &Path) -> Result<(turso_pre::Database, turso_pre::Connection)> {
    let path = path.to_str().filter(|_| path.is_file()).ok_or_else(usage)?;
    let db = turso_pre::Builder::new_local(path).build().await?;
    let conn = db.connect()?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    verify_turso_journal(&conn, "PRAGMA journal_mode=WAL", "wal").await?;
    configure_turso(&conn, true).await?;
    Ok((db, conn))
}

#[cfg(feature = "turso-preview")]
pub(crate) async fn verify_turso_journal(
    conn: &turso_pre::Connection,
    pragma: &str,
    expected: &str,
) -> Result<()> {
    let mut rows = conn.query(pragma, ()).await?;
    let actual: String = rows
        .next()
        .await?
        .ok_or_else(|| io::Error::other("Turso did not report a journal mode"))?
        .get(0)?;
    verify(
        actual.eq_ignore_ascii_case(expected) && rows.next().await?.is_none(),
        "Turso journal mode differs from benchmark requirements",
    )
}

#[cfg(feature = "turso-preview")]
pub(crate) async fn configure_turso(conn: &turso_pre::Connection, page_wal: bool) -> Result<()> {
    conn.execute("PRAGMA synchronous=FULL", ()).await?;
    conn.execute("PRAGMA cache_size=2048", ()).await?;
    conn.execute("PRAGMA foreign_keys=ON", ()).await?;
    let mut settings = vec![
        ("PRAGMA synchronous", 2),
        ("PRAGMA cache_size", 2048),
        ("PRAGMA foreign_keys", 1),
        ("PRAGMA page_size", 4096),
    ];
    if page_wal {
        conn.execute("PRAGMA wal_autocheckpoint=0", ()).await?;
        settings.push(("PRAGMA wal_autocheckpoint", 0));
    } else {
        conn.execute("PRAGMA mvcc_checkpoint_threshold=-1", ())
            .await?;
        settings.push(("PRAGMA mvcc_checkpoint_threshold", -1));
    }
    for (pragma, expected) in settings {
        verify(
            integer(conn.query(pragma, ()).await?).await? == expected,
            "Turso configuration differs from benchmark requirements",
        )?;
    }
    Ok(())
}

#[cfg(feature = "turso-preview")]
fn turso(path: &Path, duration: Duration) -> Result<()> {
    use futures_lite::future::block_on;

    let (db, conn) = block_on(open_turso(path))?;
    verify(
        block_on(async { integer(conn.query(TOTAL, ()).await?).await })? == 0,
        "run requires a fresh seed copy",
    )?;
    let mut write = block_on(conn.prepare(UPDATE))?;
    let mut read = block_on(conn.prepare(JOIN))?;
    let (commits, report) = measure(duration, |id, account, name, checkpoint| {
        block_on(async {
            conn.execute("BEGIN IMMEDIATE", ()).await?;
            verify(
                write.execute([id]).await? == 1,
                "Turso did not update one row",
            )?;
            let mut rows = read.query([account, id]).await?;
            let row = rows
                .next()
                .await?
                .ok_or_else(|| io::Error::other("Turso JOIN returned no row"))?;
            verify(
                (
                    row.get::<i64>(0)?,
                    row.get::<String>(1)?.as_str(),
                    row.get::<i64>(2)?,
                ) == (id, name, 3072)
                    && rows.next().await?.is_none(),
                "Turso JOIN returned unexpected data",
            )?;
            conn.execute("COMMIT", ()).await?;
            if checkpoint {
                let start = Instant::now();
                verify(
                    integer(conn.query(CHECKPOINT, ()).await?).await? == 0,
                    "Turso checkpoint was busy",
                )?;
                return Ok(Some(start.elapsed()));
            }
            Ok(None)
        })
    })?;
    block_on(async {
        verify(
            integer(conn.query(CHECKPOINT, ()).await?).await? == 0,
            "Turso final checkpoint was busy",
        )
    })?;
    drop((write, read, conn, db));
    let (_reopened, conn) = block_on(open_turso(path))?;
    block_on(async {
        verify(
            integer(conn.query(TOTAL, ()).await?).await? == commits as i64,
            "Turso reopen count differs from committed updates",
        )
    })?;
    println!("{report}");
    Ok(())
}

#[cfg(not(feature = "turso-preview"))]
fn turso(_path: &Path, _duration: Duration) -> Result<()> {
    Err(io::Error::other("the steady Turso baseline requires --features turso-preview").into())
}

#[cfg(test)]
mod recovery {
    use super::*;
    #[cfg(feature = "turso-preview")]
    use futures_lite::future::block_on;
    use std::{
        fs,
        process::{self, Command},
    };

    const WRITE: &str = "UPDATE entry SET generation = 1 WHERE id <= 4096";
    const STATE: &str =
        "SELECT count(*) FROM entry WHERE generation = CASE WHEN id <= 4096 THEN ? ELSE 0 END";
    const CRASH_PATH: &str = "KRYLITE_STEADY_CRASH_PATH";
    const CRASH_MODE: &str = "KRYLITE_STEADY_CRASH_MODE";
    const CRASH_BACKEND: &str = "KRYLITE_STEADY_CRASH_BACKEND";

    #[test]
    fn crash_worker() -> Result<()> {
        let Some(path) = std::env::var_os(CRASH_PATH) else {
            return Ok(());
        };
        let path = Path::new(&path);
        let commit = std::env::var(CRASH_MODE)? == "committed";
        let backend = std::env::var(CRASH_BACKEND)?;
        if backend != "turso" {
            return with_sqlite(path, backend == "krylite-file", |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                assert_eq!(tx.execute(WRITE, [])?, 4096);
                if commit {
                    tx.commit()?;
                }
                process::exit(87);
            });
        }
        #[cfg(not(feature = "turso-preview"))]
        return Err(io::Error::other("missing turso-preview feature").into());
        #[cfg(feature = "turso-preview")]
        block_on(async {
            let (_db, conn) = open_turso(path).await?;
            conn.execute("BEGIN IMMEDIATE", ()).await?;
            assert_eq!(conn.execute(WRITE, ()).await?, 4096);
            if commit {
                conn.execute("COMMIT", ()).await?;
            }
            process::exit(87);
        })
    }

    #[test]
    fn recovers_before_and_after_commit_with_matched_wal_settings() -> Result<()> {
        let root = tempfile::tempdir()?;
        let fixture = root.path().join("seed.db");
        seed(&fixture)?;
        for backend in [
            "krylite-file",
            "sqlite",
            #[cfg(feature = "turso-preview")]
            "turso",
        ] {
            for (stage, expected) in [("uncommitted", 0_i64), ("committed", 1)] {
                let path = root.path().join(format!("{backend}-{stage}.db"));
                fs::copy(&fixture, &path)?;
                let output = Command::new(std::env::current_exe()?)
                    .args(["--exact", "steady::recovery::crash_worker"])
                    .env(CRASH_PATH, &path)
                    .env(CRASH_MODE, stage)
                    .env(CRASH_BACKEND, backend)
                    .output()?;
                assert_eq!(
                    output.status.code(),
                    Some(87),
                    "{backend} {stage}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                let start = Instant::now();
                let reopened = if backend != "turso" {
                    with_sqlite(&path, backend == "krylite-file", |conn| {
                        assert_eq!(
                            conn.query_row(STATE, [expected], |row| row.get::<_, i64>(0))?,
                            ROWS
                        );
                        let reopened = start.elapsed();
                        sqlite_checkpoint(conn)?;
                        Ok(reopened)
                    })?
                } else {
                    #[cfg(not(feature = "turso-preview"))]
                    unreachable!("Turso test case requires turso-preview");
                    #[cfg(feature = "turso-preview")]
                    block_on(async {
                        let (_db, conn) = open_turso(&path).await?;
                        assert_eq!(integer(conn.query(STATE, [expected]).await?).await?, ROWS);
                        let reopened = start.elapsed();
                        verify(
                            integer(conn.query(CHECKPOINT, ()).await?).await? == 0,
                            "Turso recovery checkpoint was busy",
                        )?;
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(reopened)
                    })?
                };
                let stock = Connection::open(&path)?;
                assert_eq!(
                    stock.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
                    "ok"
                );
                println!(
                    "backend={backend},stage={stage},reopen_and_verify_ms={:.3},integrity=ok",
                    reopened.as_secs_f64() * 1e3
                );
            }
        }
        Ok(())
    }
}
