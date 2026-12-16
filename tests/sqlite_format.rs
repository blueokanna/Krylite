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
mod file_sql_differential {
    use super::FixtureDir;
    use std::ffi::OsStr;
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use driver::{Connection, ffi, types::ValueRef};
    use krylite::sqlite::{FileConfig, FileDatabase, driver};

    enum Step {
        Execute(&'static str),
        Query(&'static str, &'static [&'static str]),
        Reject(&'static str, i32, &'static str),
    }

    use Step::{Execute, Query, Reject};

    struct Scenario {
        name: &'static str,
        steps: &'static [Step],
        reopened: &'static [Step],
    }

    const CUSTOMER_TOTALS: &str = "WITH totals AS (
        SELECT c.id, c.name, count(o.id) FILTER (WHERE o.status = 'paid') AS paid,
               sum(o.cents) FILTER (WHERE o.status = 'paid') AS cents
        FROM customer c LEFT JOIN orders o ON o.customer_id = c.id
        GROUP BY c.id, c.name
    )
    SELECT name, paid, cents, dense_rank() OVER (ORDER BY cents DESC NULLS LAST)
    FROM totals ORDER BY cents DESC NULLS LAST, id";
    const TOTALS: &[&str] = &[
        "'Ada',2,1800,1",
        "'Ben',2,1800,1",
        "'Cy',0,NULL,2",
        "'Dee',0,NULL,2",
    ];
    const TRANSFERS_AND_AUDIT: &str = "SELECT t.id, t.reference, t.cents, a.reference
        FROM transfer t LEFT JOIN transfer_log a ON a.id = t.id ORDER BY t.id";
    const SAVED_TRANSFERS: &[&str] = &["1,'seed',300,'seed'", "2,'posted',450,'posted'"];
    const READINGS: &str = "SELECT id, label, typeof(sample),
        CASE id WHEN 3 THEN hex(sample) ELSE sample END,
        typeof(payload), CASE WHEN payload IS NOT NULL THEN hex(payload) END, scale
        FROM reading ORDER BY id";
    const MIGRATED_READINGS: &[&str] = &[
        "1,'O''Reilly|café','text','0007','blob','00FF',1.25",
        "2,'','integer',7,'blob','',2.0",
        "3,NULL,'text','610062','null',NULL,1.25",
    ];

    const SCENARIOS: &[Scenario] = &[
        Scenario {
            name: "customer_analytics",
            steps: &[
                Execute("CREATE TABLE customer(id INTEGER PRIMARY KEY, name TEXT NOT NULL)"),
                Execute("CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL
                    REFERENCES customer(id), cents INTEGER NOT NULL, status TEXT NOT NULL)"),
                Execute("CREATE INDEX customer_orders ON orders(customer_id, id)"),
                Execute("INSERT INTO customer VALUES (1,'Ada'),(2,'Ben'),(3,'Cy'),(4,'Dee')"),
                Execute("INSERT INTO orders VALUES (100,1,1200,'paid'),(101,1,600,'paid'),(102,1,500,'void'),
                    (103,2,800,'paid'),(104,2,1000,'paid'),(105,3,400,'void')"),
                Query(CUSTOMER_TOTALS, TOTALS),
                Query("SELECT customer_id, id, sum(cents) OVER (
                           PARTITION BY customer_id ORDER BY id ROWS UNBOUNDED PRECEDING)
                       FROM orders WHERE status = 'paid' ORDER BY customer_id, id",
                    &["1,100,1200", "1,101,1800", "2,103,800", "2,104,1800"]),
            ],
            reopened: &[Query(CUSTOMER_TOTALS, TOTALS)],
        },
        Scenario {
            name: "inventory_upsert",
            steps: &[
                Execute("CREATE TABLE stock(sku TEXT PRIMARY KEY, available INTEGER NOT NULL,
                    reserved INTEGER NOT NULL DEFAULT 0,
                    free INTEGER GENERATED ALWAYS AS (available - reserved) STORED,
                    CHECK(reserved BETWEEN 0 AND available)) STRICT"),
                Execute("INSERT INTO stock(sku, available) VALUES ('cable',10),('dock',2)"),
                Query("INSERT INTO stock(sku, available) VALUES ('cable',5)
                       ON CONFLICT(sku) DO UPDATE SET available = stock.available + excluded.available
                       RETURNING sku, available, reserved, free", &["'cable',15,0,15"]),
                Query("UPDATE stock SET reserved = 4 WHERE sku = 'cable'
                       RETURNING sku, available, reserved, free", &["'cable',15,4,11"]),
                Query("INSERT INTO stock(sku, available) VALUES ('cable',99)
                       ON CONFLICT(sku) DO NOTHING RETURNING sku", &[]),
                Query("SELECT changes()", &["0"]),
                Query("DELETE FROM stock WHERE sku = 'dock' RETURNING sku, free", &["'dock',2"]),
            ],
            reopened: &[Query("SELECT sku, available, reserved, free FROM stock ORDER BY sku", &["'cable',15,4,11"])],
        },
        Scenario {
            name: "transfer_rollbacks",
            steps: &[
                Execute("CREATE TABLE transfer(id INTEGER PRIMARY KEY, reference TEXT NOT NULL UNIQUE,
                    cents INTEGER NOT NULL)"),
                Execute("CREATE TABLE transfer_log(id INTEGER PRIMARY KEY, reference TEXT NOT NULL)"),
                Execute("CREATE TRIGGER log_transfer AFTER INSERT ON transfer BEGIN
                    INSERT INTO transfer_log VALUES (new.id, new.reference); END"),
                Execute("INSERT INTO transfer VALUES (1,'seed',300)"),
                Execute("BEGIN IMMEDIATE"),
                Execute("INSERT INTO transfer VALUES (2,'posted',450)"),
                Execute("SAVEPOINT draft"),
                Execute("INSERT INTO transfer VALUES (3,'draft',125)"),
                Query(TRANSFERS_AND_AUDIT, &["1,'seed',300,'seed'", "2,'posted',450,'posted'", "3,'draft',125,'draft'"]),
                Execute("ROLLBACK TO draft"),
                Execute("RELEASE draft"),
                Reject("INSERT INTO transfer VALUES (4,'residue',99),(5,'seed',100)",
                    ffi::SQLITE_CONSTRAINT_UNIQUE, "UNIQUE constraint failed: transfer.reference"),
                Query(TRANSFERS_AND_AUDIT, SAVED_TRANSFERS),
                Query("SELECT id, reference FROM transfer_log ORDER BY id", &["1,'seed'", "2,'posted'"]),
                Execute("COMMIT"),
                Execute("BEGIN"),
                Execute("INSERT INTO transfer VALUES (6,'uncommitted',50)"),
                Reject("INSERT OR ROLLBACK INTO transfer VALUES (7,'seed',500)",
                    ffi::SQLITE_CONSTRAINT_UNIQUE, "UNIQUE constraint failed: transfer.reference"),
                Query(TRANSFERS_AND_AUDIT, SAVED_TRANSFERS),
                Execute("BEGIN"),
                Execute("ROLLBACK"),
            ],
            reopened: &[
                Query(TRANSFERS_AND_AUDIT, SAVED_TRANSFERS),
                Query("SELECT id, reference FROM transfer_log ORDER BY id", &["1,'seed'", "2,'posted'"]),
            ],
        },
        Scenario {
            name: "deferred_foreign_keys",
            steps: &[
                Execute("CREATE TABLE workspace(id INTEGER PRIMARY KEY)"),
                Execute("CREATE TABLE issue(id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL
                    REFERENCES workspace(id) ON UPDATE CASCADE ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED)"),
                Execute("BEGIN"),
                Execute("INSERT INTO issue VALUES (1,10)"),
                Reject("COMMIT", ffi::SQLITE_CONSTRAINT_FOREIGNKEY, "FOREIGN KEY constraint failed"),
                Query("SELECT id, workspace_id FROM issue ORDER BY id", &["1,10"]),
                Execute("INSERT INTO workspace VALUES (10)"),
                Execute("COMMIT"),
                Execute("BEGIN"),
                Execute("INSERT INTO issue VALUES (2,404)"),
                Reject("COMMIT", ffi::SQLITE_CONSTRAINT_FOREIGNKEY, "FOREIGN KEY constraint failed"),
                Execute("ROLLBACK"),
                Execute("UPDATE workspace SET id = 11 WHERE id = 10"),
                Execute("INSERT INTO workspace VALUES (12)"),
                Execute("INSERT INTO issue VALUES (3,12)"),
                Execute("DELETE FROM workspace WHERE id = 12"),
            ],
            reopened: &[
                Query("SELECT id FROM workspace ORDER BY id", &["11"]),
                Query("SELECT id, workspace_id FROM issue ORDER BY id", &["1,11"]),
                Query("PRAGMA foreign_key_check", &[]),
            ],
        },
        Scenario {
            name: "strict_schema_migration",
            steps: &[
                Execute("CREATE TABLE reading(id INTEGER PRIMARY KEY, tag TEXT, sample ANY, payload BLOB) STRICT"),
                Execute("INSERT INTO reading VALUES (1,'O''Reilly|café','0007',x'00ff'),
                    (2,'',7,x''),(3,NULL,CAST(x'610062' AS TEXT),NULL)"),
                Execute("BEGIN IMMEDIATE"),
                Execute("ALTER TABLE reading RENAME COLUMN tag TO label"),
                Execute("ALTER TABLE reading ADD COLUMN scale REAL NOT NULL DEFAULT 1.25"),
                Execute("UPDATE reading SET scale = 2 WHERE id = 2"),
                Reject("UPDATE reading SET payload = 'invalid' WHERE id = 1", ffi::SQLITE_CONSTRAINT_DATATYPE,
                    "cannot store TEXT value in BLOB column reading.payload"),
                Query(READINGS, MIGRATED_READINGS),
                Execute("COMMIT"),
            ],
            reopened: &[Query(READINGS, MIGRATED_READINGS)],
        },
    ];

    fn file_rows(connection: &Connection, sql: &str) -> driver::Result<Vec<String>> {
        let mut statement = connection.prepare(sql)?;
        let columns = statement.column_count();
        statement
            .query_map([], |row| {
                let mut line = String::new();
                for column in 0..columns {
                    if column > 0 {
                        line.push(',');
                    }
                    match row.get_ref(column)? {
                        ValueRef::Null => line.push_str("NULL"),
                        ValueRef::Integer(value) => write!(line, "{value}").unwrap(),
                        ValueRef::Real(value) => write!(line, "{value:?}").unwrap(),
                        ValueRef::Text(value) => {
                            let text = std::str::from_utf8(value).unwrap();
                            write!(line, "'{}'", text.replace('\'', "''")).unwrap();
                        }
                        ValueRef::Blob(_) => panic!("project blob bytes with hex() in {sql}"),
                    }
                }
                Ok(line)
            })?
            .collect()
    }

    fn check_steps<'a>(
        context: &str,
        connection: &Connection,
        cli: Option<&OsStr>,
        reference: &Path,
        init: &Path,
        steps: impl IntoIterator<Item = &'a Step>,
    ) -> (usize, usize) {
        let mut script = String::from("PRAGMA foreign_keys=ON;\nPRAGMA trusted_schema=OFF;\n");
        let mut expected_stdout = Vec::new();
        let mut expected_errors = Vec::new();
        let mut queries = 0;
        for (index, step) in steps.into_iter().enumerate() {
            let sql = match *step {
                Execute(sql) => {
                    connection
                        .execute_batch(sql)
                        .unwrap_or_else(|error| panic!("{context}, {sql}: {error}"));
                    sql
                }
                Query(sql, expected) => {
                    let rows = file_rows(connection, sql)
                        .unwrap_or_else(|error| panic!("{context}, {sql}: {error}"));
                    assert_eq!(rows, expected, "{context}, {sql}");
                    let marker = format!("query-{index}");
                    writeln!(script, ".print {marker}").unwrap();
                    expected_stdout.push(marker);
                    expected_stdout.extend(expected.iter().map(|row| (*row).to_owned()));
                    queries += 1;
                    sql
                }
                Reject(sql, code, message) => {
                    let result = connection.execute_batch(sql);
                    assert!(
                        matches!(&result, Err(driver::Error::SqliteFailure(error, Some(detail)))
                            if error.extended_code.get() == code && detail == message),
                        "{context}, {sql}: expected SQLite failure {code} ({message}), got {result:?}"
                    );
                    expected_errors.push((script.lines().count() + 1, message));
                    sql
                }
            };
            writeln!(script, "{sql};").unwrap();
        }
        if let Some(cli) = cli {
            let mut child = Command::new(cli)
                .args(["-batch", "-quote", "-noheader", "-init"])
                .arg(init)
                .arg(reference)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|error| panic!("{context}, sqlite3 {cli:?}: {error}"));
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(
                output.status.success(),
                expected_errors.is_empty(),
                "{context}, sqlite3 status {}: {stderr}",
                output.status
            );
            let diagnostics: Vec<_> = stderr.lines().collect();
            assert_eq!(
                diagnostics.len(),
                expected_errors.len(),
                "{context}, sqlite3 diagnostics: {stderr}"
            );
            for (diagnostic, (line, message)) in diagnostics.into_iter().zip(&expected_errors) {
                assert!(
                    diagnostic.contains(&format!("line {line}:")) && diagnostic.contains(message),
                    "{context}, sqlite3 expected line {line} ({message}), got {diagnostic}"
                );
            }
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                stdout.lines().collect::<Vec<_>>(),
                expected_stdout,
                "{context}, sqlite3 rows"
            );
        }
        (queries, expected_errors.len())
    }

    #[test]
    fn writable_sql_matches_independent_sqlite_cli() {
        let dir = FixtureDir::new();
        let cli = std::env::var_os("KRYLITE_SQLITE3");
        let init = dir.0.join("sqlite-init");
        // An empty init file keeps the CLI independent of the caller's .sqliterc.
        std::fs::write(&init, b"").unwrap();
        let config = FileConfig::default();
        let mut queries = 0;
        let mut errors = 0;
        for scenario in SCENARIOS {
            let path = dir.0.join(format!("{}.db", scenario.name));
            let reference = dir.0.join(format!("{}-reference.db", scenario.name));
            let db = FileDatabase::open_or_create(&path, config).unwrap();
            let (checked_queries, checked_errors) = check_steps(
                scenario.name,
                db.connection(),
                cli.as_deref(),
                &reference,
                &init,
                scenario.steps,
            );
            queries += checked_queries;
            errors += checked_errors;
            drop(db);

            let db = FileDatabase::open(&path, config).unwrap();
            let integrity = Query("PRAGMA integrity_check", &["'ok'"]);
            let (checked_queries, checked_errors) = check_steps(
                &format!("{} after reopen", scenario.name),
                db.connection(),
                cli.as_deref(),
                &reference,
                &init,
                scenario.reopened.iter().chain([&integrity]),
            );
            queries += checked_queries;
            errors += checked_errors;
        }
        if cli.is_some() {
            println!(
                "sqlite_file_differential_cases={} sqlite_file_differential_queries={queries} sqlite_file_differential_errors={errors}",
                SCENARIOS.len()
            );
        } else {
            println!("sqlite_file_differential_skipped=KRYLITE_SQLITE3_unset");
        }
    }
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
