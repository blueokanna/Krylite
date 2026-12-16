use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use krylite::sqlite::{
    ReadAt, SqliteImageWriter, SqliteReader, SqliteValue, TextEncoding, WriteImage, export_sqlite,
    import_sqlite_table, import_sqlite_tables,
};
use krylite::{
    Affinity, Column, Config, Database, Error, MemoryStorage, Schema, Statement, StorageError,
    Value,
};

fn fixture() -> Database<MemoryStorage> {
    let mut database = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = database.begin();
    let schema = Schema::new(
        vec![
            Column::new("note", Affinity::Text),
            Column::new("id", Affinity::Integer),
            Column::new("data", Affinity::Blob),
            Column::new("reading", Affinity::Real),
        ],
        1,
    )
    .unwrap();
    tx.create_table("readings", schema.clone()).unwrap();
    for index in 0..57 {
        tx.create_table(
            &format!("table_{}_{}", index, "q".repeat(index)),
            schema.clone(),
        )
        .unwrap();
    }
    database.commit(tx).unwrap();
    let mut tx = database.begin();
    for key in (i64::MIN..=i64::MIN + 700)
        .chain(-3..=1400)
        .chain([i64::MAX])
    {
        let width = if key % 119 == 0 { 4701 } else { 23 };
        tx.insert(
            "readings",
            vec![
                Value::Text("测量🧪".into()),
                Value::Integer(key),
                Value::Blob(vec![0x86; width]),
                Value::Real(1.5),
            ],
        )
        .unwrap();
    }
    database.commit(tx).unwrap();
    database
}

#[test]
fn imports_a_table_atomically_and_recovers_it_from_native_wal() {
    let source = fixture().snapshot();
    let mut image = Vec::new();
    export_sqlite(&source, &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 1024]).unwrap();
    let config = Config::default();
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    assert!(matches!(
        import_sqlite_table(&mut reader, "readings", &mut db, "imported", &mut [0; 1024]),
        Err(Error::BufferTooSmall { .. })
    ));
    assert_eq!(db.snapshot().sequence(), 0);
    assert_eq!(db.snapshot().count("imported"), Err(Error::NoSuchTable));
    let mut limited = Database::open(
        MemoryStorage::default(),
        Config {
            max_transaction_bytes: 80,
            ..config
        },
    )
    .unwrap();
    assert_eq!(
        import_sqlite_table(
            &mut reader,
            "readings",
            &mut limited,
            "imported",
            &mut [0; 1024]
        ),
        Err(Error::Limit)
    );
    assert_eq!(
        limited.snapshot().count("imported"),
        Err(Error::NoSuchTable)
    );
    let mut scratch = [0; 5000];
    import_sqlite_table(&mut reader, "READINGS", &mut db, "imported", &mut scratch).unwrap();
    let loaded = db.snapshot();
    assert_eq!(
        import_sqlite_table(&mut reader, "readings", &mut db, "imported", &mut scratch),
        Err(Error::AlreadyExists)
    );
    assert_eq!(db.snapshot().sequence(), loaded.sequence());
    let mut count = 0;
    let _ = source
        .scan("readings", i64::MIN..=i64::MAX, false, |key, row| {
            assert_eq!(loaded.get("imported", key), Ok(Some(row)));
            count += 1;
            ControlFlow::<()>::Continue(())
        })
        .unwrap();
    assert_eq!(loaded.count("imported"), Ok(count));
    let mut db = Database::open(db.into_storage(), config).unwrap();
    assert_eq!(db.snapshot().integrity_root(), loaded.integrity_root());
    let mut tx = db.begin();
    assert!(tx.delete("imported", 0).unwrap());
    db.commit(tx).unwrap();
    assert_eq!(db.snapshot().count("imported"), Ok(count - 1));
}

#[test]
fn imports_multiple_tables_under_one_budget_and_commit() {
    let mut source = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = source.begin();
    for sql in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, value TEXT)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, value TEXT)",
        "INSERT INTO a VALUES (1, 'first')",
        "INSERT INTO b VALUES (2, 'second')",
    ] {
        Statement::prepare(sql)
            .unwrap()
            .execute(&mut tx, &[])
            .unwrap();
    }
    source.commit(tx).unwrap();
    let mut image = Vec::new();
    export_sqlite(&source.snapshot(), &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 1024]).unwrap();
    let mut record = [0; 512];
    let tables = [("a", "first"), ("b", "second")];
    let limited_config = Config {
        max_transaction_bytes: 120,
        ..Config::default()
    };
    let mut limited = Database::open(MemoryStorage::default(), limited_config).unwrap();
    assert_eq!(
        import_sqlite_tables(&mut reader, &tables, &mut limited, &mut record),
        Err(Error::Limit)
    );
    assert_eq!(limited.snapshot().sequence(), 0);
    for (source, destination) in tables {
        assert_eq!(
            limited.snapshot().count(destination),
            Err(Error::NoSuchTable)
        );
        import_sqlite_table(&mut reader, source, &mut limited, destination, &mut record).unwrap();
    }

    let config = Config::default();
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    for (invalid, expected) in [
        ([("a", "first"), ("b", "FIRST")], Error::AlreadyExists),
        ([("a", "first"), ("missing", "second")], Error::NoSuchTable),
    ] {
        assert_eq!(
            import_sqlite_tables(&mut reader, &invalid, &mut db, &mut record),
            Err(expected)
        );
        assert_eq!(db.snapshot().sequence(), 0);
        assert_eq!(db.snapshot().count("first"), Err(Error::NoSuchTable));
    }
    assert_eq!(
        import_sqlite_tables(&mut reader, &tables, &mut db, &mut record)
            .unwrap()
            .sequence,
        1
    );
    let expected = db.snapshot().integrity_root();
    let reopened = Database::open(db.into_storage(), config)
        .unwrap()
        .snapshot();
    assert_eq!(reopened.integrity_root(), expected);
    assert_eq!(
        reopened.get("first", 1).unwrap(),
        Some([Value::Integer(1), Value::Text("first".into())].as_slice())
    );
    assert_eq!(
        reopened.get("second", 2).unwrap(),
        Some([Value::Integer(2), Value::Text("second".into())].as_slice())
    );
}

#[test]
fn cached_sqlite_pages_still_validate_the_parent_key_range() {
    let db = fixture();
    let mut image = Vec::new();
    export_sqlite(&db.snapshot(), &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 1024]).unwrap();
    let root = reader
        .find_table("readings", &mut [0; 512])
        .unwrap()
        .unwrap()
        .root_page;
    let root_offset = (root as usize - 1) * 512;
    assert_eq!(image[root_offset], 5);
    let right_child =
        u32::from_be_bytes(image[root_offset + 8..root_offset + 12].try_into().unwrap());
    let first_cell = usize::from(u16::from_be_bytes(
        image[root_offset + 12..root_offset + 14]
            .try_into()
            .unwrap(),
    ));
    image[root_offset + first_cell..root_offset + first_cell + 4]
        .copy_from_slice(&right_child.to_be_bytes());

    let mut reader = SqliteReader::open(image.as_slice(), [0; 512 * 17]).unwrap();
    let visited = reader
        .scan_rowids(right_child, i64::MIN..=i64::MAX, false, |key| {
            Ok(ControlFlow::Break(key))
        })
        .unwrap();
    assert!(visited.is_break());
    assert_eq!(
        reader.scan_rowids(root, i64::MIN..=i64::MIN, false, |_| Ok(
            ControlFlow::<()>::Continue(())
        )),
        Err(Error::Corrupt)
    );
}

#[test]
fn sqlite_images_round_trip_signed_keys_overflow_and_paging() {
    let db = fixture();
    for page_size in [512, 1024, 4096, 65_536] {
        let mut image = Vec::new();
        export_sqlite(&db.snapshot(), &mut image, page_size).unwrap();
        let mut reader = SqliteReader::open(image.as_slice(), vec![0; page_size]).unwrap();
        let mut scratch = [0; 5000];
        let table = reader
            .find_table("READINGS", &mut scratch)
            .unwrap()
            .unwrap();
        assert_eq!(reader.page_size(), page_size);
        for key in [i64::MIN, -2, 0, 119, 1400, i64::MAX] {
            let record = reader
                .get(table.root_page, key, &mut scratch)
                .unwrap()
                .unwrap();
            let values: Vec<_> = record.values().collect::<krylite::Result<_>>().unwrap();
            assert_eq!(
                values[0],
                SqliteValue::Text("测量🧪".as_bytes(), TextEncoding::Utf8)
            );
            assert_eq!(values[1], SqliteValue::Null);
            assert_eq!(
                values[2],
                SqliteValue::Blob(&vec![0x86; if key % 119 == 0 { 4701 } else { 23 }])
            );
        }
        assert!(
            reader
                .get(table.root_page, 1401, &mut scratch)
                .unwrap()
                .is_none()
        );
        assert!(
            matches!(reader.get(table.root_page, 0, &mut [0; 64]), Err(Error::BufferTooSmall { required }) if required > 4701)
        );
        let query = Statement::prepare("SELECT rowid, note, reading FROM readings WHERE id > ?1 AND id < 125 ORDER BY id DESC LIMIT 2 OFFSET 1").unwrap();
        let bindings = [Value::Real(117.75)];
        let mut rows = Vec::new();
        let columns = query
            .query_sqlite(&mut reader, &bindings, &mut scratch, |row| {
                rows.push(row.to_vec());
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(columns, ["id", "note", "reading"]);
        assert_eq!(
            rows.iter().map(|row| row[0].clone()).collect::<Vec<_>>(),
            [Value::Integer(123), Value::Integer(122)]
        );
        assert_eq!(
            query.query(&db.snapshot(), &bindings).unwrap(),
            krylite::Output::Rows { columns, rows }
        );
        let full = reader
            .scan(
                table.root_page,
                i64::MIN..=i64::MAX,
                false,
                &mut scratch,
                |key, row| {
                    let origin = db.snapshot();
                    let original = origin.get("readings", key)?.ok_or(Error::Corrupt)?;
                    for (index, value) in row.values().enumerate() {
                        if index != 1 {
                            assert_eq!(value?.to_owned()?, original[index]);
                        }
                    }
                    Ok(ControlFlow::<()>::Continue(()))
                },
            )
            .unwrap();
        assert_eq!(full, ControlFlow::Continue(()));
    }
}

#[test]
fn oversized_schema_cell_and_empty_image() {
    let mut database = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut image = Vec::new();
    export_sqlite(&database.snapshot(), &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    assert_eq!(reader.find_table("missing", &mut [0; 32]).unwrap(), None);

    let mut tx = database.begin();
    let name = "t".repeat(210);
    tx.create_table(
        &name,
        Schema::new(vec![Column::new("id", Affinity::Integer)], 0).unwrap(),
    )
    .unwrap();
    database.commit(tx).unwrap();
    export_sqlite(&database.snapshot(), &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    let table = reader.find_table(&name, &mut [0; 1024]).unwrap().unwrap();
    assert!(
        reader
            .get(table.root_page, 1, &mut [0; 32])
            .unwrap()
            .is_none()
    );
}

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base =
            std::env::var_os("KRYLITE_TEST_TMP").map_or_else(std::env::temp_dir, PathBuf::from);
        for _ in 0..100 {
            let dir = base.join(format!(
                "krylite-sqlite-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{error}"),
            }
        }
        panic!("cannot reserve a fixture directory");
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sqlite(sqlite: &std::ffi::OsStr, image: &Path, sql: &str) -> String {
    let output = Command::new(sqlite)
        .arg("-batch")
        .arg(image)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .replace("\r\n", "\n")
}

#[cfg(feature = "sqlite-file")]
mod writable {
    use super::{FixtureDir, sqlite};
    use driver::{Connection, ErrorCode, TransactionBehavior, config::DbConfig, ffi};
    use krylite::sqlite::{CheckpointMode, FileConfig, FileDatabase, FileError, driver};

    #[test]
    fn opens_a_stock_file_and_preserves_schema_and_transaction_semantics() {
        let dir = FixtureDir::new();
        let path = dir.0.join("stock.db");
        let stock = Connection::open(&path).unwrap();
        stock.execute_batch(
            "PRAGMA user_version=7;
             CREATE TABLE account(code TEXT PRIMARY KEY, name TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE entry(id INTEGER PRIMARY KEY, account TEXT NOT NULL REFERENCES account(code),
                                token TEXT NOT NULL UNIQUE, amount INTEGER NOT NULL CHECK(amount > 0)) STRICT;
             CREATE INDEX entry_account ON entry(account, amount) WHERE amount > 0;
             CREATE TABLE audit(entry_id INTEGER NOT NULL);
             CREATE TRIGGER record_update AFTER UPDATE ON entry BEGIN
                 INSERT INTO audit VALUES(new.id);
             END;
             CREATE VIEW booked AS SELECT e.id, a.name, e.amount FROM entry e JOIN account a ON a.code=e.account;
             INSERT INTO account VALUES ('a', 'Old'), ('b', 'New');
             INSERT INTO entry VALUES (1, 'a', 'token', 1);",
        ).unwrap();
        drop(stock);

        let mut db = FileDatabase::open(&path, FileConfig::default()).unwrap();
        let conn = db.connection_mut();
        assert!(conn.db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE).unwrap());
        assert!(
            !conn
                .db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA)
                .unwrap()
        );
        for (pragma, expected) in [
            ("synchronous", 2),
            ("foreign_keys", 1),
            ("cache_size", -8192),
            ("mmap_size", 0),
            ("temp_store", 1),
        ] {
            assert_eq!(
                conn.pragma_query_value(None, pragma, |row| row.get::<_, i64>(0))
                    .unwrap(),
                expected
            );
        }

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(
            tx.execute("UPDATE entry SET account='b', amount=5 WHERE id=1", [])
                .unwrap(),
            1
        );
        for (sql, code) in [
            (
                "INSERT INTO entry VALUES (2, 'missing', 'other', 1)",
                ffi::SQLITE_CONSTRAINT_FOREIGNKEY,
            ),
            (
                "INSERT INTO entry VALUES (2, 'a', 'token', 1)",
                ffi::SQLITE_CONSTRAINT_UNIQUE,
            ),
            (
                "INSERT INTO entry VALUES (2, 'a', NULL, 1)",
                ffi::SQLITE_CONSTRAINT_NOTNULL,
            ),
            (
                "INSERT INTO entry VALUES (2, 'a', 'other', 0)",
                ffi::SQLITE_CONSTRAINT_CHECK,
            ),
        ] {
            assert!(
                matches!(tx.execute(sql, []), Err(driver::Error::SqliteFailure(error, _))
                if error.code == ErrorCode::ConstraintViolation && error.extended_code.get() == code)
            );
        }
        let lookup = "SELECT id FROM entry INDEXED BY entry_account WHERE account=?1 AND amount>0";
        assert!(!tx.prepare(lookup).unwrap().exists(["a"]).unwrap());
        assert_eq!(
            tx.query_row(lookup, ["b"], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        let joined = tx
            .query_row("SELECT name, amount FROM booked WHERE id=1", [], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap();
        assert_eq!(joined, ("New".to_owned(), 5));
        tx.commit().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute("DELETE FROM entry", []).unwrap();
        tx.rollback().unwrap();
        drop(db);

        let stock = Connection::open(&path).unwrap();
        assert_eq!(
            stock
                .query_row("SELECT amount FROM booked", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            5
        );
        assert_eq!(
            stock
                .query_row("SELECT count(*) FROM audit WHERE entry_id=1", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            stock
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            7
        );
        assert_eq!(
            stock
                .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        drop(stock);
        if let Some(cli) = std::env::var_os("KRYLITE_SQLITE3") {
            assert_eq!(
                sqlite(
                    &cli,
                    &path,
                    "PRAGMA integrity_check; SELECT name, amount FROM booked;"
                ),
                "ok\nNew|5\n"
            );
        }
    }

    #[test]
    fn a_live_reader_limits_checkpoint_progress_until_its_transaction_ends() {
        let dir = FixtureDir::new();
        let path = dir.0.join("wal.db");
        let config = FileConfig {
            busy_timeout_ms: 0,
            wal_autocheckpoint_pages: 0,
            ..FileConfig::default()
        };
        let writer = FileDatabase::open_or_create(&path, config).unwrap();
        writer
            .connection()
            .execute_batch("CREATE TABLE t(value INTEGER); INSERT INTO t VALUES (3)")
            .unwrap();
        assert!(!writer.checkpoint(CheckpointMode::Truncate).unwrap().busy);
        let mut reader = FileDatabase::open(&path, config).unwrap();
        let tx = reader.connection_mut().transaction().unwrap();
        let read = || {
            tx.query_row("SELECT value FROM t", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(read(), 3);
        writer
            .connection()
            .execute("UPDATE t SET value=4", [])
            .unwrap();
        assert_eq!(read(), 3);
        let passive = writer.checkpoint(CheckpointMode::Passive).unwrap();
        assert!(!passive.busy);
        assert!(passive.log_frames.unwrap() > passive.checkpointed_frames.unwrap());
        assert!(writer.checkpoint(CheckpointMode::Truncate).unwrap().busy);
        tx.commit().unwrap();
        let truncated = writer.checkpoint(CheckpointMode::Truncate).unwrap();
        assert!(!truncated.busy);
        assert_eq!(truncated.log_frames, Some(0));
        assert_eq!(
            reader
                .connection()
                .query_row("SELECT value FROM t", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            4
        );
    }

    #[test]
    fn streams_transactional_blob_writes_with_a_small_page_cache() {
        const BYTES: usize = 2 * 1024 * 1024;
        let dir = FixtureDir::new();
        let path = dir.0.join("blob.db");
        let config = FileConfig {
            cache_kib: 64,
            ..FileConfig::default()
        };
        let mut db = FileDatabase::open_or_create(&path, config).unwrap();
        db.connection()
            .execute_batch("CREATE TABLE data(id INTEGER PRIMARY KEY, payload BLOB)")
            .unwrap();
        let tx = db.connection_mut().transaction().unwrap();
        tx.execute("INSERT INTO data VALUES (1, zeroblob(?1))", [BYTES as i64])
            .unwrap();
        let mut blob = tx.blob_open("main", "data", "payload", 1, false).unwrap();
        let mut buffer = [0; 4096];
        for (page, offset) in (0..blob.len()).step_by(buffer.len()).enumerate() {
            buffer.fill((page % 251) as u8);
            blob.write_at(&buffer, offset).unwrap();
        }
        blob.close().unwrap();
        tx.commit().unwrap();
        drop(db);
        let db = FileDatabase::open(&path, config).unwrap();
        let blob = db
            .connection()
            .blob_open("main", "data", "payload", 1, true)
            .unwrap();
        assert_eq!(blob.len(), BYTES);
        for (page, offset) in (0..blob.len()).step_by(buffer.len()).enumerate() {
            blob.read_at_exact(&mut buffer, offset).unwrap();
            assert!(buffer.iter().all(|&byte| byte == (page % 251) as u8));
        }
    }

    #[test]
    fn sqlite_heap_limit_preserves_transaction_atomicity() {
        const FIXTURE: &str = "KRYLITE_SQLITE_OOM_FIXTURE";
        if let Some(path) = std::env::var_os(FIXTURE) {
            let mut db = FileDatabase::open(path, FileConfig::default()).unwrap();
            let conn = db.connection_mut();
            let ceiling = 16 * 1024 * 1024;
            let applied = conn
                .pragma_update_and_check(None, "hard_heap_limit", ceiling, |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap();
            assert_eq!(applied, ceiling);
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(
                tx.execute("UPDATE t SET payload=x'02' WHERE id=1", [])
                    .unwrap(),
                1
            );
            let error = tx.execute("INSERT INTO t VALUES (2, randomblob(?1))", [ceiling * 4]);
            assert!(matches!(error, Err(driver::Error::SqliteFailure(error, _))
                if error.code == ErrorCode::OutOfMemory));
            drop(tx);
            assert!(conn.is_autocommit());
            assert_eq!(
                conn.execute("INSERT INTO t VALUES (3, x'03')", []).unwrap(),
                1
            );
            return;
        }

        let dir = FixtureDir::new();
        let path = dir.0.join("heap-limit.db");
        let db = FileDatabase::open_or_create(&path, FileConfig::default()).unwrap();
        db.connection()
            .execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB); INSERT INTO t VALUES (1, x'01')")
            .unwrap();
        drop(db);
        let child = super::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "writable::sqlite_heap_limit_preserves_transaction_atomicity",
            ])
            .env(FIXTURE, &path)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        let stock = Connection::open(&path).unwrap();
        assert_eq!(
            stock
                .query_row(
                    "SELECT group_concat(hex(payload), ',' ORDER BY id) FROM t",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "01,03"
        );
        assert_eq!(
            stock
                .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        println!("sqlite_oom_processes=1,heap_limit_bytes=16777216");
    }

    #[test]
    fn check_settings_before_creating_a_file() {
        let dir = FixtureDir::new();
        let path = dir.0.join("missing.db");
        let defaults = FileConfig::default();
        for (config, field) in [
            (
                FileConfig {
                    cache_kib: 0,
                    ..defaults
                },
                "cache_kib",
            ),
            (
                FileConfig {
                    wal_autocheckpoint_pages: u32::MAX,
                    ..defaults
                },
                "wal_autocheckpoint_pages",
            ),
            (
                FileConfig {
                    busy_timeout_ms: u32::MAX,
                    ..defaults
                },
                "busy_timeout_ms",
            ),
        ] {
            assert!(
                matches!(FileDatabase::open_or_create(&path, config), Err(FileError::InvalidConfig(name)) if name == field)
            );
        }
        assert!(!path.exists());
        assert!(FileDatabase::open(&path, defaults).is_err());
        assert!(!path.exists());
        for name in ["", ":memory:", "file::memory:?cache=shared"] {
            assert!(matches!(
                FileDatabase::open_or_create(name, defaults),
                Err(FileError::Sqlite(driver::Error::InvalidPath(_)))
            ));
        }
    }
}

struct FileSource {
    file: File,
    reads: u64,
}

struct FileImage(File);

impl WriteImage for FileImage {
    fn set_len(&mut self, size: u64) -> Result<(), StorageError> {
        self.0.set_len(size).map_err(|_| StorageError(2))
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.0
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.0.write_all(bytes))
            .map_err(|_| StorageError(2))
    }

    fn sync(&mut self) -> Result<(), StorageError> {
        self.0.sync_all().map_err(|_| StorageError(2))
    }
}

#[test]
fn ordered_image_builder_streams_rows_and_cannot_finish_a_failed_table() {
    let dir = FixtureDir::new();
    let path = dir.0.join("stream.db");
    let schema = Schema::new(
        vec![
            Column::new("id", Affinity::Integer),
            Column::new("data", Affinity::Blob),
        ],
        0,
    )
    .unwrap();
    let mut sink = FileImage(File::create(&path).unwrap());
    let mut image = SqliteImageWriter::begin(&mut sink, 512, 3200).unwrap();
    image
        .add_table("telemetry", &schema, |writer| {
            let mut row = [Value::Integer(0), Value::Blob(vec![0xa7; 3072])];
            for key in 1..=9000 {
                row[0] = Value::Integer(key);
                writer.append(key, &row)?;
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(
        image.add_table("TELEMETRY", &schema, |_| Ok(())),
        Err(Error::AlreadyExists)
    );
    image.finish().unwrap();
    drop(sink);
    let source = FileSource {
        file: File::open(&path).unwrap(),
        reads: 0,
    };
    assert!(source.byte_len().unwrap() > 24 * 1024 * 1024);
    let mut reader = SqliteReader::open(source, [0; 1536]).unwrap();
    let mut scratch = [0; 3200];
    let table = reader
        .find_table("telemetry", &mut scratch)
        .unwrap()
        .unwrap();
    let row = reader
        .get(table.root_page, 8999, &mut scratch)
        .unwrap()
        .unwrap();
    assert_eq!(
        row.values().nth(1).unwrap().unwrap(),
        SqliteValue::Blob(&[0xa7; 3072])
    );
    if let Some(binary) = std::env::var_os("KRYLITE_SQLITE3") {
        assert_eq!(
            sqlite(
                &binary,
                &path,
                "PRAGMA integrity_check; SELECT count(*), max(id) FROM telemetry"
            ),
            "ok\n9000|9000\n"
        );
    }

    let mut stage = Vec::new();
    let mut image = SqliteImageWriter::begin(&mut stage, 512, 1024).unwrap();
    assert_eq!(
        image.add_table("t", &schema, |writer| {
            writer.append(1, &[Value::Integer(1), Value::Null])?;
            writer.append(1, &[Value::Integer(1), Value::Null])
        }),
        Err(Error::InvalidValue)
    );
    assert_eq!(image.finish(), Err(Error::Poisoned));
}

#[test]
fn streamed_blob_preserves_following_fields_and_poisoning() {
    struct Blob {
        len: usize,
        read: usize,
        fail: bool,
    }

    impl ReadAt for Blob {
        fn byte_len(&self) -> Result<u64, StorageError> {
            Ok(self.len as u64)
        }

        fn read_exact_at(&mut self, offset: u64, dest: &mut [u8]) -> Result<(), StorageError> {
            assert_eq!(offset, self.read as u64);
            assert!(dest.len() <= 512);
            if self.fail && self.read >= 65_536 {
                return Err(StorageError(17));
            }
            for (index, byte) in dest.iter_mut().enumerate() {
                *byte = ((self.read + index) % 251) as u8;
            }
            self.read += dest.len();
            Ok(())
        }
    }

    let schema = Schema::new(
        vec![
            Column::new("id", Affinity::Integer),
            Column::new("data", Affinity::Blob),
            Column::new("tail", Affinity::Text),
        ],
        0,
    )
    .unwrap();
    let values = [Value::Null, Value::Null, Value::Text("after blob".into())];
    let len = 133_001;
    let mut blob = Blob {
        len,
        read: 0,
        fail: false,
    };
    let mut empty = Blob {
        len: 0,
        read: 0,
        fail: false,
    };
    let mut output = Vec::new();
    let mut image = SqliteImageWriter::begin(&mut output, 512, len + 128).unwrap();
    image
        .add_table("items", &schema, |rows| {
            rows.append_blob(-1, &values, 1, &mut empty)?;
            rows.append_blob(2, &values, 1, &mut blob)
        })
        .unwrap();
    image.finish().unwrap();
    assert_eq!(blob.read, len);

    let mut reader = SqliteReader::open(output.as_slice(), [0; 1536]).unwrap();
    let mut record = vec![0; len + 128];
    let table = reader.find_table("items", &mut record).unwrap().unwrap();
    let row = reader
        .get(table.root_page, -1, &mut record)
        .unwrap()
        .unwrap();
    assert_eq!(
        row.values().nth(1).unwrap().unwrap(),
        SqliteValue::Blob(&[])
    );
    let row = reader
        .get(table.root_page, 2, &mut record)
        .unwrap()
        .unwrap();
    let mut fields = row.values().skip(1);
    let SqliteValue::Blob(bytes) = fields.next().unwrap().unwrap() else {
        panic!("expected a BLOB");
    };
    assert_eq!(bytes.len(), len);
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(index, &byte)| byte == (index % 251) as u8)
    );
    assert_eq!(
        fields.next().unwrap().unwrap(),
        SqliteValue::Text(b"after blob", TextEncoding::Utf8)
    );

    for (limit, fail, error) in [
        (len, false, Error::Limit),
        (len + 128, true, Error::Storage(StorageError(17))),
    ] {
        let mut blob = Blob { len, read: 0, fail };
        let mut image = SqliteImageWriter::begin(&mut output, 512, limit).unwrap();
        assert_eq!(
            image.add_table("items", &schema, |rows| {
                rows.append_blob(1, &values, 1, &mut blob)
            }),
            Err(error)
        );
        assert_eq!(image.finish(), Err(Error::Poisoned));
        if !fail {
            assert_eq!(blob.read, 0);
        }
    }
}

impl ReadAt for FileSource {
    fn byte_len(&self) -> Result<u64, StorageError> {
        self.file
            .metadata()
            .map(|meta| meta.len())
            .map_err(|_| StorageError(2))
    }

    fn read_exact_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), StorageError> {
        self.reads += buffer.len() as u64;
        self.file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.file.read_exact(buffer))
            .map_err(|_| StorageError(2))
    }
}

#[test]
fn stock_sqlite_reads_exports_and_krylite_queries_stock_sqlite() {
    let Some(sqlite_bin) = std::env::var_os("KRYLITE_SQLITE3") else {
        return;
    };
    let dir = FixtureDir::new();
    let path = dir.0.join("export.db");
    let mut image = Vec::new();
    export_sqlite(&fixture().snapshot(), &mut image, 512).unwrap();
    std::fs::write(&path, &image).unwrap();
    assert_eq!(
        sqlite(
            &sqlite_bin,
            &path,
            "PRAGMA integrity_check; SELECT id, length(data), typeof(reading) FROM readings WHERE id IN(-3, 0, 1400) ORDER BY id"
        ),
        "ok\n-3|23|real\n0|4701|real\n1400|23|real\n"
    );
    assert_eq!(
        sqlite(
            &sqlite_bin,
            &path,
            "UPDATE readings SET note='updated' WHERE id=0; SELECT note FROM readings WHERE id=0"
        ),
        "updated\n"
    );

    let path = dir.0.join("stock.db");
    sqlite(
        &sqlite_bin,
        &path,
        "PRAGMA page_size=512; PRAGMA encoding='UTF-16be'; CREATE TABLE events (tag VARCHAR(70), id INTEGER, payload BLOB, ratio DOUBLE PRECISION, PRIMARY KEY(id)); WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<9000) INSERT INTO events SELECT char(25968,25454), i, zeroblob(3072), 3.0 FROM seq;",
    );
    let source = FileSource {
        file: File::open(&path).unwrap(),
        reads: 0,
    };
    let file_size = source.byte_len().unwrap();
    assert!(file_size > 24 * 1024 * 1024);
    let mut reader = SqliteReader::open(source, [0; 512]).unwrap();
    let mut record = [0; 3200];
    let query_sql = "SELECT id, tag, ratio FROM events WHERE id >= 8899 AND id < 8902 AND tag <> 'other' AND ratio >= '2.7' ORDER BY id DESC";
    let query = Statement::prepare(query_sql).unwrap();
    let mut actual = String::new();
    query
        .prepare_sqlite(&mut reader, &mut record)
        .unwrap()
        .query(&[], &mut record, |row| {
            let [Value::Integer(id), Value::Text(tag), Value::Real(ratio)] = row else {
                panic!("unexpected values {row:?}")
            };
            actual.push_str(&format!("{id}|{tag}|{ratio:.1}\n"));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(reader.encoding(), TextEncoding::Utf16Be);
    assert!(reader.into_source().reads < 32_000);
    assert_eq!(actual, sqlite(&sqlite_bin, &path, query_sql));
    let mut reader = SqliteReader::open(
        FileSource {
            file: File::open(&path).unwrap(),
            reads: 0,
        },
        [0; 512],
    )
    .unwrap();
    let query = Statement::prepare("SELECT count(*) FROM events").unwrap();
    query
        .query_sqlite(&mut reader, &[], &mut [0; 512], |row| {
            assert_eq!(row, [Value::Integer(9000)]);
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    let keys_only = "SELECT id, rowid FROM events WHERE id >= 8898 AND id <> 8900 ORDER BY id DESC LIMIT 3 OFFSET 1";
    let query = Statement::prepare(keys_only).unwrap();
    let mut prepared = query.prepare_sqlite(&mut reader, &mut [0; 512]).unwrap();
    let mut keys = String::new();
    prepared
        .query(&[], &mut [], |row| {
            let [Value::Integer(id), Value::Integer(rowid)] = row else {
                panic!("unexpected values {row:?}");
            };
            keys.push_str(&format!("{id}|{rowid}\n"));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(keys, sqlite(&sqlite_bin, &path, keys_only));
    let query =
        Statement::prepare("SELECT id FROM events WHERE id = 8900 AND tag IS NOT NULL").unwrap();
    let mut prepared = query.prepare_sqlite(&mut reader, &mut [0; 512]).unwrap();
    assert!(matches!(
        prepared.query(&[], &mut [], |_| Ok(ControlFlow::Continue(()))),
        Err(Error::BufferTooSmall { .. })
    ));
    drop(reader);
    sqlite(
        &sqlite_bin,
        &path,
        "CREATE TABLE migration (tag TEXT, id INTEGER PRIMARY KEY, ratio REAL); INSERT INTO migration SELECT tag, id, ratio FROM events WHERE id BETWEEN 8899 AND 8901;",
    );
    let mut reader = SqliteReader::open(
        FileSource {
            file: File::open(&path).unwrap(),
            reads: 0,
        },
        [0; 512],
    )
    .unwrap();
    let mut imported = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    import_sqlite_table(
        &mut reader,
        "migration",
        &mut imported,
        "local",
        &mut record,
    )
    .unwrap();
    assert_eq!(imported.snapshot().count("local"), Ok(3));
    assert_eq!(
        imported.snapshot().get("local", 8900).unwrap().unwrap(),
        [
            Value::Text("数据".into()),
            Value::Integer(8900),
            Value::Real(3.0),
        ]
    );
}

#[test]
fn malformed_pages_and_torn_images_are_bounded() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    Statement::prepare("CREATE TABLE t (id INTEGER PRIMARY KEY, payload BLOB)")
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    tx.insert("t", vec![Value::Integer(42), Value::Blob(vec![19; 1000])])
        .unwrap();
    db.commit(tx).unwrap();
    let mut image = Vec::new();
    export_sqlite(&db.snapshot(), &mut image, 512).unwrap();
    for cut in 0..image.len() {
        assert!(SqliteReader::open(&image[..cut], [0; 512]).is_err());
    }
    let mut changed = image.clone();
    changed[105..107].copy_from_slice(&1u16.to_be_bytes());
    let mut reader = SqliteReader::open(changed.as_slice(), [0; 512]).unwrap();
    assert_eq!(reader.find_table("t", &mut [0; 2000]), Err(Error::Corrupt));
    let mut record = [0; 2000];
    let mut executed = 0;
    let mut rejected = 0;
    let seed = b"SELECT * FROM t WHERE id >= ?";
    for offset in 0..image.len() {
        changed.copy_from_slice(&image);
        changed[offset] ^= 0x80;
        let mut sql = *seed;
        let position = offset % sql.len();
        sql[position] ^= ((offset / sql.len()) & 0x7f) as u8;
        for statement in [
            core::str::from_utf8(seed).unwrap(),
            core::str::from_utf8(&sql).unwrap(),
        ] {
            if let (Ok(query), Ok(mut reader)) = (
                Statement::prepare(statement),
                SqliteReader::open(changed.as_slice(), [0; 512]),
            ) {
                executed += 1;
                let mut rows = 0;
                let result =
                    query.query_sqlite(&mut reader, &[Value::Integer(0)], &mut record, |_| {
                        rows += 1;
                        assert!(rows <= changed.len());
                        Ok(ControlFlow::Continue(()))
                    });
                rejected += usize::from(result.is_err());
            }
        }
    }

    let seeds = [
        "SELECT rowid FROM t WHERE id >= ? ORDER BY id DESC LIMIT 3",
        "SELECT count(*) FROM t WHERE id >= ?",
        "SELECT payload FROM t WHERE id >= ? LIMIT 9",
    ];
    let mut state = 0x32d4_1537_bee1_7109_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    const JOINT_CASES: usize = 1024;
    let mut joint_executed = 0;
    for case in 0..JOINT_CASES {
        changed.copy_from_slice(&image);
        let mut sql = seeds[case % seeds.len()].as_bytes().to_vec();
        for _ in 0..(1 + next() % 4) {
            let offset = (next() % changed.len() as u64) as usize;
            changed[offset] ^= 1 << (next() % 8);
        }
        let offset = (next() % sql.len() as u64) as usize;
        sql[offset] = b" ?0,(-x)"[(next() % 8) as usize];
        let statement = core::str::from_utf8(&sql).unwrap();
        let mut reader = SqliteReader::open(changed.as_slice(), [0; 1024]);
        if let (Ok(query), Ok(reader)) = (Statement::prepare(statement), &mut reader) {
            joint_executed += 1;
            let result = query.query_sqlite(reader, &[Value::Integer(0)], &mut record, |_| {
                Ok(ControlFlow::Continue(()))
            });
            rejected += usize::from(result.is_err());
        }
    }
    assert!(executed > image.len() && joint_executed > 0 && rejected > 0);
    println!(
        "image_truncations={},paired_inputs={},query_executions={},execution_rejections={rejected}",
        image.len(),
        2 * image.len() + JOINT_CASES,
        executed + joint_executed
    );
}
