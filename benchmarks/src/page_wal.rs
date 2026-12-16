//! A narrow comparison of prepared point updates next to an unchanged BLOB.
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::sqlite_baseline::{self, Connection};
use crate::steady::{Result, configure_turso, verify_turso_journal};
use crate::support::{ScratchDir, block_on};
use krylite::sqlite::{ReadAt, SqliteWriteBatch, windows::ExclusiveGuard};
use krylite::{Statement, Value};

const UPDATE: &str = "UPDATE items SET tick=? WHERE id=1";
const UPDATES: i64 = 128;
const START: i64 = 10000;
const ROUNDS: usize = 9;

struct Sample {
    transaction: Duration,
    open_to_commit: Duration,
    wal: u64,
}

fn krylite(path: &Path) -> Result<Sample> {
    let open = Instant::now();
    let mut guard = ExclusiveGuard::open(path)?;
    let (mut main, mut wal) = guard.files();
    let statement = Statement::prepare(UPDATE)?;
    let mut scratch = [0; 4096];
    let salt = RandomState::new().hash_one(path);
    let start = Instant::now();
    let mut batch = SqliteWriteBatch::begin(
        &mut main,
        &mut wal,
        &mut [],
        [salt as u32, (salt >> 32) as u32],
        16,
    )?;
    for i in 1..=UPDATES {
        assert_eq!(
            batch.execute(&statement, &[Value::Integer(START + i)], &mut scratch)?,
            1
        );
    }
    batch.commit()?;
    Ok(Sample {
        transaction: start.elapsed(),
        open_to_commit: open.elapsed(),
        wal: wal.byte_len().map_err(krylite::Error::from)?,
    })
}

fn wal_bytes(path: &Path) -> Result<u64> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    Ok(fs::metadata(wal)?.len())
}

fn sqlite(path: &Path) -> Result<Sample> {
    let open = Instant::now();
    let conn = Connection::open_existing(path)?;
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0; PRAGMA cache_size=2048; PRAGMA foreign_keys=ON")?;
    assert_eq!(conn.text("PRAGMA journal_mode")?, "wal");
    assert_eq!(conn.integer("PRAGMA synchronous", &[])?, 2);
    let mut statement = conn.prepare(UPDATE)?;
    let start = Instant::now();
    conn.execute_batch("BEGIN IMMEDIATE")?;
    for i in 1..=UPDATES {
        assert_eq!(statement.execute(&[START + i])?, 1);
    }
    conn.execute_batch("COMMIT")?;
    Ok(Sample {
        transaction: start.elapsed(),
        open_to_commit: open.elapsed(),
        wal: wal_bytes(path)?,
    })
}

async fn turso(path: &Path) -> Result<Sample> {
    let open = Instant::now();
    let db = turso_pre::Builder::new_local(path.to_str().unwrap())
        .build()
        .await?;
    let conn = db.connect()?;
    verify_turso_journal(&conn, "PRAGMA journal_mode=WAL", "wal").await?;
    configure_turso(&conn, true).await?;
    let mut statement = conn.prepare(UPDATE).await?;
    let start = Instant::now();
    conn.execute("BEGIN IMMEDIATE", ()).await?;
    for i in 1..=UPDATES {
        assert_eq!(statement.execute([START + i]).await?, 1);
    }
    conn.execute("COMMIT", ()).await?;
    Ok(Sample {
        transaction: start.elapsed(),
        open_to_commit: open.elapsed(),
        wal: wal_bytes(path)?,
    })
}

pub(crate) fn run() -> Result<()> {
    let dir = ScratchDir::new()?;
    eprintln!(
        "SQLite {}. Each sample measures one FULL transaction including commit.",
        sqlite_baseline::version()
    );
    println!("blob_bytes,round,engine,updates,transaction_us,open_to_commit_us,wal_bytes");
    for size in [32, 1_048_576] {
        let seed = dir.path().join(format!("seed-{size}.db"));
        Connection::open(&seed)?.execute_batch(&format!(
            "PRAGMA page_size=4096; PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL;
             CREATE TABLE items(id INTEGER PRIMARY KEY, tick INTEGER NOT NULL, payload BLOB);
             INSERT INTO items VALUES (1,{START},zeroblob({size}));"
        ))?;
        for round in 0..=ROUNDS {
            for n in 0..3 {
                let engine = ["krylite", "sqlite", "turso-preview"][(round + n) % 3];
                let path = dir.path().join(format!("{engine}-{size}-{round}.db"));
                fs::copy(&seed, &path)?;
                let sample = match engine {
                    "krylite" => krylite(&path)?,
                    "sqlite" => sqlite(&path)?,
                    _ => block_on(turso(&path))?,
                };
                let check = Connection::open_existing(&path)?;
                assert_eq!(check.text("PRAGMA integrity_check")?, "ok");
                assert_eq!(
                    check.integer(
                        "SELECT tick FROM items WHERE id=1 AND payload=zeroblob(?)",
                        &[size]
                    )?,
                    START + UPDATES
                );
                if round > 0 {
                    println!(
                        "{size},{round},{engine},{UPDATES},{},{},{}",
                        sample.transaction.as_micros(),
                        sample.open_to_commit.as_micros(),
                        sample.wal
                    );
                }
            }
        }
    }
    Ok(())
}
