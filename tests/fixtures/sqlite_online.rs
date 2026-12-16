use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use krylite::sqlite::{
    ReadAt, SqliteValue, SqliteWriteBatch, WalFrame, WalSnapshot, WalTransaction,
    checkpoint_sqlite_wal,
};
use krylite::{Error, Statement, Value};

const PAGE: usize = 512;
const SALT: [u32; 2] = [0x76f3_e2a1, 0x819c_3a5d];

struct Fixture {
    path: PathBuf,
    sqlite: OsString,
}

impl Fixture {
    fn new() -> Option<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let configured = std::env::var_os("KRYLITE_SQLITE3");
        let sqlite = configured.clone().unwrap_or_else(|| "sqlite3".into());
        match Command::new(&sqlite).arg("-version").output() {
            Err(e)
                if cfg!(windows) && e.kind() == io::ErrorKind::NotFound && configured.is_none() =>
            {
                eprintln!("sqlite-windows: skipped (set KRYLITE_SQLITE3 to the stock CLI)");
                return None;
            }
            result => assert!(result.unwrap().status.success()),
        }
        let dir = PathBuf::from(format!(
            ".sqlite-online-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Some(Self {
            path: dir.join("data.db"),
            sqlite,
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.sqlite);
        command
            .args(["-batch", "-bail", "-init", EMPTY_INIT])
            .arg(std::path::absolute(&self.path).unwrap());
        command
    }

    fn connect(&self) -> Shell {
        let mut child = self
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), ".timeout 0").unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Shell { child, output }
    }

    fn live(&self) -> Shell {
        let mut shell = self.connect();
        assert_eq!(
            shell.run(
                "
            PRAGMA page_size=512;
            PRAGMA auto_vacuum=NONE;
            CREATE TABLE items(id INTEGER PRIMARY KEY, amount INTEGER);
            INSERT INTO items VALUES(1,10);
            PRAGMA journal_mode=WAL;
            PRAGMA wal_autocheckpoint=0;
            UPDATE items SET amount=20;
        "
            ),
            "wal\n0"
        );
        shell
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path.parent().unwrap());
    }
}

struct Shell {
    child: Child,
    output: Receiver<io::Result<String>>,
}

impl Shell {
    // Synchronize with a live SQLite connection without timing assumptions.
    fn run(&mut self, sql: &str) -> String {
        writeln!(self.child.stdin.as_mut().unwrap(), "{sql}\n.print __done__").unwrap();
        let mut lines = Vec::new();
        loop {
            let line = self
                .output
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|error| panic!("SQLite failed during {sql}: {error}"))
                .unwrap();
            if line == "__done__" {
                return lines.join("\n");
            }
            lines.push(line);
        }
    }

    fn close(mut self) {
        self.child.stdin.take();
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // Simulate process loss without SQLite's last-close checkpoint.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn amount(guard: &mut ReadGuard) -> i64 {
    let mut index = [WalFrame::default(); 16];
    let snapshot = guard.snapshot(&mut [0; PAGE], &mut index).unwrap();
    read_amount(snapshot.into_reader([0; PAGE]).unwrap())
}

fn read_amount(mut reader: krylite::sqlite::SqliteReader<impl ReadAt, [u8; PAGE]>) -> i64 {
    let mut record = [0; PAGE];
    let table = reader.find_table("items", &mut record).unwrap().unwrap();
    let row = reader
        .get(table.root_page, 1, &mut record)
        .unwrap()
        .unwrap();
    match row.values().nth(1).unwrap().unwrap() {
        SqliteValue::Integer(n) => n,
        value => panic!("unexpected amount {value:?}"),
    }
}

#[test]
fn live_reader_pins_the_generation_across_sqlite_commits_and_close() {
    let Some(db) = Fixture::new() else { return };
    let mut sqlite = db.live();
    assert!(matches!(ExclusiveGuard::open(&db.path), Err(Error::Busy)));
    // Make the WAL eligible for restart on the very next SQLite write.
    assert!(sqlite.run("PRAGMA wal_checkpoint(FULL);").starts_with("0|"));
    let mut first = ReadGuard::open(&db.path).unwrap();
    assert_eq!(amount(&mut first), 20);
    sqlite.run("BEGIN IMMEDIATE; UPDATE items SET amount=30;");
    assert!(matches!(ReadGuard::open(&db.path), Err(Error::Busy)));
    assert_eq!(amount(&mut first), 20);
    assert_eq!(sqlite.run("COMMIT; SELECT amount FROM items;"), "30");
    assert_eq!(amount(&mut first), 20);
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 30);
    assert!(
        sqlite
            .run("PRAGMA wal_checkpoint(TRUNCATE);")
            .starts_with("1|")
    );
    drop(first);
    assert_eq!(sqlite.run("PRAGMA wal_checkpoint(TRUNCATE);"), "0|0|0");
    let mut empty = ReadGuard::open(&db.path).unwrap();
    sqlite.run("UPDATE items SET amount=40;");
    sqlite.close();
    assert_eq!(amount(&mut empty), 30);
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 40);
    assert!(matches!(ExclusiveGuard::open(&db.path), Err(Error::Busy)));
    drop(empty);
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 40);
}

#[test]
fn online_writer_preserves_old_snapshots_and_publishes_to_sqlite() {
    let Some(db) = Fixture::new() else { return };
    let mut sqlite = db.live();
    let mut old = db.connect();
    assert_eq!(old.run("BEGIN; SELECT amount FROM items;"), "20");
    let mut pinned = ReadGuard::open(&db.path).unwrap();
    let mut frames = [WalFrame::default(); 128];
    let update = Statement::prepare("UPDATE items SET amount=? WHERE id=1").unwrap();
    let mut scratch = [0; PAGE];
    let count = write_online(&db.path, &mut frames, SALT, 8, |tx| {
        assert_eq!(
            write_online(&db.path, &mut [], SALT, 8, |_| Ok(())),
            Err(Error::Busy)
        );
        let affected = tx.execute(&update, &[Value::Integer(41)], &mut scratch)?;
        assert_eq!(sqlite.run("SELECT amount FROM items;"), "20");
        assert!(
            sqlite
                .run("PRAGMA wal_checkpoint(TRUNCATE);")
                .starts_with("1|")
        );
        Ok(affected)
    })
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(sqlite.run("SELECT amount FROM items;"), "41");
    assert_eq!(old.run("SELECT amount FROM items;"), "20");
    assert_eq!(amount(&mut pinned), 20);
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 41);
    sqlite.run("BEGIN IMMEDIATE; UPDATE items SET amount=42;");
    assert_eq!(
        write_online(&db.path, &mut frames, SALT, 8, |_| Ok(())),
        Err(Error::Busy)
    );
    sqlite.run("COMMIT;");
    let wal = db.path.with_file_name("data.db-wal");
    let before = fs::read(&wal).unwrap();
    assert_eq!(
        write_online(&db.path, &mut frames, SALT, 8, |tx| {
            tx.execute(&update, &[Value::Integer(43)], &mut scratch)?;
            Err::<(), _>(Error::Constraint)
        }),
        Err(Error::Constraint)
    );
    assert_eq!(fs::read(&wal).unwrap(), before);
    assert_eq!(old.run("COMMIT; SELECT amount FROM items;"), "42");
    drop(pinned);
    assert_eq!(sqlite.run("PRAGMA wal_checkpoint(TRUNCATE);"), "0|0|0");
    write_online(&db.path, &mut [], SALT, 8, |tx| {
        tx.execute(&update, &[Value::Integer(44)], &mut scratch)
    })
    .unwrap();
    assert_eq!(
        sqlite.run("SELECT amount FROM items; PRAGMA integrity_check;"),
        "44\nok"
    );
    assert_eq!(
        old.run("UPDATE items SET amount=45; SELECT amount FROM items;"),
        "45"
    );
    old.close();
    sqlite.close();
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 45);
}

#[test]
fn online_publication_extends_the_mapped_index_across_regions() {
    let Some(db) = Fixture::new() else { return };
    let mut sqlite = db.live();
    sqlite.run(
        "CREATE TABLE files(id INTEGER PRIMARY KEY, data BLOB); CREATE INDEX ix ON files(id DESC);",
    );
    let mut frames = vec![WalFrame::default(); 5200];
    let mut scratch = vec![0; 2_300_000];
    let insert = Statement::prepare("INSERT INTO files VALUES (1,?)").unwrap();
    write_online(&db.path, &mut frames, SALT, 5000, |tx| {
        tx.execute(&insert, &[Value::Blob(vec![7; 2_200_000])], &mut scratch)
    })
    .unwrap();
    assert!(
        db.path
            .with_file_name("data.db-shm")
            .metadata()
            .unwrap()
            .len()
            >= 65536
    );
    assert_eq!(
        sqlite.run("SELECT length(data), hex(substr(data,-2)) FROM files; PRAGMA integrity_check;"),
        "2200000|0707\nok"
    );
    write_online(&db.path, &mut frames, SALT, 2, |tx| {
        tx.patch_blob(
            krylite::sqlite::BlobTarget {
                table: "files",
                rowid: 1,
                column: "data",
            },
            2_199_999,
            &mut &[8][..],
            &mut [0; 512],
        )
    })
    .unwrap();
    assert_eq!(sqlite.run("SELECT hex(substr(data,-2)) FROM files; UPDATE items SET amount=31; PRAGMA integrity_check;"), "0708\nok");
    assert_eq!(sqlite.run("PRAGMA wal_checkpoint(TRUNCATE);"), "0|0|0");
    sqlite.close();
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 31);
}

#[test]
fn exclusive_guard_recovers_crash_then_lends_the_pair_for_checkpoint_and_dml() {
    let Some(db) = Fixture::new() else { return };
    drop(db.live());
    let shm = db.path.with_file_name("data.db-shm");
    #[cfg(windows)]
    {
        let held = fs::File::open(&shm).unwrap();
        assert!(matches!(ExclusiveGuard::open(&db.path), Err(Error::Busy)));
        assert!(held.metadata().unwrap().len() > 0);
        drop(held);
    }
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 20);
    let mut guard = ExclusiveGuard::open(&db.path).unwrap();
    assert_eq!(shm.metadata().unwrap().len(), 0);
    assert!(matches!(ExclusiveGuard::open(&db.path), Err(Error::Busy)));
    assert!(matches!(ReadGuard::open(&db.path), Err(Error::Busy)));
    let blocked = db
        .command()
        .arg("SELECT amount FROM items;")
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(error.contains("database is locked"), "{error}");

    let (mut main, mut wal) = guard.files();
    let mut scratch = [0; PAGE];
    let mut index = [WalFrame::default(); 16];
    let mut page = [0; PAGE];
    let mut snapshot = WalSnapshot::open(&mut main, &mut wal, &mut scratch, &mut index).unwrap();
    snapshot.read_exact_at(0, &mut page).unwrap();
    let pages = snapshot.page_count();
    page[60..64].copy_from_slice(&73u32.to_be_bytes());
    WalTransaction::begin(&mut main, &mut wal, &mut scratch, SALT)
        .unwrap()
        .commit(1, &page, pages)
        .unwrap();
    let checkpoint = checkpoint_sqlite_wal(&mut main, &mut wal, &mut scratch).unwrap();
    assert!(checkpoint.wal_reset && checkpoint.frames_copied >= 2);
    assert_eq!(wal.byte_len().unwrap(), 0);

    let mut batch = SqliteWriteBatch::begin(&mut main, &mut wal, &mut index, SALT, 8).unwrap();
    let update = Statement::prepare("UPDATE items SET amount = ? WHERE id = ?").unwrap();
    assert_eq!(
        batch
            .execute(
                &update,
                &[Value::Integer(45), Value::Integer(1)],
                &mut scratch
            )
            .unwrap(),
        1
    );
    batch.commit().unwrap();
    drop(guard);
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 45);
    let mut sqlite = db.connect();
    assert_eq!(
        sqlite.run(
            "
        PRAGMA user_version;
        SELECT amount FROM items;
        UPDATE items SET amount=50;
        PRAGMA integrity_check;
        PRAGMA wal_checkpoint(TRUNCATE);
    "
        ),
        "73\n45\nok\n0|0|0"
    );
    sqlite.close();
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), 50);
}

#[test]
fn unpublished_valid_tail_is_hidden_and_corrupt_published_commit_is_rejected() {
    let Some(db) = Fixture::new() else { return };
    let mut sqlite = db.live();
    sqlite.run("PRAGMA synchronous=NORMAL; UPDATE items SET amount=30;");
    let path = db.path.with_file_name("data.db-wal");
    let mut wal = fs::read(&path).unwrap();
    let published_len = wal.len();
    let mut main = fs::read(&db.path).unwrap();
    let mut scratch = [0; PAGE];
    let mut page = [0; PAGE];
    let mut index = [WalFrame::default(); 16];
    let mut snapshot = WalSnapshot::open(&mut main, &mut wal, &mut scratch, &mut index).unwrap();
    snapshot.read_exact_at(0, &mut page).unwrap();
    let pages = snapshot.page_count();
    page[60..64].copy_from_slice(&99u32.to_be_bytes());
    WalTransaction::begin(&mut main, &mut wal, &mut scratch, SALT)
        .unwrap()
        .commit(1, &page, pages)
        .unwrap();

    // Fault injection on a disposable database. Keep the CLI idle with its
    // original mapped index and terminate it without ever reusing this pair.
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(&wal[published_len..]).unwrap();
    {
        let mut guard = ReadGuard::open(&db.path).unwrap();
        let mut pinned = guard.snapshot(&mut scratch, &mut index).unwrap();
        pinned.read_exact_at(0, &mut page).unwrap();
        assert_eq!(page[60..64], [0; 4]);
    }
    file.seek(SeekFrom::Start(published_len as u64 - 1))
        .unwrap();
    file.write_all(&[wal[published_len - 1] ^ 1]).unwrap();
    assert!(matches!(
        ReadGuard::open(&db.path)
            .unwrap()
            .snapshot(&mut scratch, &mut index),
        Err(Error::Corrupt)
    ));

    // Substitute a different, internally valid commit at the same frame number.
    // Only comparison with the published frame checksum can catch this case.
    let last = published_len - (24 + PAGE);
    wal.truncate(last);
    page[60..64].copy_from_slice(&99u32.to_be_bytes());
    WalTransaction::begin(&mut main, &mut wal, &mut scratch, SALT)
        .unwrap()
        .commit(1, &page, pages)
        .unwrap();
    assert_eq!(wal.len(), published_len);
    file.seek(SeekFrom::Start(last as u64)).unwrap();
    file.write_all(&wal[last..]).unwrap();
    assert!(matches!(
        ReadGuard::open(&db.path)
            .unwrap()
            .snapshot(&mut scratch, &mut index),
        Err(Error::Corrupt)
    ));
}

#[test]
fn respects_sqlite_exclusive_locking_and_large_page_wal_indexes() {
    let Some(db) = Fixture::new() else { return };
    let mut sqlite = db.connect();
    assert_eq!(
        sqlite.run(
            "
        PRAGMA page_size=65536;
        PRAGMA locking_mode=EXCLUSIVE;
        PRAGMA journal_mode=WAL;
        CREATE TABLE t(n INTEGER);
    "
        ),
        "exclusive\nwal"
    );
    assert!(matches!(ReadGuard::open(&db.path), Err(Error::Busy)));
    assert!(matches!(ExclusiveGuard::open(&db.path), Err(Error::Busy)));
    sqlite.close();
    let mut sqlite = db.connect();
    sqlite.run("INSERT INTO t VALUES(123);");
    let mut guard = ReadGuard::open(&db.path).unwrap();
    let mut scratch = vec![0; 65536];
    let mut index = [WalFrame::default(); 8];
    let snapshot = guard.snapshot(&mut scratch, &mut index).unwrap();
    assert_eq!(snapshot.page_size(), 65536);
    let mut reader = snapshot.into_reader(scratch).unwrap();
    let mut record = [0; PAGE];
    let table = reader.find_table("t", &mut record).unwrap().unwrap();
    let row = reader
        .get(table.root_page, 1, &mut record)
        .unwrap()
        .unwrap();
    assert_eq!(
        row.values().next().unwrap().unwrap(),
        SqliteValue::Integer(123)
    );
}

#[test]
fn refuses_rollback_mode_and_nonempty_journals_before_touching_sidecars() {
    let Some(db) = Fixture::new() else { return };
    let mut sqlite = db.connect();
    sqlite.run("CREATE TABLE example(a); BEGIN; SELECT * FROM example;");
    let unrelated = db.path.with_file_name("data.db-shm");
    fs::write(&unrelated, b"unrelated").unwrap();
    assert!(matches!(ReadGuard::open(&db.path), Err(Error::Unsupported)));
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
    fs::remove_file(unrelated).unwrap();
    sqlite.close();
    assert!(matches!(
        ExclusiveGuard::open(&db.path),
        Err(Error::Unsupported)
    ));
    assert!(matches!(ReadGuard::open(&db.path), Err(Error::Unsupported)));
    let mut sqlite = db.connect();
    assert_eq!(sqlite.run("PRAGMA journal_mode=WAL;"), "wal");
    sqlite.close();
    fs::write(db.path.with_file_name("data.db-journal"), [1; 512]).unwrap();
    assert!(matches!(
        ExclusiveGuard::open(&db.path),
        Err(Error::Unsupported)
    ));
    assert!(matches!(ReadGuard::open(&db.path), Err(Error::Unsupported)));
    assert!(!db.path.with_file_name("data.db-wal").exists());
}

#[test]
fn concurrent_sqlite_and_krylite_writers_do_not_lose_updates() {
    const ROUNDS: i64 = 32;
    let Some(db) = Fixture::new() else { return };
    let mut sqlite = db.live();
    sqlite.run(".timeout 10000");
    let mut pinned = ReadGuard::open(&db.path).unwrap();
    let start = Barrier::new(3);
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                let update = Statement::prepare("UPDATE items SET amount=? WHERE id=1").unwrap();
                let mut frames = vec![WalFrame::default(); 1024];
                start.wait();
                for _ in 0..ROUNDS {
                    let deadline = Instant::now() + Duration::from_secs(15);
                    loop {
                        let outcome = write_online(&db.path, &mut frames, SALT, 8, |tx| {
                            let n = read_amount(tx.reader([0; PAGE])?);
                            tx.execute(&update, &[Value::Integer(n + 1)], &mut [0; PAGE])
                        });
                        match outcome {
                            Ok(1) => break,
                            Err(Error::Busy) if Instant::now() < deadline => {
                                thread::sleep(Duration::from_millis(1))
                            }
                            other => panic!("unexpected writer result {other:?}"),
                        }
                    }
                }
            });
        }
        start.wait();
        for _ in 0..ROUNDS {
            sqlite.run("BEGIN IMMEDIATE; UPDATE items SET amount=amount+1 WHERE id=1; COMMIT;");
            assert_eq!(amount(&mut pinned), 20);
        }
    });
    drop(pinned);
    let expected = 20 + 3 * ROUNDS;
    assert_eq!(
        sqlite.run("SELECT amount FROM items; PRAGMA integrity_check;"),
        format!("{expected}\nok")
    );
    assert_eq!(sqlite.run("PRAGMA wal_checkpoint(TRUNCATE);"), "0|0|0");
    sqlite.close();
    assert_eq!(amount(&mut ReadGuard::open(&db.path).unwrap()), expected);
}
