#![cfg(any(
    all(windows, feature = "windows-wal"),
    all(any(target_os = "linux", target_os = "macos"), feature = "unix-wal")
))]

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use krylite::sqlite::unix::{ReadGuard, write_online};
#[cfg(windows)]
use krylite::sqlite::windows::{ReadGuard, write_online};
use krylite::sqlite::{ReadAt, SqliteReader, SqliteValue, WalFrame};
use krylite::{Error, Statement, Value};

const PAGE: usize = 512;
const STEP: i64 = 10_000;
const READ: &str = "SELECT a.n,b.n FROM a,b;";
const WRITE: &str = "BEGIN IMMEDIATE; UPDATE a SET n=n+1; UPDATE b SET n=n+1;";
const WAIT: Duration = Duration::from_secs(5);

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Sqlite {
    child: Child,
    lines: Receiver<String>,
}

impl Sqlite {
    fn open(cli: &OsStr, path: &Path) -> Self {
        let mut child = Command::new(cli)
            .args([
                "-batch",
                "-bail",
                "-init",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            ])
            .arg(std::path::absolute(path).unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), ".timeout 3000").unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::sync_channel(8);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    // Queue work without waiting so the other process and write_online can race it.
    fn send(&mut self, sql: &str) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{sql}\n.print __done__").unwrap();
    }

    fn receive(&self) -> String {
        let deadline = Instant::now() + WAIT;
        let mut output = Vec::new();
        loop {
            let line = self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("SQLite exited or timed out");
            if line == "__done__" {
                return output.join("\n");
            }
            output.push(line);
        }
    }

    fn run(&mut self, sql: &str) -> String {
        self.send(sql);
        self.receive()
    }
}

impl Drop for Sqlite {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn counters(reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>) -> i64 {
    let mut counter = |name| {
        let mut scratch = [0; PAGE];
        let root = reader
            .find_table(name, &mut scratch)
            .unwrap()
            .unwrap()
            .root_page;
        let record = reader.get(root, 1, &mut scratch).unwrap().unwrap();
        match record.values().nth(1).unwrap().unwrap() {
            SqliteValue::Integer(n) => n,
            other => panic!("unexpected {name} counter {other:?}"),
        }
    };
    let n = counter("a");
    assert_eq!(counter("b"), n, "partial transaction across table roots");
    n
}

fn pinned(guard: &mut ReadGuard) -> i64 {
    let mut index = [WalFrame::default(); 256];
    let snapshot = guard.snapshot(&mut [0; PAGE], &mut index).unwrap();
    counters(&mut snapshot.into_reader([0; PAGE]).unwrap())
}

enum StressLimit {
    Rounds(u32),
    Duration(Duration),
}

fn stress(cli: &OsStr, limit: StressLimit) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = PathBuf::from(format!(".sqlite-stress-{}-{sequence}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let dir = Directory(path);
    let db = dir.0.join("stress.db");
    let mut writer = Sqlite::open(cli, &db);
    assert_eq!(
        writer.run(
            "
        PRAGMA page_size=512; PRAGMA auto_vacuum=NONE;
        CREATE TABLE a(id INTEGER PRIMARY KEY, n INTEGER);
        CREATE TABLE b(id INTEGER PRIMARY KEY, n INTEGER);
        PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        BEGIN; INSERT INTO a VALUES(1,0); INSERT INTO b VALUES(1,0); COMMIT;"
        ),
        "wal\n0"
    );
    let mut reader = Sqlite::open(cli, &db);
    let updates = ["UPDATE a SET n=? WHERE id=1", "UPDATE b SET n=? WHERE id=1"]
        .map(|sql| Statement::prepare(sql).unwrap());
    let mut frames = [WalFrame::default(); 256];
    let mut retries = 0u64;
    let mut resets = 0u64;
    let mut n = 0i64;
    let start = Instant::now();
    let report_interval = Duration::from_secs(900);
    let mut next_report = report_interval;
    let mut rounds = 0u64;
    loop {
        let round = rounds;
        if let StressLimit::Rounds(target) = limit {
            assert!(
                start.elapsed() < Duration::from_secs(120.max(u64::from(target).div_ceil(4))),
                "stress timeout at round {round}"
            );
        }
        let old = format!("{n}|{n}");
        assert_eq!(reader.run(&format!("BEGIN; {READ}")), old);
        let mut guard = ReadGuard::open(&db).unwrap();
        assert_eq!(pinned(&mut guard), n);
        let salt = [
            0x802b_a136_u32.wrapping_add((round >> 32) as u32),
            0x2e4d_7311_u32.wrapping_add(round as u32),
        ];
        // Force both serialization orders periodically, racing freely otherwise.
        let sqlite_update = format!("{WRITE} COMMIT;");
        let sqlite_first = round.is_multiple_of(8);
        let krylite_first = round % 8 == 1;
        if sqlite_first {
            assert_eq!(writer.run(WRITE), "");
            assert_eq!(
                write_online(&db, &mut frames, salt, 2, |_| Ok(())),
                Err(Error::Busy)
            );
            assert!(matches!(ReadGuard::open(&db), Err(Error::Busy)));
            writer.send("COMMIT;");
        } else if !krylite_first {
            writer.send(&sqlite_update);
        }
        reader.send(READ);
        let retry_until = Instant::now() + WAIT;
        let mut entered = false;
        loop {
            let result = write_online(&db, &mut frames, salt, 2, |tx| {
                entered = true;
                if krylite_first {
                    writer.send(&sqlite_update);
                }
                let seen = counters(&mut tx.reader([0; PAGE])?);
                if krylite_first {
                    assert_eq!(seen, n);
                } else if sqlite_first {
                    assert_eq!(seen, n + 1);
                }
                assert!(
                    seen == n || seen == n + 1,
                    "round {round} saw {seen}, base {n}"
                );
                for stmt in &updates {
                    assert_eq!(
                        tx.execute(stmt, &[Value::Integer(seen + STEP)], &mut [0; PAGE])?,
                        1
                    );
                }
                assert_eq!(tx.dirty_pages(), 2);
                Ok(())
            });
            match result {
                Ok(()) => break,
                Err(Error::Busy) if !entered && Instant::now() < retry_until => {
                    retries += 1;
                    thread::sleep(Duration::from_millis(1));
                }
                other => panic!("round {round}: {other:?}"),
            }
        }
        assert_eq!(writer.receive(), "");
        assert_eq!(reader.receive(), old);
        assert_eq!(reader.run(READ), old);
        assert_eq!(pinned(&mut guard), n);
        n = n.checked_add(STEP + 1).expect("stress counter overflow");
        assert_eq!(pinned(&mut ReadGuard::open(&db).unwrap()), n);
        if round % 16 == 15 {
            assert!(
                writer
                    .run("PRAGMA wal_checkpoint(PASSIVE);")
                    .starts_with("1|")
            );
        }
        drop(guard);
        assert_eq!(reader.run(&format!("COMMIT; {READ}")), format!("{n}|{n}"));
        rounds += 1;
        let elapsed = start.elapsed();
        let finished = match limit {
            StressLimit::Rounds(target) => rounds == u64::from(target),
            StressLimit::Duration(duration) => elapsed >= duration,
        };
        if finished {
            break;
        }
        if rounds.is_multiple_of(16) {
            assert_eq!(writer.run("PRAGMA wal_checkpoint(TRUNCATE);"), "0|0|0");
            resets += 1;
        }
        if elapsed >= next_report {
            eprintln!(
                "{elapsed:?}: {rounds} commits per writer, {retries} busy retries, {resets} WAL resets"
            );
            next_report = elapsed.saturating_add(report_interval);
        }
    }
    // Simulate two abrupt disconnects with the final generation still in the WAL.
    drop(reader);
    drop(writer);
    assert_eq!(pinned(&mut ReadGuard::open(&db).unwrap()), n);
    let mut reopened = Sqlite::open(cli, &db);
    assert_eq!(
        reopened.run(&format!(
            "PRAGMA integrity_check; {READ} PRAGMA wal_checkpoint(TRUNCATE);"
        )),
        format!("ok\n{n}|{n}\n0|0|0")
    );
    eprintln!(
        "{rounds} commits per writer, {retries} busy retries, {resets} intermediate WAL resets, counters={n}, elapsed={:?}",
        start.elapsed()
    );
}

#[test]
fn concurrent_snapshot_smoke() {
    if let Some(cli) = std::env::var_os("KRYLITE_SQLITE3") {
        stress(&cli, StressLimit::Rounds(17));
    }
}

#[test]
#[ignore = "long WAL stress with two stock SQLite processes"]
fn concurrent_wal_stress() {
    let cli = std::env::var_os("KRYLITE_SQLITE3").unwrap_or_else(|| "sqlite3".into());
    let rounds = std::env::var_os("KRYLITE_STRESS_ROUNDS");
    let seconds = std::env::var_os("KRYLITE_STRESS_SECONDS");
    let limit = match (rounds, seconds) {
        (Some(_), Some(_)) => {
            panic!("set only one of KRYLITE_STRESS_ROUNDS and KRYLITE_STRESS_SECONDS")
        }
        (None, Some(seconds)) => StressLimit::Duration(Duration::from_secs(
            seconds
                .to_str()
                .unwrap_or_default()
                .parse::<core::num::NonZeroU64>()
                .expect("KRYLITE_STRESS_SECONDS must be a positive integer")
                .get(),
        )),
        (Some(rounds), None) => StressLimit::Rounds(
            rounds
                .to_str()
                .unwrap_or_default()
                .parse::<core::num::NonZeroU32>()
                .expect("KRYLITE_STRESS_ROUNDS must be a positive integer")
                .get(),
        ),
        (None, None) => StressLimit::Rounds(512),
    };
    stress(&cli, limit);
}
