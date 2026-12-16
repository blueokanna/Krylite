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
fn unsupported_schema_never_publishes_changes() {
    let Some(db) = Fixture::new() else { return };
    for ddl in [
        "CREATE INDEX bad ON t(substr(v,1,2))",
        "CREATE INDEX bad ON t(v) WHERE v IS NOT NULL OR id>0",
        "CREATE TRIGGER bad AFTER DELETE ON t BEGIN INSERT INTO t VALUES(1,'a'); END",
        "CREATE TRIGGER before_change BEFORE UPDATE ON t BEGIN SELECT RAISE(ABORT,'no'); END",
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
