use krylite::sqlite::{
    SqliteImageWriter, SqliteWriteBatch, WalFrame, WalSnapshot, checkpoint_sqlite_wal_indexed,
};
use krylite::{Error, Statement, Value};
use std::{env, fs, ops::ControlFlow, path::PathBuf, process::Command};

const SALT: [u32; 2] = [0x3431_55aa, 0xcafe_beef];

fn empty(size: usize) -> Vec<u8> {
    let mut main = Vec::new();
    SqliteImageWriter::begin(&mut main, size, 4096)
        .unwrap()
        .finish()
        .unwrap();
    main[18..20].fill(2);
    main
}

fn key(id: usize) -> Value {
    Value::Text(format!("{id:032}"))
}

fn ordered(count: usize, reverse: bool, vacuum: bool) -> Vec<u8> {
    let mut main = empty(512);
    if vacuum {
        main[52..56].copy_from_slice(&1u32.to_be_bytes());
    }
    let mut wal = Vec::new();
    let mut scratch = [0; 512];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 512).unwrap();
    tx.execute_ddl(
        "CREATE TABLE t(k TEXT PRIMARY KEY) WITHOUT ROWID",
        &mut scratch,
    )
    .unwrap();
    let insert = Statement::prepare("INSERT INTO t VALUES(?)").unwrap();
    for i in 0..count {
        let id = if reverse { count - 1 - i } else { i };
        assert_eq!(tx.execute(&insert, &[key(id)], &mut scratch), Ok(1));
    }
    let dirty = tx.dirty_pages();
    tx.commit().unwrap();
    assert_eq!(wal.len(), 32 + dirty * (512 + 24));
    let mut frames = vec![WalFrame::default(); dirty];
    checkpoint_sqlite_wal_indexed(&mut main, &mut wal, &mut scratch, &mut frames).unwrap();
    eprintln!(
        "rows={count} reverse={reverse} pages={} frames={dirty}",
        main.len() / 512
    );
    main
}

#[test]
fn ordered_index_splits_keep_completed_pages_dense() {
    let pages = [false, true].map(|reverse| {
        let main = ordered(1024, reverse, false);
        let snapshot = WalSnapshot::open(main.as_slice(), &[][..], &mut [], &mut []).unwrap();
        let mut reader = snapshot.into_reader([0; 512]).unwrap();
        let root = reader
            .find_table("t", &mut [0; 512])
            .unwrap()
            .unwrap()
            .root_page;
        let mut seen = 0;
        let _ = reader
            .scan_index(root, false, &mut [0; 512], |record| {
                assert_eq!(record.values().next().unwrap()?.to_owned()?, key(seen));
                seen += 1;
                Ok(ControlFlow::<()>::Continue(()))
            })
            .unwrap();
        assert_eq!(seen, 1024);
        main.len() / 512
    });
    // Each 512-byte leaf holds 13 keys. Allow for interior pages and partial roots.
    assert!(pages.iter().all(|&n| n < 110), "{pages:?}");
}

#[test]
fn unsearched_branch_cells_and_pointer_maps_are_checked_before_append() {
    let main = ordered(96, false, true);
    let root = 2 * 512;
    assert_eq!(main[root], 2);
    let first = root
        + usize::from(u16::from_be_bytes(
            main[root + 12..root + 14].try_into().unwrap(),
        ));
    let child = u32::from_be_bytes(main[first..first + 4].try_into().unwrap()) as usize;
    let map = 512 + (child - 3) * 5;
    assert_eq!(&main[map..map + 5], &[5, 0, 0, 0, 3]);
    let insert = Statement::prepare("INSERT INTO t VALUES(?)").unwrap();
    for (at, bytes) in [
        (root + 3, &[0xff, 0xff][..]),
        (root + 12, &[1, 0xff]),
        (root + 14, &main[root + 12..root + 14]),
        (root + 12, &main[root + 14..root + 16]),
        (root + 1, &[1, 0xff]),
        (first, &[0, 0, 0, 1]),
        (first + 4, &[0]),
        (map + 4, &[4]),
    ] {
        let mut damaged = main.clone();
        damaged[at..at + bytes.len()].copy_from_slice(bytes);
        let mut wal = Vec::new();
        let mut tx = SqliteWriteBatch::begin(&mut damaged, &mut wal, &mut [], SALT, 32).unwrap();
        assert_eq!(
            tx.execute(&insert, &[key(96)], &mut [0; 512]),
            Err(Error::Corrupt),
            "offset {at}"
        );
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
}

#[test]
fn rowid_leaf_edits_keep_signed_keys_and_reject_overlapping_freeblocks() {
    let mut main = empty(4096);
    let mut wal = Vec::new();
    let mut scratch = [0; 4096];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 8).unwrap();
    tx.execute_ddl(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)",
        &mut scratch,
    )
    .unwrap();
    let insert = Statement::prepare("INSERT INTO t VALUES(?,?)").unwrap();
    let delete = Statement::prepare("DELETE FROM t WHERE id=?").unwrap();
    let payload = |id: i64| Value::Text(format!("{id:0150}"));
    for id in [128, -1, i64::MIN, i64::MAX, 0, 16384, 127, 16383, -400] {
        assert_eq!(
            tx.execute(&insert, &[Value::Integer(id), payload(id)], &mut scratch),
            Ok(1)
        );
    }
    for id in [128, -1, 16384] {
        assert_eq!(
            tx.execute(&delete, &[Value::Integer(id)], &mut scratch),
            Ok(1)
        );
    }
    tx.commit().unwrap();
    checkpoint_sqlite_wal_indexed(
        &mut main,
        &mut wal,
        &mut scratch,
        &mut [WalFrame::default(); 8],
    )
    .unwrap();
    let snapshot = WalSnapshot::open(main.as_slice(), &[][..], &mut [], &mut []).unwrap();
    let mut reader = snapshot.into_reader([0; 4096]).unwrap();
    let root = reader
        .find_table("t", &mut scratch)
        .unwrap()
        .unwrap()
        .root_page;
    let mut keys = Vec::new();
    let _ = reader
        .scan(
            root,
            i64::MIN..=i64::MAX,
            false,
            &mut scratch,
            |id, record| {
                keys.push(id);
                assert_eq!(record.values().nth(1).unwrap()?.to_owned()?, payload(id));
                Ok(ControlFlow::<()>::Continue(()))
            },
        )
        .unwrap();
    assert_eq!(keys, [i64::MIN, -400, 0, 127, 16383, i64::MAX]);
    drop(reader);

    let page = (root as usize - 1) * 4096;
    let cell = u16::from_be_bytes([main[page + 8], main[page + 9]]);
    // A freeblock inside a live record must not be compacted into a valid page.
    let free = cell + 32;
    main[page + 1..page + 3].copy_from_slice(&free.to_be_bytes());
    let at = page + usize::from(free);
    main[at..at + 4].copy_from_slice(&[0, 0, 0, 4]);
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 8).unwrap();
    assert_eq!(
        tx.execute(&insert, &[Value::Integer(42), payload(42)], &mut scratch),
        Err(Error::Corrupt)
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert!(wal.is_empty());
}

#[test]
fn table_separators_route_equal_keys_and_validate_unvisited_children() {
    let mut main = empty(512);
    let mut wal = Vec::new();
    let mut scratch = [0; 512];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 64).unwrap();
    tx.execute_ddl(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)",
        &mut scratch,
    )
    .unwrap();
    let insert = Statement::prepare("INSERT INTO t VALUES(?,?)").unwrap();
    // Two 220-byte values fit per leaf. The first separator is the negative key -1.
    for id in -2..24 {
        tx.execute(
            &insert,
            &[Value::Integer(id), Value::Text("x".repeat(220))],
            &mut scratch,
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let mut frames = [WalFrame::default(); 64];
    checkpoint_sqlite_wal_indexed(&mut main, &mut wal, &mut scratch, &mut frames).unwrap();
    assert_eq!(main[512], 5);
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 64).unwrap();
    assert_eq!(
        tx.execute(
            &Statement::prepare("DELETE FROM t WHERE id=-1").unwrap(),
            &[],
            &mut scratch
        ),
        Ok(1)
    );
    assert_eq!(
        tx.execute(
            &insert,
            &[Value::Integer(-1), Value::Text("restored".into())],
            &mut scratch
        ),
        Ok(1)
    );
    tx.commit().unwrap();
    checkpoint_sqlite_wal_indexed(&mut main, &mut wal, &mut scratch, &mut frames).unwrap();
    // An insert at the right edge must also validate the leftmost child.
    let first = 512 + usize::from(u16::from_be_bytes([main[524], main[525]]));
    main[first..first + 4].copy_from_slice(&2u32.to_be_bytes());
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 64).unwrap();
    assert_eq!(
        tx.execute(&insert, &[Value::Integer(100), Value::Null], &mut scratch),
        Err(Error::Corrupt)
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert!(wal.is_empty());
}

#[test]
fn packed_index_search_preserves_scratch_limits_and_uniqueness() {
    let mut main = empty(4096);
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 32).unwrap();
    tx.execute_ddl(
        "CREATE TABLE t(k TEXT PRIMARY KEY) WITHOUT ROWID",
        &mut [0; 512],
    )
    .unwrap();
    let insert = Statement::prepare("INSERT INTO t VALUES(?)").unwrap();
    for id in 0..40 {
        let row = [Value::Text(format!("{id:0200}"))];
        assert_eq!(tx.execute(&insert, &row, &mut [0; 512]), Ok(1));
    }
    tx.commit().unwrap();
    let mut frames = [WalFrame::default(); 32];
    checkpoint_sqlite_wal_indexed(&mut main, &mut wal, &mut [0; 4096], &mut frames).unwrap();
    assert_eq!(main[4096], 2);
    let first = 4096 + usize::from(u16::from_be_bytes([main[4108], main[4109]]));
    // Skip the child pointer, two-byte length and three-byte record header.
    let promoted = std::str::from_utf8(&main[first + 9..first + 209])
        .unwrap()
        .to_owned();
    for (value, limit, error) in [
        (
            Value::Text("z".into()),
            128,
            Error::BufferTooSmall { required: 203 },
        ),
        (Value::Text(promoted), 512, Error::Constraint),
    ] {
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 32).unwrap();
        assert_eq!(
            tx.execute(&insert, &[value], &mut vec![0; limit]),
            Err(error)
        );
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn run(&self, sql: &str) -> String {
        let result = Command::new(env::var_os("KRYLITE_SQLITE3").unwrap())
            .args(["-batch", "-bail"])
            .arg(self.0.join("main.db"))
            .arg(sql)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout)
            .unwrap()
            .replace("\r\n", "\n")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn sqlite_checks_variable_keys_after_splits_deletes_and_collapse() {
    if env::var_os("KRYLITE_SQLITE3").is_none() {
        return;
    }
    fs::create_dir_all("target").unwrap();
    for (size, mode) in [(512, "FULL"), (4096, "INCREMENTAL"), (65536, "NONE")] {
        let dir =
            PathBuf::from("target").join(format!("sqlite-btree-{}-{size}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let db = Fixture(dir);
        db.run(&format!(
            "PRAGMA page_size={size}; PRAGMA auto_vacuum={mode}; PRAGMA journal_mode=WAL;
             CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT);
             CREATE UNIQUE INDEX up ON t(k); CREATE INDEX down ON t(k DESC);"
        ));
        let insert = Statement::prepare("INSERT INTO t VALUES(?,?)").unwrap();
        let mut scratch = vec![0; size + 2048];
        let mut rows = std::collections::BTreeMap::new();
        for round in 0..3 {
            let mut main = fs::read(db.0.join("main.db")).unwrap();
            let mut wal = Vec::new();
            let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 4096).unwrap();
            match round {
                0 => {
                    for id in 1..=513 {
                        let width = match id % 19 {
                            0 => size + 51,
                            // With a two-byte rowid, cross both the 512-byte page's
                            // local payload limit and the one-byte length limit.
                            1 => 96,
                            2 => 97,
                            3 => 121,
                            4 => 122,
                            _ if size == 512 => 32,
                            _ => 168,
                        };
                        let text = format!("{id:06}{}", "a".repeat(width - 6));
                        let params = [Value::Integer(id), Value::Text(text.clone())];
                        assert_eq!(tx.execute(&insert, &params, &mut scratch), Ok(1));
                        rows.insert(id, text);
                    }
                }
                1 => {
                    let delete =
                        Statement::prepare("DELETE FROM t WHERE id>=14 AND id<493").unwrap();
                    assert_eq!(tx.execute(&delete, &[], &mut scratch), Ok(479));
                    rows.retain(|&id, _| !(14..493).contains(&id));
                }
                _ => {
                    let delete = Statement::prepare("DELETE FROM t").unwrap();
                    assert_eq!(
                        tx.execute(&delete, &[], &mut scratch),
                        Ok(rows.len() as u64)
                    );
                    rows.clear();
                    tx.incremental_vacuum(0).unwrap();
                }
            }
            tx.commit().unwrap();
            fs::write(db.0.join("main.db-wal"), &wal).unwrap();
            let mut expected = String::from("ok\n");
            for (id, k) in rows.iter().chain(rows.iter().rev()) {
                expected.push_str(&format!("{id}|{k}\n"));
            }
            assert_eq!(
                db.run(
                    "PRAGMA integrity_check;
                     SELECT id,k FROM t INDEXED BY up ORDER BY k;
                     SELECT id,k FROM t INDEXED BY down ORDER BY k DESC;"
                ),
                expected,
                "{size} round {round}"
            );
            if mode != "NONE" && rows.is_empty() {
                assert_eq!(
                    db.run("PRAGMA page_count; PRAGMA freelist_count;"),
                    "5\n0\n"
                );
            }
        }
    }
}
