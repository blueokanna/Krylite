use krylite::sqlite::{
    SqliteImageWriter, SqliteWriteBatch, WalFrame, WalSnapshot, checkpoint_sqlite_wal_indexed,
};
use krylite::{Affinity, Column, Error, Schema, Statement, Value};
use std::{
    env, fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

const SALT: [u32; 2] = [0x512374ab, 0x9fc053be];

fn image(size: usize) -> Vec<u8> {
    let schema = Schema::new(
        vec![
            Column::new("id", Affinity::Integer),
            Column::new("body", Affinity::Blob),
        ],
        0,
    )
    .unwrap();
    let mut main = Vec::new();
    let mut writer = SqliteImageWriter::begin(&mut main, size, 8192).unwrap();
    writer
        .add_table("t", &schema, |rows| {
            rows.append(1, &[Value::Null, Value::Blob(vec![1; 20])])
        })
        .unwrap();
    writer.finish().unwrap();
    main[18..20].fill(2);
    main
}

fn sql(text: &str) -> Statement {
    Statement::prepare(text).unwrap()
}

#[test]
fn host_managed_index_pins_published_frames_and_rejects_torn_headers() {
    use krylite::sqlite::{WalIndex, snapshot_with_index, write_with_index};
    struct Index(Vec<u8>, bool);
    impl WalIndex for Index {
        fn prepare(&mut self, len: usize, grow: bool) -> krylite::Result<()> {
            if self.1 && grow {
                return Err(Error::Limit);
            }
            if self.0.len() < len {
                if !grow {
                    return Err(Error::Corrupt);
                }
                self.0.resize(len, 0);
            }
            Ok(())
        }
        fn load_slot(&self, at: usize) -> u16 {
            u16::from_ne_bytes(self.0[at..at + 2].try_into().unwrap())
        }
        fn load_word(&self, at: usize) -> u32 {
            u32::from_ne_bytes(self.0[at..at + 4].try_into().unwrap())
        }
        fn store_slot(&mut self, at: usize, v: u16) {
            self.0[at..at + 2].copy_from_slice(&v.to_ne_bytes());
        }
        fn store_word(&mut self, at: usize, v: u32) {
            self.0[at..at + 4].copy_from_slice(&v.to_ne_bytes());
        }
        fn barrier(&self) {}
    }
    let mut index = Index(vec![0; 32768], false);
    index.store_word(0, 3_007_000);
    index.0[12] = 1;
    let (mut a, mut b) = (0u32, 0u32);
    for offset in (0..40).step_by(8) {
        a = a.wrapping_add(index.load_word(offset)).wrapping_add(b);
        b = b.wrapping_add(index.load_word(offset + 4)).wrapping_add(a);
    }
    index.store_word(40, a);
    index.store_word(44, b);
    index.0.copy_within(0..48, 48);
    let mut main = image(512);
    let mut wal = Vec::new();
    let mut frames = [WalFrame::default(); 4];
    let mut scratch = [0; 512];
    write_with_index(
        &mut main,
        &mut wal,
        &mut index,
        &mut frames,
        SALT,
        4,
        |tx| {
            tx.execute(
                &sql("UPDATE t SET body='published' WHERE id=1"),
                &[],
                &mut scratch,
            )
        },
    )
    .unwrap();
    let mut spill = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 4).unwrap();
    spill
        .execute(
            &sql("UPDATE t SET body='hidden' WHERE id=1"),
            &[],
            &mut scratch,
        )
        .unwrap();
    spill.commit().unwrap();
    {
        let snap = snapshot_with_index(&mut main, &mut wal, &mut index, &mut scratch, &mut frames)
            .unwrap();
        let mut reader = snap.into_reader([0; 512]).unwrap();
        let row = reader.get(2, 1, &mut scratch).unwrap().unwrap();
        assert_eq!(
            row.values().nth(1).unwrap().unwrap().to_owned().unwrap(),
            Value::Text("published".into())
        );
    }
    let before = wal.clone();
    let published = index.0.clone();
    let update = |tx: &mut SqliteWriteBatch<'_, Vec<u8>, Vec<u8>>| {
        tx.execute(
            &sql("UPDATE t SET body='new' WHERE id=1"),
            &[],
            &mut [0; 512],
        )
    };
    index.1 = true;
    assert_eq!(
        write_with_index(
            &mut main,
            &mut wal,
            &mut index,
            &mut frames,
            SALT,
            4,
            update
        ),
        Err(Error::Limit)
    );
    assert_eq!(wal, before);
    assert_eq!(index.0, published);
    index.1 = false;
    index.0[136] ^= 1;
    assert_eq!(
        write_with_index(
            &mut main,
            &mut wal,
            &mut index,
            &mut frames,
            SALT,
            4,
            update
        ),
        Err(Error::Corrupt)
    );
    index.0[136] ^= 1;
    index.0[48] ^= 1;
    assert!(matches!(
        snapshot_with_index(&mut main, &mut wal, &mut index, &mut scratch, &mut frames),
        Err(Error::Busy)
    ));
    assert_eq!(
        write_with_index(
            &mut main,
            &mut wal,
            &mut index,
            &mut frames,
            SALT,
            4,
            |_| Ok(())
        ),
        Err(Error::Busy)
    );
    assert_eq!(wal, before);
    index.0[48] ^= 1;
    assert_eq!(
        write_with_index(
            &mut main,
            &mut wal,
            &mut index,
            &mut frames,
            SALT,
            4,
            update
        ),
        Ok(1)
    );
    let snap =
        snapshot_with_index(&mut main, &mut wal, &mut index, &mut scratch, &mut frames).unwrap();
    let mut reader = snap.into_reader([0; 512]).unwrap();
    let row = reader.get(2, 1, &mut scratch).unwrap().unwrap();
    assert_eq!(
        row.values().nth(1).unwrap().unwrap().to_owned().unwrap(),
        Value::Text("new".into())
    );
}

#[test]
fn one_frame_for_many_hot_updates_and_no_io_on_batch_failure() {
    let mut main = image(512);
    let mut wal = Vec::new();
    let mut record = [0; 2048];
    let stmt = sql("UPDATE t SET body=? WHERE id=1");
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 1).unwrap();
    for i in 0..128 {
        assert_eq!(
            tx.execute(&stmt, &[Value::Blob(vec![i; 20])], &mut record),
            Ok(1)
        );
    }
    assert_eq!(tx.dirty_pages(), 1);
    {
        let mut reader = tx.reader([0; 512]).unwrap();
        let mut seen = Vec::new();
        sql("SELECT body FROM t WHERE id = 1")
            .query_sqlite(&mut reader, &[], &mut record, |row| {
                seen.push(row[0].clone());
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(seen, [Value::Blob(vec![127; 20])]);
    }
    tx.commit().unwrap();
    assert_eq!(wal.len(), 32 + 24 + 512);
    let original = wal.clone();
    for (statement, error) in [
        ("INSERT INTO t VALUES (2,3),(1,4)", Error::Constraint),
        ("UPDATE t SET body=?", Error::Bindings),
        ("UPDATE t SET missing=0", Error::NoSuchColumn),
    ] {
        let mut frames = [WalFrame::default()];
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 8).unwrap();
        tx.execute(&sql("INSERT INTO t VALUES (3,4)"), &[], &mut record)
            .unwrap();
        assert_eq!(tx.execute(&sql(statement), &[], &mut record), Err(error));
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert_eq!(wal, original);
    }
    let mut frames = [WalFrame::default()];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 1).unwrap();
    assert_eq!(
        tx.execute(&stmt, &[Value::Blob(vec![0; 1900])], &mut record),
        Err(Error::Limit)
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert_eq!(wal, original);
}

struct Meter<'a> {
    bytes: &'a [u8],
    pages: usize,
}

impl krylite::sqlite::ReadAt for Meter<'_> {
    fn byte_len(&self) -> Result<u64, krylite::StorageError> {
        self.bytes.byte_len()
    }
    fn read_exact_at(
        &mut self,
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<(), krylite::StorageError> {
        self.pages += usize::from(buffer.len() == 512);
        self.bytes.read_exact_at(offset, buffer)
    }
}

#[test]
fn reordered_foreign_keys_seek_parent_indexes_and_skip_unrelated_blobs() {
    let Some(db) = Fixture::new() else { return };
    db.run(
        "PRAGMA page_size=512; PRAGMA journal_mode=WAL;
        CREATE TABLE p(a INT, b TEXT, PRIMARY KEY(a DESC,b)) WITHOUT ROWID;
        CREATE TABLE q(id INTEGER PRIMARY KEY, a INT, b TEXT, payload BLOB);
        CREATE UNIQUE INDEX uq ON q(a,b DESC);
        CREATE TABLE c(x TEXT, y INT, FOREIGN KEY(x,y) REFERENCES p(b,a),
            FOREIGN KEY(x,y) REFERENCES q(b,a) DEFERRABLE INITIALLY DEFERRED);
        WITH RECURSIVE s(i) AS(VALUES(1) UNION ALL SELECT i+1 FROM s WHERE i<4096)
        INSERT INTO p SELECT i,'k'||i FROM s;
        INSERT INTO q SELECT a,a,b,CASE WHEN a=1 THEN zeroblob(100000) END FROM p;",
    );
    let bytes = db.main();
    let mut main = Meter {
        bytes: &bytes,
        pages: 0,
    };
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
    let mut scratch = [0; 1024];
    assert_eq!(
        tx.execute(
            &sql("INSERT INTO c VALUES('k1',1),('k3000',3000),('k4096',4096)"),
            &[],
            &mut scratch
        ),
        Ok(3)
    );
    for text in [
        "INSERT OR IGNORE INTO q(id) VALUES(1)",
        "INSERT INTO q(a,b) VALUES(1,'k1') ON CONFLICT(b,a) DO NOTHING",
    ] {
        assert_eq!(tx.execute(&sql(text), &[], &mut scratch), Ok(0));
    }
    tx.commit().unwrap();
    assert!(main.pages < 64, "{} full-page reads", main.pages);
    fs::write(db.0.join("main.db-wal"), wal).unwrap();
    assert_eq!(
        db.run("PRAGMA integrity_check; PRAGMA foreign_key_check; SELECT count(*) FROM c;"),
        "ok\n3\n"
    );
}

#[test]
fn repeated_updates_reuse_clean_branches_without_staging_them() {
    let Some(db) = Fixture::new() else { return };
    db.run(
        "PRAGMA auto_vacuum=NONE; PRAGMA page_size=512; PRAGMA journal_mode=WAL;
        CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
        WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<900)
        INSERT INTO t SELECT i, 1000 FROM seq;",
    );
    let bytes = db.main();
    let mut main = Meter {
        bytes: &bytes,
        pages: 0,
    };
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 1).unwrap();
    let update = sql("UPDATE t SET v=? WHERE id=455");
    for i in 1001..=1032 {
        assert_eq!(
            tx.execute(&update, &[Value::Integer(i)], &mut [0; 512]),
            Ok(1)
        );
    }
    assert_eq!(tx.dirty_pages(), 1);
    tx.commit().unwrap();
    assert_eq!(main.pages, 3, "one catalog, one root and one leaf read");
    fs::write(db.0.join("main.db-wal"), wal).unwrap();
    assert_eq!(
        db.run("PRAGMA integrity_check; SELECT v FROM t WHERE id=455;"),
        "ok\n1032\n"
    );
}

#[test]
fn partial_index_updates_touch_only_changed_entries() {
    let Some(db) = Fixture::new() else { return };
    db.run(
        "PRAGMA auto_vacuum=NONE; PRAGMA page_size=512; PRAGMA journal_mode=WAL;
        CREATE TABLE t(id INTEGER PRIMARY KEY, code TEXT, active INT);
        CREATE UNIQUE INDEX live ON t(code DESC) WHERE active>0;
        INSERT INTO t VALUES(1,'Alpha',1),(2,'Alpha',0),(3,'Keep',1),(4,'Dormant',0);",
    );
    let bytes = db.main();
    let mut main = Meter {
        bytes: &bytes,
        pages: 0,
    };
    let mut wal = Vec::new();
    let mut scratch = [0; 512];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 8).unwrap();
    for text in [
        "UPDATE t SET active=2 WHERE id=1",
        "UPDATE t SET active=-1 WHERE id=4",
    ] {
        assert_eq!(tx.execute(&sql(text), &[], &mut scratch), Ok(1));
    }
    let dirty = tx.dirty_pages();
    tx.commit().unwrap();
    assert_eq!((main.pages, dirty, wal.len()), (3, 1, 32 + 24 + 512));

    let original = wal.clone();
    let mut frames = [WalFrame::default()];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 8).unwrap();
    assert_eq!(
        tx.execute(&sql("UPDATE t SET active=1 WHERE id=2"), &[], &mut scratch),
        Err(Error::Constraint),
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert_eq!(wal, original);

    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 8).unwrap();
    for text in [
        "UPDATE t SET active=0 WHERE id=1",
        "UPDATE t SET active=1 WHERE id=2",
        "UPDATE t SET code='Beta' WHERE id=3",
    ] {
        assert_eq!(tx.execute(&sql(text), &[], &mut scratch), Ok(1));
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), wal).unwrap();
    assert_eq!(
        db.run("PRAGMA integrity_check; SELECT id,code FROM t INDEXED BY live WHERE active>0 ORDER BY code DESC;"),
        "ok\n3|Beta\n2|Alpha\n",
    );
}

#[test]
fn point_update_of_local_field_skips_unrelated_overflow() {
    let schema = Schema::new(
        vec![
            Column::new("id", Affinity::Integer),
            Column::new("tick", Affinity::Integer),
            Column::new("body", Affinity::Blob),
        ],
        0,
    )
    .unwrap();
    let mut bytes = Vec::new();
    let mut writer = SqliteImageWriter::begin(&mut bytes, 512, 1_100_000).unwrap();
    writer
        .add_table("t", &schema, |rows| {
            rows.append(
                1,
                &[
                    Value::Null,
                    Value::Integer(1234),
                    Value::Blob(vec![6; 1_048_576]),
                ],
            )
        })
        .unwrap();
    writer.finish().unwrap();
    bytes[18..20].fill(2);
    let mut main = Meter {
        bytes: &bytes,
        pages: 0,
    };
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 1).unwrap();
    let update = sql("UPDATE t SET tick=? WHERE id=1");
    for tick in 1235..=1300 {
        assert_eq!(
            tx.execute(&update, &[Value::Integer(tick)], &mut [0; 128]),
            Ok(1)
        );
    }
    tx.commit().unwrap();
    assert_eq!(main.pages, 2, "one catalog and one leaf read");
    let mut index = [WalFrame::default()];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut index, SALT, 4).unwrap();
    let mut scratch = vec![0; 1_100_000];
    {
        let mut reader = tx.reader([0; 512]).unwrap();
        let table = reader.find_table("t", &mut scratch).unwrap().unwrap();
        let record = reader
            .get(table.root_page, 1, &mut scratch)
            .unwrap()
            .unwrap();
        let mut values = record.values();
        assert_eq!(
            values.nth(1).unwrap().unwrap().to_owned().unwrap(),
            Value::Integer(1300)
        );
        assert_eq!(
            values.next().unwrap().unwrap().to_owned().unwrap(),
            Value::Blob(vec![6; 1_048_576])
        );
    }
    assert!(matches!(
        tx.execute(&update, &[Value::Integer(i64::MAX)], &mut [0; 128]),
        Err(Error::BufferTooSmall { .. })
    ));
    assert_eq!(tx.commit(), Err(Error::Poisoned));
}

#[test]
fn sparse_blob_patches_and_equal_size_sql_touch_only_changed_pages() {
    use krylite::sqlite::BlobTarget;
    let mut main = image(512);
    let mut wal = Vec::new();
    let mut scratch = vec![0; 130_000];
    let mut frames = vec![WalFrame::default(); 300];
    let mut data = vec![0; 120_000];
    let update = sql("UPDATE t SET body=? WHERE id=1");
    let target = BlobTarget {
        table: "t",
        rowid: 1,
        column: "body",
    };
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 300).unwrap();
    tx.execute(&update, &[Value::Blob(data.clone())], &mut scratch)
        .unwrap();
    tx.commit().unwrap();
    let original_len = wal.len();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 2).unwrap();
    tx.patch_blob(target, 0, &mut data.as_slice(), &mut [0; 256])
        .unwrap();
    assert_eq!(tx.dirty_pages(), 0);
    tx.patch_blob(target, 90_000, &mut &[7][..], &mut [0; 256])
        .unwrap();
    data[90_000] = 7;
    data[20_000] = 9;
    assert_eq!(
        tx.execute(&update, &[Value::Blob(data.clone())], &mut scratch),
        Ok(1)
    );
    assert_eq!(tx.dirty_pages(), 2);
    tx.commit().unwrap();
    assert_eq!(wal.len() - original_len, 2 * (512 + 24));
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 2).unwrap();
    {
        let mut reader = tx.reader([0; 512]).unwrap();
        let table = reader.find_table("t", &mut scratch).unwrap().unwrap();
        let stored = reader
            .get(table.root_page, 1, &mut scratch)
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.values().nth(1).unwrap().unwrap().to_owned().unwrap(),
            Value::Blob(data)
        );
    }
    assert_eq!(
        tx.patch_blob(target, 119_999, &mut &[0, 1][..], &mut [0; 256]),
        Err(Error::InvalidValue)
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
}

#[test]
fn split_grow_collapse_and_reuse_overflow_with_committed_overlay() {
    for size in [512, 4096, 65536] {
        let mut main = image(size);
        let mut wal = Vec::new();
        let mut scratch = vec![0; size * 3];
        let mut index = vec![WalFrame::default(); 2048];
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut index, SALT, 1024).unwrap();
        let insert = sql("INSERT INTO t VALUES (?,?)");
        for i in (-65..=75)
            .rev()
            .filter(|&i| i != 1)
            .chain([i64::MIN, i64::MAX])
        {
            tx.execute(
                &insert,
                &[Value::Integer(i), Value::Blob(vec![i as u8; size / 3])],
                &mut scratch,
            )
            .unwrap();
        }
        assert_eq!(
            tx.execute(
                &sql("UPDATE t SET body=? WHERE id>=-1 AND id<=3"),
                &[Value::Blob(vec![42; size * 2])],
                &mut scratch
            ),
            Ok(5)
        );
        tx.commit().unwrap();
        let count = {
            let snapshot =
                WalSnapshot::open(main.as_slice(), wal.as_slice(), &mut scratch, &mut index)
                    .unwrap();
            let count = snapshot.page_count();
            let mut reader = snapshot.into_reader(vec![0; size]).unwrap();
            let table = reader.find_table("t", &mut scratch).unwrap().unwrap();
            let mut keys = Vec::new();
            let _ = reader
                .scan(
                    table.root_page,
                    i64::MIN..=i64::MAX,
                    false,
                    &mut scratch,
                    |id, record| {
                        keys.push(id);
                        let expected = if (-1..=3).contains(&id) {
                            vec![42; size * 2]
                        } else {
                            vec![id as u8; size / 3]
                        };
                        assert_eq!(
                            record.values().nth(1).unwrap()?.to_owned()?,
                            Value::Blob(expected)
                        );
                        Ok(std::ops::ControlFlow::<()>::Continue(()))
                    },
                )
                .unwrap();
            assert_eq!(keys.len(), 143);
            count
        };
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut index, SALT, 1024).unwrap();
        assert_eq!(
            tx.execute(&sql("DELETE FROM t"), &[], &mut scratch),
            Ok(143)
        );
        tx.execute(
            &insert,
            &[Value::Null, Value::Blob(vec![8; size * 2])],
            &mut scratch,
        )
        .unwrap();
        tx.commit().unwrap();
        let checkpoint =
            checkpoint_sqlite_wal_indexed(&mut main, &mut wal, &mut scratch, &mut index).unwrap();
        assert_eq!(checkpoint.database_pages, count);
        let snap = WalSnapshot::open(main.as_slice(), &[][..], &mut [], &mut []).unwrap();
        let mut reader = snap.into_reader(vec![0; size]).unwrap();
        let table = reader.find_table("t", &mut scratch).unwrap().unwrap();
        assert!(
            reader
                .get(table.root_page, 1, &mut scratch)
                .unwrap()
                .is_some()
        );
    }
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Option<Self> {
        env::var_os("KRYLITE_SQLITE3")?;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = env::temp_dir().join(format!(
            "krylite-pages-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Some(Self(dir))
    }
    fn run(&self, query: &str) -> String {
        let result = Command::new(env::var_os("KRYLITE_SQLITE3").unwrap())
            .args(["-batch", "-bail"])
            .arg(self.0.join("main.db"))
            .arg(query)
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
    fn main(&self) -> Vec<u8> {
        fs::read(self.0.join("main.db")).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn stock_sqlite_reopens_multilevel_indexes_and_enforces_constraints() {
    let Some(db) = Fixture::new() else { return };
    db.run("PRAGMA page_size=512; PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL;
        CREATE TABLE t(id INTEGER PRIMARY KEY, tag TEXT UNIQUE, n INTEGER NOT NULL CHECK(n>=0), data BLOB, UNIQUE(n,tag));
        CREATE INDEX ix ON t(n DESC,id ASC); CREATE INDEX large ON t(data);
        CREATE TABLE aux(label TEXT);
        WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<660)
        INSERT INTO t SELECT i,'r'||i,i%8,zeroblob(i%13) FROM ids;");
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut record = [0; 4096];
    for failing in [
        "INSERT INTO t VALUES(700,'r14',4,X'')",
        "UPDATE t SET tag='r5' WHERE id=6",
        "UPDATE t SET n=NULL WHERE id=9",
        "UPDATE t SET n=-1 WHERE id=9",
    ] {
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 1024).unwrap();
        assert_eq!(
            tx.execute(&sql(failing), &[], &mut record),
            Err(Error::Constraint),
            "{failing}"
        );
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 4096).unwrap();
    let indexed = krylite::sqlite::BlobTarget {
        table: "t",
        rowid: 1,
        column: "data",
    };
    assert_eq!(
        tx.patch_blob(indexed, 0, &mut &[3][..], &mut record),
        Err(Error::Unsupported)
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 4096).unwrap();
    let insert = sql("INSERT INTO t(tag,n,data) VALUES (?,?,?)");
    for i in 661..=980 {
        tx.execute(
            &insert,
            &[
                Value::Text(format!("r{i}")),
                Value::Integer(i % 8),
                Value::Blob(vec![i as u8; if i % 11 == 0 { 1200 } else { 10 }]),
            ],
            &mut record,
        )
        .unwrap();
    }
    assert_eq!(
        tx.execute(
            &sql("UPDATE t SET n=44, data=? WHERE id>=100 AND id<300"),
            &[Value::Blob(vec![98; 280])],
            &mut record
        ),
        Ok(200)
    );
    assert_eq!(
        tx.execute(
            &sql("DELETE FROM t WHERE id>=195 AND id<=810"),
            &[],
            &mut record
        ),
        Ok(616)
    );
    assert_eq!(
        tx.execute(&sql("INSERT INTO t(n) VALUES (4),(4)"), &[], &mut record),
        Ok(2)
    );
    tx.execute(&sql("INSERT INTO aux VALUES ('a'),('b')"), &[], &mut record)
        .unwrap();
    tx.execute(
        &sql("UPDATE aux SET label='z' WHERE rowid=2"),
        &[],
        &mut record,
    )
    .unwrap();
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    assert_eq!(db.run("PRAGMA integrity_check; SELECT count(*),min(id),max(id) FROM t; SELECT count(*),sum(length(data)) FROM t INDEXED BY ix WHERE n=44; SELECT id FROM t WHERE tag='r880'; SELECT * FROM aux ORDER BY rowid;"), "ok\n366|1|982\n95|26600\n880\na\nz\n");
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 4096).unwrap();
    assert_eq!(tx.execute(&sql("DELETE FROM t"), &[], &mut record), Ok(366));
    tx.execute(
        &sql("INSERT INTO t VALUES (5,'r1',9,NULL)"),
        &[],
        &mut record,
    )
    .unwrap();
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    assert_eq!(
        db.run("PRAGMA integrity_check; SELECT * FROM t;"),
        "ok\n5|r1|9|\n"
    );
}

#[test]
fn streaming_join_clears_added_columns_between_new_and_old_rows() {
    let Some(db) = Fixture::new() else { return };
    db.run(
        "PRAGMA journal_mode=WAL; CREATE TABLE t(id INTEGER PRIMARY KEY, parent INT);
        INSERT INTO t VALUES(1,1); ALTER TABLE t ADD COLUMN extra TEXT;
        INSERT INTO t VALUES(2,9,'missing'),(3,3,'new');",
    );
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 4).unwrap();
    let mut reader = tx.reader([0; 4096]).unwrap();
    let mut output = Vec::new();
    sql("SELECT a.extra,b.extra FROM t a LEFT JOIN t b ON a.parent=b.id ORDER BY a.id DESC")
        .query_sqlite(&mut reader, &[], &mut [0; 512], |row| {
            output.push(row.to_vec());
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(
        output,
        [
            vec![Value::Text("new".into()); 2],
            vec![Value::Text("missing".into()), Value::Null],
            vec![Value::Null; 2]
        ]
    );
}

#[test]
fn hidden_rowids_and_added_column_defaults_survive_join_and_writes() {
    let Some(db) = Fixture::new() else { return };
    db.run(
        "PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL;
        CREATE TABLE items(rowid TEXT COLLATE BINARY, name TEXT);
        INSERT INTO items VALUES ('stored','first');
        ALTER TABLE items ADD COLUMN score INTEGER NOT NULL DEFAULT '17';
        CREATE INDEX scored ON items(score DESC);
        CREATE TABLE tags(id INTEGER NOT NULL PRIMARY KEY, label TEXT DEFAULT ('none'));
        INSERT INTO tags(id) VALUES(1);",
    );
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
    let mut scratch = [0; 1024];
    tx.execute(
        &sql("INSERT INTO items(name) VALUES ('second')"),
        &[],
        &mut scratch,
    )
    .unwrap();
    {
        let mut reader = tx.reader([0; 4096]).unwrap();
        let mut joined = Vec::new();
        let names = sql("SELECT i.*,i._rowid_,t.label FROM items AS i LEFT JOIN tags AS t ON t.id=i.oid ORDER BY i._rowid_")
            .query_sqlite(&mut reader, &[], &mut scratch, |row| {
                joined.push(row.to_vec());
                Ok(std::ops::ControlFlow::Continue(()))
            }).unwrap();
        assert_eq!(names.len(), 5);
        assert_eq!(
            joined,
            [
                vec![
                    Value::Text("stored".into()),
                    Value::Text("first".into()),
                    Value::Integer(17),
                    Value::Integer(1),
                    Value::Text("none".into())
                ],
                vec![
                    Value::Null,
                    Value::Text("second".into()),
                    Value::Integer(17),
                    Value::Integer(2),
                    Value::Null
                ]
            ]
        );
        let names = sql("SELECT * FROM items WHERE score=17")
            .query_sqlite(&mut reader, &[], &mut scratch, |row| {
                assert_eq!(row.len(), 3);
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(names, ["rowid", "name", "score"]);
    }
    assert_eq!(
        tx.execute(
            &sql("UPDATE items SET score=18 WHERE oid=1"),
            &[],
            &mut scratch
        ),
        Ok(1)
    );
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    assert_eq!(
        db.run("PRAGMA integrity_check; SELECT _rowid_,* FROM items ORDER BY score DESC;"),
        "ok\n1|stored|first|18\n2||second|17\n"
    );
}

#[test]
fn generated_page_edits_match_stock_sqlite_after_each_commit() {
    use std::collections::BTreeSet;
    let Some(db) = Fixture::new() else { return };
    let reference = Fixture::new().unwrap();
    let seed = "PRAGMA page_size=512; PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL;
        CREATE TABLE t(id INTEGER PRIMARY KEY, tag TEXT UNIQUE, n INTEGER CHECK(n>=0), data TEXT);
        CREATE INDEX composite ON t(n DESC, tag ASC); CREATE INDEX payload ON t(data DESC);";
    db.run(seed);
    reference.run(seed);
    let mut ids = BTreeSet::new();
    let mut state = 0x59ead736u32;
    let mut next = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state
    };
    let mut scratch = [0; 2048];
    for round in 0..12 {
        let mut main = db.main();
        let mut wal = Vec::new();
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 2048).unwrap();
        let mut script = String::from("BEGIN;");
        for i in 0..36 {
            let key = (next() >> 8) % 132;
            let key = i64::from(key) - 66;
            let n = next() % 17;
            let operation = next() >> 24;
            let tag = if operation.is_multiple_of(5) {
                "NULL".to_string()
            } else {
                format!("'k{round}-{i}'")
            };
            let len = [0, 3, 31, 98, 450, 480, 550, 1020][(next() >> 29) as usize];
            let data = char::from(b'a' + n as u8).to_string().repeat(len);
            let statement = if ids.insert(key) {
                format!("INSERT INTO t VALUES ({key},{tag},{n},'{data}')")
            } else if operation < 90 {
                ids.remove(&key);
                format!("DELETE FROM t WHERE id={key}")
            } else {
                format!("UPDATE t SET tag={tag},n={n},data='{data}' WHERE id={key}")
            };
            assert_eq!(
                tx.execute(&sql(&statement), &[], &mut scratch),
                Ok(1),
                "round {round} step {i}"
            );
            script.push_str(&statement);
            script.push(';');
        }
        tx.commit().unwrap();
        fs::write(db.0.join("main.db-wal"), wal).unwrap();
        script.push_str("COMMIT;");
        reference.run(&script);
        let query =
            "PRAGMA integrity_check; SELECT * FROM t INDEXED BY composite ORDER BY n DESC,tag,id;";
        let actual = db.run(query);
        assert!(
            actual.starts_with("ok\n"),
            "round {round} {:?}",
            actual.lines().next()
        );
        assert_eq!(actual, reference.run(query), "round {round}");
    }
}

#[test]
fn immediate_references_use_the_final_statement_image_and_follow_key_changes() {
    let Some(db) = Fixture::new() else { return };
    db.run(
        "PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;
        CREATE TABLE p(id INTEGER PRIMARY KEY, name TEXT UNIQUE, boss INTEGER REFERENCES p);
        CREATE TABLE c(id INTEGER PRIMARY KEY, pid INTEGER, FOREIGN KEY(pid) REFERENCES p(id));
        CREATE INDEX by_parent ON c(pid);
        CREATE TABLE codes(code TEXT PRIMARY KEY);
        CREATE TABLE refs(id INTEGER PRIMARY KEY, code BLOB REFERENCES codes(code));
        INSERT INTO codes VALUES('1'); INSERT INTO refs VALUES(1,1);
        INSERT INTO p VALUES(1,'a',NULL),(2,'b',1); INSERT INTO c VALUES(1,2);",
    );
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 4096];
    for failing in [
        "UPDATE c SET pid=3 WHERE id=1",
        "DELETE FROM p WHERE id=2",
        "UPDATE p SET id=9 WHERE id=1",
        "INSERT INTO c VALUES (2,8)",
        "UPDATE c SET rowid=NULL WHERE id=1",
        "UPDATE refs SET code=1.0 WHERE id=1",
    ] {
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
        assert_eq!(
            tx.execute(&sql(failing), &[], &mut scratch),
            Err(Error::Constraint),
            "{failing}"
        );
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
    for statement in [
        "INSERT INTO p VALUES (3,'c',4),(4,'d',NULL)",
        "DELETE FROM p WHERE id>=3",
        "UPDATE c SET pid=NULL WHERE id=1",
        "UPDATE p SET id=-5 WHERE id=2",
        "UPDATE c SET rowid=7,pid=-5 WHERE id=1",
    ] {
        tx.execute(&sql(statement), &[], &mut scratch).unwrap();
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    assert_eq!(db.run("PRAGMA foreign_key_check; PRAGMA integrity_check; SELECT p.name,c.id FROM c JOIN p ON p.id=c.pid;"), "ok\nb|7\n");
}

#[test]
fn first_schema_commit_is_atomic_and_conditional_ddl_validates_the_whole_input() {
    let Some(db) = Fixture::new() else { return };
    db.run("PRAGMA auto_vacuum=NONE; PRAGMA page_size=512; PRAGMA journal_mode=WAL;");
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 1024];
    for bad in [
        "CREATE TABLE IF NOT EXISTS t(x); DROP TABLE t",
        "CREATE INDEX IF NOT EXISTS ix ON t(k); SELECT 1",
        "CREATE TRIGGER IF NOT EXISTS tr AFTER INSERT ON t BEGIN INSERT INTO dest VALUES(1); END; DELETE FROM t",
    ] {
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 12).unwrap();
        for ddl in [
            "CREATE TABLE t(k INTEGER PRIMARY KEY)",
            "CREATE INDEX ix ON t(k)",
            "CREATE TABLE dest(k INT)",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO dest VALUES(NEW.k); END",
        ] {
            tx.execute_ddl(ddl, &mut scratch).unwrap();
        }
        assert!(tx.execute_ddl(bad, &mut scratch).is_err());
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 12).unwrap();
    tx.execute_ddl(
        "CREATE TABLE t(k TEXT PRIMARY KEY) WITHOUT ROWID",
        &mut scratch,
    )
    .unwrap();
    tx.execute(&sql("INSERT INTO t VALUES('first')"), &[], &mut scratch)
        .unwrap();
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    assert_eq!(
        db.run("PRAGMA integrity_check; SELECT k FROM t;"),
        "ok\nfirst\n"
    );
}

#[test]
fn unrelated_preexisting_orphans_do_not_block_valid_changes() {
    let Some(db) = Fixture::new() else { return };
    db.run(
        "PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=OFF;
        CREATE TABLE p(id INTEGER PRIMARY KEY);
        CREATE TABLE c(id INTEGER PRIMARY KEY, pid INT REFERENCES p, v INT);
        INSERT INTO p VALUES(1); INSERT INTO c VALUES(1,404,12);",
    );
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 1024];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 12).unwrap();
    for stmt in [
        "UPDATE c SET v=13 WHERE id=1",
        "INSERT INTO c VALUES(2,1,14)",
        "INSERT INTO p VALUES(2)",
        "DELETE FROM p WHERE id=2",
    ] {
        assert_eq!(tx.execute(&sql(stmt), &[], &mut scratch), Ok(1));
    }
    assert_eq!(
        tx.execute(&sql("DELETE FROM p WHERE id=1"), &[], &mut scratch),
        Err(Error::Constraint)
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert!(wal.is_empty());
}

#[test]
fn ddl_rebuilds_catalog_and_indexes_atomically_in_the_page_batch() {
    let Some(db) = Fixture::new() else { return };
    db.run("PRAGMA auto_vacuum=NONE; PRAGMA page_size=512; PRAGMA journal_mode=WAL; CREATE TABLE seed(id INTEGER PRIMARY KEY, v TEXT);
        WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<300) INSERT INTO seed SELECT i,printf('k%04d',i) FROM seq;");
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 8192];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 512).unwrap();
    tx.execute_ddl("CREATE TABLE must_rollback(x TEXT)", &mut scratch)
        .unwrap();
    assert_eq!(
        tx.execute_ddl(
            "CREATE UNIQUE INDEX duplicate ON seed(length(v))",
            &mut scratch
        ),
        Err(Error::Constraint)
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert!(wal.is_empty());
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 512).unwrap();
    for ddl in [
        "CREATE TABLE IF NOT EXISTS seed(x INTEGER)",
        "CREATE UNIQUE INDEX IF NOT EXISTS folded ON seed(lower(v) DESC) WHERE id>0",
        "CREATE TABLE audit(tag TEXT, note TEXT DEFAULT 'n''a')",
        "CREATE TABLE new_table(k TEXT, code INT, v TEXT UNIQUE, PRIMARY KEY(code,k DESC)) WITHOUT ROWID",
        "CREATE TRIGGER on_new AFTER INSERT ON new_table BEGIN INSERT INTO audit(tag) VALUES(NEW.v); END",
        "CREATE TABLE child(id INTEGER PRIMARY KEY, x INTEGER, y TEXT, FOREIGN KEY(x,y) REFERENCES new_table(code,k) ON DELETE CASCADE)",
        "CREATE INDEX by_key ON child(x,y)",
        "CREATE TABLE extra(id INTEGER PRIMARY KEY, data BLOB, x TEXT UNIQUE)",
        "CREATE INDEX extra_ix ON extra(data)",
    ] {
        tx.execute_ddl(ddl, &mut scratch)
            .unwrap_or_else(|e| panic!("{ddl}: {e:?}"));
    }
    for statement in [
        "INSERT INTO new_table VALUES('n',7,'audit')",
        "INSERT INTO child VALUES (1,7,'n')",
    ] {
        tx.execute(&sql(statement), &[], &mut scratch).unwrap();
    }
    tx.execute(
        &sql("INSERT INTO extra VALUES(1,?,'a')"),
        &[Value::Blob(vec![2; 5000])],
        &mut scratch,
    )
    .unwrap();
    for ddl in [
        "DROP TABLE extra",
        "DROP INDEX by_key",
        "DROP TRIGGER on_new",
        "ALTER TABLE new_table ADD COLUMN more INT NOT NULL DEFAULT 42",
        "DROP TABLE IF EXISTS extra",
    ] {
        tx.execute_ddl(ddl, &mut scratch)
            .unwrap_or_else(|e| panic!("{ddl}: {e:?}"));
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    assert_eq!(db.run("PRAGMA integrity_check; PRAGMA foreign_key_check; SELECT * FROM new_table; SELECT * FROM audit; SELECT count(*) FROM sqlite_schema WHERE name IN ('must_rollback','extra','on_new','by_key'); SELECT id FROM seed INDEXED BY folded WHERE lower(v)='k0250' AND id>0; PRAGMA foreign_keys=ON; DELETE FROM new_table; SELECT count(*) FROM child;"), "ok\nn|7|audit|42\naudit|n'a\n0\n250\n0\n");
}

#[test]
fn rename_preserves_foreign_keys_indexes_and_conditional_triggers() {
    let Some(db) = Fixture::new() else { return };
    let oracle = Fixture::new().unwrap();
    let seed = "PRAGMA auto_vacuum=FULL; PRAGMA page_size=512; PRAGMA journal_mode=WAL;
        CREATE TABLE items(id INTEGER PRIMARY KEY, items TEXT UNIQUE, qty INTEGER, note TEXT DEFAULT 'items');
        CREATE TABLE refs(item INTEGER REFERENCES items(id) ON UPDATE CASCADE);
        CREATE INDEX search_items ON items(lower(items));
        CREATE TABLE audit(id INTEGER, qty INT, note TEXT);
        INSERT INTO items(id,items,qty) VALUES(1,'Apple',2),(2,'Orange',NULL);
        INSERT INTO refs VALUES(1);";
    db.run(seed);
    oracle.run(seed);
    let ddl = [
        "CREATE TRIGGER changed AFTER UPDATE OF id, qty, note ON items FOR EACH ROW WHEN NEW.qty >= OLD.qty AND NEW.note IS NOT NULL BEGIN INSERT INTO audit VALUES(NEW.id,OLD.qty,'items'); END",
        "ALTER TABLE ITEMS RENAME TO \"sales items\"",
        "ALTER TABLE audit RENAME TO history",
    ];
    let changes = [
        "UPDATE \"sales items\" SET rowid=7 WHERE id=1",
        "UPDATE \"sales items\" SET qty=2 WHERE id=7",
        "UPDATE \"sales items\" SET qty=3",
        "UPDATE \"sales items\" SET note=NULL WHERE id=7",
        "UPDATE \"sales items\" SET qty=1 WHERE id=2",
    ];
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 4096];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 64).unwrap();
    for step in ddl {
        tx.execute_ddl(step, &mut scratch)
            .unwrap_or_else(|e| panic!("{step}: {e:?}"));
    }
    for step in changes {
        tx.execute(&sql(step), &[], &mut scratch).unwrap();
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    oracle.run(&format!(
        "PRAGMA legacy_alter_table=OFF; PRAGMA foreign_keys=ON; BEGIN; {}; {}; COMMIT;",
        ddl.join(";"),
        changes.join(";")
    ));
    let inspect = "PRAGMA integrity_check; PRAGMA foreign_key_check; SELECT * FROM refs;
        SELECT * FROM \"sales items\" INDEXED BY search_items ORDER BY lower(items);
        SELECT name FROM sqlite_schema WHERE type='index' ORDER BY name;
        UPDATE \"sales items\" SET qty=4 WHERE id=2; SELECT * FROM history ORDER BY rowid;";
    assert_eq!(db.run(inspect), oracle.run(inspect));
}

#[test]
fn deferred_composite_cascades_and_audit_triggers_match_stock_sqlite() {
    let Some(db) = Fixture::new() else { return };
    let oracle = Fixture::new().unwrap();
    let seed = "PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;
        CREATE TABLE parent(k TEXT, n INTEGER, PRIMARY KEY(n,k)) WITHOUT ROWID;
        CREATE TABLE child(id INTEGER PRIMARY KEY, n INT,k TEXT, FOREIGN KEY(n,k) REFERENCES parent(n,k)
          ON UPDATE CASCADE ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED);
        CREATE TABLE detail(id INTEGER PRIMARY KEY, cid INT REFERENCES child ON DELETE SET NULL);
        CREATE TABLE audit(op TEXT, a TEXT, b TEXT);
        CREATE INDEX child_keys ON child(n,k DESC);
        CREATE TRIGGER audit_insert AFTER INSERT ON child BEGIN INSERT INTO audit(op,b) VALUES('i',NEW.k); END;
        CREATE TRIGGER audit_update AFTER UPDATE OF k ON child WHEN OLD.k<>NEW.k BEGIN INSERT INTO audit VALUES('u',OLD.k,NEW.k); END;
        CREATE TRIGGER audit_delete AFTER DELETE ON child BEGIN INSERT INTO audit(op,a) VALUES('d',OLD.k); END;";
    db.run(seed);
    oracle.run(seed);
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 4096];
    let mut failed = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 64).unwrap();
    assert_eq!(
        failed.execute(
            &sql("INSERT INTO child VALUES(1,4,'no')"),
            &[],
            &mut scratch
        ),
        Ok(1)
    );
    assert_eq!(failed.commit(), Err(Error::Constraint));
    assert!(wal.is_empty());
    let changes = [
        "INSERT INTO child VALUES(1,4,'old'),(2,NULL,'null')",
        "INSERT INTO parent VALUES('old',4)",
        "INSERT INTO detail VALUES(5,1)",
        "UPDATE parent SET n=8,k='new' WHERE n=4",
        "DELETE FROM parent WHERE n=8",
    ];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 64).unwrap();
    for statement in changes {
        tx.execute(&sql(statement), &[], &mut scratch).unwrap();
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    oracle.run(&format!(
        "PRAGMA foreign_keys=ON; BEGIN; {}; COMMIT;",
        changes.join(";")
    ));
    let inspect = "PRAGMA integrity_check; PRAGMA foreign_key_check; SELECT * FROM child; SELECT * FROM detail; SELECT * FROM audit ORDER BY rowid;";
    assert_eq!(db.run(inspect), oracle.run(inspect));
}

#[test]
fn composite_batches_resume_after_growth_deletion_and_tree_collapse() {
    let Some(db) = Fixture::new() else { return };
    let oracle = Fixture::new().unwrap();
    let seed = "PRAGMA page_size=512; PRAGMA auto_vacuum=FULL; PRAGMA journal_mode=WAL;
        CREATE TABLE t(n INT, bucket TEXT, tag TEXT, payload BLOB, PRIMARY KEY(bucket DESC,n)) WITHOUT ROWID;
        CREATE INDEX by_tag ON t(tag,n DESC);
        WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<197)
        INSERT INTO t SELECT i,printf('b%02d',i%7),'old',zeroblob(70+i%5) FROM seq;";
    db.run(seed);
    oracle.run(seed);
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 1024).unwrap();
    let mut scratch = [0; 768];
    for (text, count) in [
        (
            "UPDATE t SET tag='growth past the local index payload limit' WHERE n>=7",
            191,
        ),
        ("DELETE FROM t WHERE n>6 AND n<191", 184),
        ("UPDATE t SET bucket='a' WHERE n>=191", 7),
        ("UPDATE t SET tag='end' WHERE n>=192", 6),
        ("DELETE FROM t WHERE n<5", 4),
    ] {
        assert_eq!(
            tx.execute(&sql(text), &[], &mut scratch),
            Ok(count),
            "{text}"
        );
        oracle.run(text);
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    let inspect = "PRAGMA integrity_check; SELECT n,bucket,tag,hex(payload) FROM t INDEXED BY by_tag ORDER BY tag,n DESC;";
    assert_eq!(db.run(inspect), oracle.run(inspect));
}

#[test]
fn composite_storage_updates_expression_partial_and_unique_secondary_keys() {
    let Some(db) = Fixture::new() else { return };
    db.run("PRAGMA auto_vacuum=NONE; PRAGMA page_size=512; PRAGMA journal_mode=WAL;
        CREATE TABLE t(v TEXT, group_id INTEGER, k TEXT, PRIMARY KEY(k DESC, group_id), UNIQUE(v)) WITHOUT ROWID;
        CREATE INDEX lengths ON t(length(v),group_id) WHERE group_id>10;
        CREATE UNIQUE INDEX folded ON t(lower(v) DESC);
        WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<390)
        INSERT INTO t SELECT printf('s%04d',i), i, 'same' FROM seq;");
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 4096];
    for invalid in [
        "INSERT INTO t VALUES('other',1,'same')",
        "INSERT INTO t VALUES('S0013',4,'other')",
        "UPDATE t SET k=NULL WHERE group_id=9",
    ] {
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 512).unwrap();
        assert_eq!(
            tx.execute(&sql(invalid), &[], &mut scratch),
            Err(Error::Constraint),
            "{invalid}"
        );
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 512).unwrap();
    for statement in [
        "UPDATE t SET k='changed',group_id=998 WHERE group_id=1",
        "UPDATE t SET v='New' WHERE group_id=200",
        "DELETE FROM t WHERE group_id>220 AND group_id<400",
        "INSERT INTO t VALUES('abc',-1,'changed')",
    ] {
        tx.execute(&sql(statement), &[], &mut scratch).unwrap();
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    assert_eq!(db.run("PRAGMA integrity_check; SELECT count(*) FROM t; SELECT group_id FROM t INDEXED BY folded WHERE lower(v)='new'; SELECT k FROM t INDEXED BY lengths WHERE group_id>10 AND group_id=998;"), "ok\n221\n200\nchanged\n");
}

#[test]
fn autoincrement_and_strict_ddl_survive_vacuum_rename_and_stock_reopen() {
    let Some(db) = Fixture::new() else { return };
    let oracle = Fixture::new().unwrap();
    let seed = "PRAGMA page_size=512; PRAGMA auto_vacuum=FULL; PRAGMA journal_mode=WAL;
        CREATE TABLE seed(x); INSERT INTO seed VALUES(1);";
    db.run(seed);
    oracle.run(seed);
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 2048];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 48).unwrap();
    for text in [
        "CREATE TABLE Events(id INTEGER PRIMARY KEY AUTOINCREMENT, raw ANY DEFAULT '0007', tag TEXT UNIQUE, score REAL DEFAULT 1) STRICT",
        "CREATE TABLE other(id INTEGER, PRIMARY KEY(id AUTOINCREMENT))",
        "INSERT INTO other DEFAULT VALUES",
        "INSERT INTO events(id,tag) VALUES(-8,'a'),(25,'b')",
        "DELETE FROM events WHERE id=25",
        "INSERT INTO events DEFAULT VALUES",
        "UPDATE events SET id=100 WHERE id=26",
        "INSERT INTO events(id) VALUES(14)",
        "ALTER TABLE events ADD COLUMN extra ANY DEFAULT '005'",
        "ALTER TABLE events RENAME TO activity",
        "DROP TABLE other",
        "DROP TABLE seed",
        "INSERT INTO activity(raw,score) VALUES('0001','2.0'),(5,4)",
        "DELETE FROM activity WHERE id>=100",
        "INSERT INTO activity DEFAULT VALUES",
        "CREATE TABLE counters(k INT PRIMARY KEY, z TEXT) STRICT",
        "INSERT INTO counters VALUES('009',9)",
        "CREATE TABLE audit(v ANY, k INT, PRIMARY KEY(k)) WITHOUT ROWID, STRICT",
        "INSERT INTO audit VALUES('0005','42')",
    ] {
        if text.starts_with("INSERT") || text.starts_with("DELETE") || text.starts_with("UPDATE") {
            tx.execute(&sql(text), &[], &mut scratch)
                .unwrap_or_else(|e| panic!("{text}: {e:?}"));
        } else {
            tx.execute_ddl(text, &mut scratch)
                .unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
        oracle.run(text);
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    let inspect = "PRAGMA integrity_check; SELECT name,seq FROM sqlite_sequence ORDER BY name;
        SELECT id,quote(raw),quote(extra),typeof(score) FROM activity ORDER BY id;
        SELECT rowid,k,typeof(z) FROM counters; SELECT quote(v),k FROM audit;
        INSERT INTO activity DEFAULT VALUES; SELECT last_insert_rowid();";
    assert_eq!(db.run(inspect), oracle.run(inspect));
}

#[test]
fn autoincrement_exhaustion_and_strict_type_errors_never_publish() {
    let Some(db) = Fixture::new() else { return };
    db.run("PRAGMA journal_mode=WAL;
        CREATE TABLE events(id INTEGER PRIMARY KEY AUTOINCREMENT, data ANY, n INT, b BLOB, v TEXT, f REAL) STRICT;
        INSERT INTO events(id,n) VALUES(30,4),(45,5); DELETE FROM events WHERE id=45;
        CREATE TABLE other(id INTEGER PRIMARY KEY AUTOINCREMENT);
        INSERT INTO other VALUES(9223372036854775807); DELETE FROM other;
        CREATE TABLE keyed(id INT PRIMARY KEY, z ANY) STRICT;");
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 2048];
    for (bad, error) in [
        ("INSERT INTO other DEFAULT VALUES", Error::Limit),
        ("INSERT INTO events(n) VALUES('1.2')", Error::Constraint),
        ("UPDATE events SET n='oops' WHERE id=30", Error::Constraint),
        ("UPDATE events SET f=x'55' WHERE id=30", Error::Constraint),
        ("INSERT INTO events(b) VALUES('text')", Error::Constraint),
        ("INSERT INTO events(v) VALUES(x'44')", Error::Constraint),
        ("INSERT INTO keyed DEFAULT VALUES", Error::Constraint),
    ] {
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
        tx.execute(&sql("INSERT INTO events DEFAULT VALUES"), &[], &mut scratch)
            .unwrap();
        assert_eq!(
            tx.execute(&sql(bad), &[], &mut scratch),
            Err(error),
            "{bad}"
        );
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
    for bad in [
        "CREATE TABLE bad(id INT PRIMARY KEY AUTOINCREMENT)",
        "CREATE TABLE bad(id INTEGER PRIMARY KEY AUTOINCREMENT) WITHOUT ROWID",
        "CREATE TABLE bad(id INTEGER PRIMARY KEY DESC AUTOINCREMENT)",
        "CREATE TABLE bad(id INTEGER PRIMARY KEY, n DECIMAL) STRICT",
        "ALTER TABLE events ADD COLUMN price NUMERIC",
    ] {
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
        assert!(tx.execute_ddl(bad, &mut scratch).is_err(), "{bad}");
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
    tx.execute(
        &sql("INSERT INTO events(data,n) VALUES('0001','5.0')"),
        &[],
        &mut scratch,
    )
    .unwrap();
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    assert_eq!(db.run("PRAGMA integrity_check; SELECT id,quote(data),typeof(n) FROM events WHERE id>30; SELECT seq FROM sqlite_sequence WHERE name='events'"), "ok\n46|'0001'|integer\n46\n");
}

#[test]
fn conflict_targets_and_replace_follow_stock_unique_indexes_and_sequences() {
    let Some(db) = Fixture::new() else { return };
    let oracle = Fixture::new().unwrap();
    let seed = "PRAGMA page_size=512; PRAGMA auto_vacuum=FULL; PRAGMA journal_mode=WAL;
        CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT, tag TEXT UNIQUE, n INT NOT NULL DEFAULT 17 CHECK(n>0), code TEXT) STRICT;
        CREATE UNIQUE INDEX code_idx ON records(lower(code) DESC) WHERE n>1;
        WITH RECURSIVE s(i) AS(VALUES(1) UNION ALL SELECT i+1 FROM s WHERE i<600)
        INSERT INTO records SELECT i,'t'||i,i,'A'||i FROM s;
        CREATE TABLE c(raw TEXT, a INT, b TEXT, PRIMARY KEY(b DESC,a), UNIQUE(a,raw)) WITHOUT ROWID;
        INSERT INTO c VALUES('hello',1,'old'),('world',2,'end');
        CREATE TABLE history(id INTEGER PRIMARY KEY AUTOINCREMENT, tag TEXT);
        CREATE TRIGGER log_change AFTER UPDATE OF raw ON c BEGIN INSERT INTO history(tag) VALUES(OLD.raw); END;";
    db.run(seed);
    oracle.run(seed);
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 2048];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 512).unwrap();
    for text in [
        "INSERT OR IGNORE INTO records(tag,n,code) VALUES('t29',2,'B'),('ok',1,'A100'),('check',0,'C'),('null',NULL,NULL),('lower',2,'a301')",
        "INSERT INTO records(tag,n) VALUES('t400',999),('extra',8) ON CONFLICT(tag) DO UPDATE SET n=excluded.n,code='update'",
        "INSERT INTO records(id,n) VALUES(53,44) ON CONFLICT(id) DO NOTHING",
        "INSERT INTO records(tag,n,code) VALUES('t9',101,'a18'),('t19',3,'A19'),('fresh',22,'a12'),('nochange',1,'a12') ON CONFLICT(tag) DO UPDATE SET n=excluded.n WHERE excluded.n>records.n AND code IS NOT NULL ON CONFLICT(lower(code)) WHERE n>1 DO UPDATE SET tag=excluded.tag ON CONFLICT DO NOTHING",
        "INSERT INTO records(tag,n,code) VALUES('t20',30,'a24'),('other',8,'a25') ON CONFLICT(lower(code) DESC) WHERE n>1 DO NOTHING ON CONFLICT(tag) DO UPDATE SET n=excluded.n",
        "INSERT INTO records(tag,n) VALUES('t30',30) ON CONFLICT(tag) DO UPDATE SET n=20 WHERE excluded.code<>records.code ON CONFLICT DO UPDATE SET code='unreachable'",
        "INSERT INTO records(tag,n) VALUES(NULL,2),(NULL,2) ON CONFLICT DO NOTHING",
        "REPLACE INTO records(id,tag,code,n) VALUES(4,'t5','a6',NULL)",
        "INSERT OR REPLACE INTO records(tag,code,n) VALUES('t7','A7',7)",
        "INSERT INTO c VALUES('hello',1,'new') ON CONFLICT(raw,a) DO UPDATE SET a=c.a,b=excluded.b,raw='replaced'",
        "INSERT INTO c VALUES('duplicate',1,'new') ON CONFLICT(a,b) DO NOTHING",
        "INSERT INTO c VALUES('last',2,'end') ON CONFLICT DO UPDATE SET raw=excluded.raw",
        "INSERT OR IGNORE INTO c VALUES('last',2,'never'),(NULL,2,'added')",
    ] {
        let count = tx
            .execute(&sql(text), &[], &mut scratch)
            .unwrap_or_else(|e| panic!("{text}: {e:?}"));
        assert_eq!(
            count.to_string(),
            oracle.run(&format!("{text}; SELECT changes();")).trim(),
            "{text}"
        );
    }
    let bound = sql("INSERT INTO records(tag,n) VALUES(?1,5) ON CONFLICT(tag) DO UPDATE SET n=?2");
    tx.execute(
        &bound,
        &[Value::Text("t8".into()), Value::Integer(32)],
        &mut scratch,
    )
    .unwrap();
    oracle.run("INSERT INTO records(tag,n) VALUES('t8',5) ON CONFLICT(tag) DO UPDATE SET n=32");
    tx.execute_ddl("DROP TRIGGER log_change", &mut scratch)
        .unwrap();
    oracle.run("DROP TRIGGER log_change");
    let replace = "INSERT OR REPLACE INTO c VALUES('replaced',1,'again')";
    tx.execute(&sql(replace), &[], &mut scratch).unwrap();
    oracle.run(replace);
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    let inspect = "PRAGMA integrity_check; SELECT * FROM sqlite_sequence ORDER BY name;
        SELECT * FROM records ORDER BY id; SELECT * FROM c ORDER BY b,a; SELECT * FROM history ORDER BY id";
    assert_eq!(db.run(inspect), oracle.run(inspect));
}

#[test]
fn ignore_preserves_strict_foreign_key_and_unrelated_unique_errors() {
    let Some(db) = Fixture::new() else { return };
    db.run(
        "PRAGMA journal_mode=WAL; CREATE TABLE p(id INTEGER PRIMARY KEY);
        CREATE TABLE t(k INTEGER PRIMARY KEY, v TEXT UNIQUE, ref INT REFERENCES p(id)) STRICT;
        INSERT INTO t VALUES(1,'a',NULL),(2,'b',NULL);",
    );
    let mut main = db.main();
    let mut wal = Vec::new();
    for (statement, error) in [
        (
            "INSERT OR IGNORE INTO t VALUES(5,'c','x')",
            Error::Constraint,
        ),
        (
            "INSERT OR IGNORE INTO t VALUES(5,'c',42)",
            Error::Constraint,
        ),
        ("UPDATE OR IGNORE t SET ref='bad'", Error::Constraint),
        ("UPDATE OR IGNORE t SET ref=42", Error::Constraint),
        ("UPDATE OR ABORT t SET v='a' WHERE k=2", Error::Constraint),
        (
            "INSERT INTO t VALUES(3,'b',NULL) ON CONFLICT(k) DO NOTHING",
            Error::Constraint,
        ),
        (
            "INSERT INTO t VALUES(2,'b',NULL) ON CONFLICT(k) DO UPDATE SET v='a'",
            Error::Constraint,
        ),
        (
            "INSERT INTO t VALUES(3,'c',NULL) ON CONFLICT(v) DO NOTHING ON CONFLICT(lower(v)) WHERE ref>0 DO NOTHING",
            Error::InvalidSchema,
        ),
        (
            "INSERT INTO t VALUES(3,'c',NULL) ON CONFLICT(v) DO UPDATE SET v='x' WHERE excluded.unknown IS NULL",
            Error::NoSuchColumn,
        ),
        (
            "INSERT INTO t VALUES(3,'c',NULL) ON CONFLICT(ref) DO NOTHING",
            Error::InvalidSchema,
        ),
        (
            "INSERT INTO t VALUES(3,'c',NULL) ON CONFLICT(v) DO UPDATE SET v=excluded.missing",
            Error::NoSuchColumn,
        ),
    ] {
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 32).unwrap();
        assert_eq!(
            tx.execute(&sql(statement), &[], &mut [0; 2048]),
            Err(error),
            "{statement}"
        );
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
}

#[test]
fn generated_values_survive_ddl_upsert_trigger_and_stock_reopen() {
    let Some(db) = Fixture::new() else { return };
    let oracle = Fixture::new().unwrap();
    let seed = "PRAGMA page_size=512; PRAGMA auto_vacuum=FULL; PRAGMA journal_mode=WAL;
        CREATE TABLE c(n INT AS(length(raw)), raw TEXT, a INT, tag TEXT AS(upper(raw)) STORED, b TEXT,
            PRIMARY KEY(b DESC,a)) WITHOUT ROWID;
        INSERT INTO c VALUES('abc',1,'first');";
    db.run(seed);
    oracle.run(seed);
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 4096];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 128).unwrap();
    for text in [
        "CREATE TABLE t(n INT AS(length(fold)), raw TEXT, id INTEGER PRIMARY KEY AUTOINCREMENT, fold TEXT GENERATED ALWAYS AS(lower(raw)) STORED UNIQUE, extra TEXT) STRICT",
        "CREATE TABLE history(id INTEGER PRIMARY KEY, k INT, tag TEXT, width INT)",
        "CREATE TRIGGER audit AFTER UPDATE ON t BEGIN INSERT INTO history(k,tag,width) VALUES(NEW.id,NEW.fold,NEW.n); END",
        "INSERT INTO t VALUES('AbC',NULL,'one'),('SECOND',NULL,'two')",
        "CREATE INDEX small ON t(n DESC) WHERE n>2",
        "INSERT INTO t(raw) VALUES('abc') ON CONFLICT(fold) DO UPDATE SET raw='changed'",
        "ALTER TABLE t RENAME COLUMN raw TO label",
        "ALTER TABLE t ADD COLUMN caps TEXT AS(upper(label)) VIRTUAL",
        "ALTER TABLE t DROP COLUMN extra",
        "UPDATE t SET label='new' WHERE id=2",
        "CREATE INDEX ci ON c(n,tag)",
        "UPDATE c SET raw='edited' WHERE b='first' AND a=1",
        "INSERT INTO c VALUES('ok',2,'second')",
        "ALTER TABLE c ADD COLUMN v TEXT AS(lower(raw))",
        "ALTER TABLE c DROP COLUMN v",
    ] {
        if text.starts_with("CREATE") || text.starts_with("ALTER") {
            tx.execute_ddl(text, &mut scratch)
                .unwrap_or_else(|e| panic!("{text} {e:?}"));
        } else {
            tx.execute(&sql(text), &[], &mut scratch)
                .unwrap_or_else(|e| panic!("{text} {e:?}"));
        }
        oracle.run(&format!("PRAGMA legacy_alter_table=OFF; {text}"));
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    let inspect = "PRAGMA integrity_check; SELECT * FROM t ORDER BY id; SELECT * FROM history ORDER BY id; SELECT * FROM c ORDER BY b; SELECT * FROM sqlite_sequence;";
    let expected = oracle.run(inspect);
    assert!(expected.starts_with("ok\n"));
    assert_eq!(db.run(inspect), expected);
    let mut main = db.main();
    for text in [
        "INSERT INTO t(fold) VALUES('bad')",
        "UPDATE t SET n=8",
        "INSERT INTO t(raw) VALUES('a') ON CONFLICT(id) DO UPDATE SET caps='BAD'",
        "ALTER TABLE t DROP COLUMN label",
        "CREATE TABLE bad(x, y AS(z), z AS(y))",
        "CREATE TABLE bad(x INT, y INT AS(x) PRIMARY KEY)",
    ] {
        let mut wal = Vec::new();
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 32).unwrap();
        let failed = if text.starts_with("ALTER") || text.starts_with("CREATE") {
            tx.execute_ddl(text, &mut scratch).is_err()
        } else {
            tx.execute(&sql(text), &[], &mut scratch).is_err()
        };
        assert!(failed, "{text}");
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
}

#[test]
fn update_expressions_match_stock_sqlite_and_keep_failed_batches_unpublished() {
    let Some(db) = Fixture::new() else { return };
    let oracle = Fixture::new().unwrap();
    let seed = "PRAGMA page_size=512; PRAGMA journal_mode=WAL;
        CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER NOT NULL CHECK(a>=0), b BLOB, raw BLOB,
            g AS(a*2) STORED);
        CREATE INDEX t_g ON t(g);
        CREATE TABLE audit(id INTEGER, a_old INTEGER, a_new INTEGER, b_new BLOB);
        CREATE TRIGGER tr AFTER UPDATE OF a ON t BEGIN
            INSERT INTO audit VALUES(old.id,old.a,new.a,new.b);
        END;
        INSERT INTO t(id,a,b,raw) VALUES(1,10,4.0,' 2e1suffix'),(2,20,0,x'372e'),(3,30,2,NULL);
        CREATE TABLE queue(id INTEGER PRIMARY KEY, n INTEGER);
        WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM seq WHERE x<130)
            INSERT INTO queue SELECT x,x*2 FROM seq;
        CREATE TABLE composite(a INT, b TEXT, n BLOB, PRIMARY KEY(a,b)) WITHOUT ROWID;
        INSERT INTO composite VALUES(1,'x',10),(2,'x',20);";
    db.run(seed);
    oracle.run(seed);
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 8192];

    let mut failed = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 128).unwrap();
    failed
        .execute(&sql("UPDATE queue SET n=n+2"), &[], &mut scratch)
        .unwrap();
    assert_eq!(
        failed.execute(&sql("UPDATE t SET a=1/(3-id)"), &[], &mut scratch),
        Err(Error::Constraint),
    );
    assert_eq!(failed.commit(), Err(Error::Poisoned));
    assert!(wal.is_empty());

    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 128).unwrap();
    assert_eq!(
        tx.execute(
            &sql("UPDATE t SET a=(a+?2)/?1,b=a/b,raw=-(raw*2)"),
            &[Value::Integer(2), Value::Integer(4)],
            &mut scratch,
        ),
        Ok(3),
    );
    oracle.run("UPDATE t SET a=(a+4)/2,b=a/b,raw=-(raw*2)");
    for (text, count) in [
        ("UPDATE OR IGNORE t SET a=20/(id-1),b=+raw", 2),
        ("UPDATE queue SET id=_rowid_+1000,n=queue.n+id", 130),
        ("UPDATE composite SET a=a+10,n=n/a", 2),
    ] {
        assert_eq!(
            tx.execute(&sql(text), &[], &mut scratch),
            Ok(count),
            "{text}"
        );
        assert_eq!(
            oracle.run(&format!("{text}; SELECT changes();")),
            format!("{count}\n")
        );
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    let inspect = "PRAGMA integrity_check;
        SELECT id,a,b,typeof(b),raw,typeof(raw),g FROM t ORDER BY id;
        SELECT id,a_old,a_new,b_new,typeof(b_new) FROM audit ORDER BY rowid;
        SELECT id,n FROM queue ORDER BY id; SELECT a,b,n FROM composite ORDER BY a;";
    let expected = oracle.run(inspect);
    assert!(expected.starts_with("ok\n"));
    assert_eq!(db.run(inspect), expected);
}

#[test]
fn generated_arithmetic_matches_stock_sqlite_through_schema_changes() {
    let Some(db) = Fixture::new() else { return };
    let oracle = Fixture::new().unwrap();
    let seed = "PRAGMA page_size=512; PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL;
        CREATE TABLE imported(a INT PRIMARY KEY, b REAL, v AS(b/a-1)) WITHOUT ROWID;
        INSERT INTO imported VALUES(2,7);";
    db.run(seed);
    oracle.run(seed);
    let mut main = db.main();
    let mut wal = Vec::new();
    let mut scratch = [0; 8192];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 128).unwrap();
    for text in [
        "CREATE TABLE t(total AS((net+fee)*2) STORED, id INTEGER PRIMARY KEY,
            net AS(price*units-2), price BLOB, units BLOB, fee BLOB,
            share AS(net/units/2), scaled AS(price/1e+0 + -2.0),
            min_overflow AS(-9223372036854775808/-1), null_sum AS(price+NULL), marker TEXT)",
        "INSERT INTO t(id,price,units,fee) VALUES (1,17,3,4), (2,' 2e1suffix',4.0,'no digits'),
            (3,x'372eff',2,NULL), (4,9223372036854775807,2,-3),
            (5,-9223372036854775808,-1,10), (6,5,0,1), (7,NULL,5,1),
            (8,1e999,1,-1e999), (9,x'3100',2,1), (10,10,3,1)",
        "CREATE INDEX totals ON t(total, net, share)",
        "ALTER TABLE t ADD COLUMN adjusted AS(price+price-net/units+.5)",
        "ALTER TABLE t RENAME COLUMN price TO \"new\"\"price\"",
        "ALTER TABLE t RENAME COLUMN net TO \"net value\"",
        "ALTER TABLE t DROP COLUMN marker",
        "ALTER TABLE t RENAME TO amounts",
        "UPDATE amounts SET \"new\"\"price\"='2.0 suffix',units=3 WHERE id=1",
        "UPDATE imported SET b=8 WHERE a=2",
    ] {
        if text.starts_with("CREATE") || text.starts_with("ALTER") {
            tx.execute_ddl(text, &mut scratch)
                .unwrap_or_else(|e| panic!("{text} {e:?}"));
        } else {
            tx.execute(&sql(text), &[], &mut scratch)
                .unwrap_or_else(|e| panic!("{text} {e:?}"));
        }
        oracle.run(text);
    }
    let mut reader = tx.reader([0; 512]).unwrap();
    let mut rows = Vec::new();
    sql("SELECT total,\"net value\",share,adjusted FROM amounts WHERE id=10")
        .query_sqlite(&mut reader, &[], &mut scratch, |row| {
            rows.push(row.to_vec());
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(
        rows,
        [vec![
            Value::Integer(58),
            Value::Integer(28),
            Value::Integer(4),
            Value::Real(11.5),
        ]]
    );
    drop(reader);
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    // Older SQLite stores the numeric prefix of the NUL-terminated BLOB as INTEGER.
    let inspect = "PRAGMA integrity_check;
        SELECT id, quote(\"new\"\"price\"), compared_total, \"net value\", share, scaled, min_overflow,
            null_sum, adjusted, typeof(compared_total), typeof(\"net value\"), typeof(share), typeof(adjusted)
        FROM (SELECT amounts.*, CASE WHEN id=9 THEN CAST(total AS REAL) ELSE total END AS compared_total
              FROM amounts) ORDER BY id; SELECT * FROM imported;";
    let expected = oracle.run(inspect);
    assert!(expected.starts_with("ok\n"));
    assert_eq!(db.run(inspect), expected);
    assert_eq!(
        db.run("SELECT total, typeof(total) FROM amounts WHERE id=9;"),
        "2.0|real\n"
    );

    let mut main = db.main();
    let too_wide = format!("CREATE TABLE bad(a,b AS({}a))", "a+".repeat(32));
    let too_deep = format!(
        "CREATE TABLE bad(a,b AS({}a{}))",
        "(".repeat(64),
        ")".repeat(64)
    );
    for (text, error) in [
        (
            "CREATE TABLE bad(a,b AS(a+c),c AS(a+b))",
            Error::InvalidSchema,
        ),
        ("CREATE TABLE bad(a,b AS(a+b))", Error::InvalidSchema),
        ("CREATE TABLE bad(a,b AS(a+missing))", Error::NoSuchColumn),
        ("CREATE TABLE bad(a,b AS(a+rowid))", Error::InvalidSchema),
        ("CREATE TABLE bad(a AS(1),b AS(a+2))", Error::InvalidSchema),
        (
            "ALTER TABLE amounts ADD COLUMN bad AS(id+1) STORED",
            Error::Unsupported,
        ),
        ("ALTER TABLE amounts DROP COLUMN units", Error::Unsupported),
        (&too_wide, Error::Limit),
        (&too_deep, Error::Limit),
    ] {
        let mut wal = Vec::new();
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 32).unwrap();
        assert_eq!(tx.execute_ddl(text, &mut scratch), Err(error), "{text}");
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
}

#[test]
fn unsupported_schema_never_publishes_changes() {
    let Some(db) = Fixture::new() else { return };
    for ddl in [
        "CREATE INDEX bad ON t(substr(v,1,2))",
        "CREATE INDEX bad ON t(v) WHERE v IS NOT NULL OR id>0",
        "CREATE TRIGGER bad AFTER DELETE ON t BEGIN INSERT INTO t SELECT 1,'a'; END",
        "CREATE TRIGGER before_change BEFORE UPDATE ON t BEGIN SELECT RAISE(IGNORE); END",
        "CREATE TABLE child(ref TEXT REFERENCES t(v))",
    ] {
        db.run(&format!("PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL; CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT); INSERT INTO t VALUES(1,'a'); {ddl};"));
        let mut main = db.main();
        let mut wal = Vec::new();
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
        assert_eq!(
            tx.execute(&sql("DELETE FROM t"), &[], &mut [0; 4096]),
            Err(Error::Unsupported),
            "{ddl}"
        );
        drop(tx);
        assert!(wal.is_empty());
        fs::remove_file(db.0.join("main.db")).unwrap();
    }
}
