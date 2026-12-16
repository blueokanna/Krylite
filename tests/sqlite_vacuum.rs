use krylite::sqlite::{SqliteWriteBatch, WalFrame};
use krylite::{Error, Statement, Value};
use std::{
    env, fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

const SALT: [u32; 2] = [0x1234_abcd, 0x7654_3210];

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Option<Self> {
        env::var_os("KRYLITE_SQLITE3")?;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = PathBuf::from("target").join(format!(
            "sqlite-vacuum-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all("target").unwrap();
        fs::create_dir(&dir).unwrap();
        Some(Self(dir))
    }

    fn run(&self, sql: &str) -> String {
        let output = Command::new(env::var_os("KRYLITE_SQLITE3").unwrap())
            .args(["-batch", "-bail"])
            .arg(self.0.join("main.db"))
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

    fn seed(&self, size: usize, mode: &str, sql: &str) -> Vec<u8> {
        self.run(&format!(
            "PRAGMA page_size={size}; PRAGMA auto_vacuum={mode}; PRAGMA journal_mode=WAL; {sql}"
        ));
        fs::read(self.0.join("main.db")).unwrap()
    }

    fn check(&self, main: &[u8], wal: &[u8], query: &str) -> (u32, u32, String) {
        // SQLite may checkpoint on close. Restore the original pair for each
        // inspection so the next Rust batch still reads all prior WAL frames.
        fs::write(self.0.join("main.db"), main).unwrap();
        fs::write(self.0.join("main.db-wal"), wal).unwrap();
        let result = self.run(&format!(
            "PRAGMA integrity_check; PRAGMA page_count; PRAGMA freelist_count; {query}"
        ));
        let mut lines = result.splitn(4, '\n');
        assert_eq!(lines.next(), Some("ok"), "{result}");
        let pages = lines.next().unwrap().parse().unwrap();
        let free = lines.next().unwrap().parse().unwrap();
        (pages, free, lines.next().unwrap_or_default().to_owned())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sql(text: &str) -> Statement {
    Statement::prepare(text).unwrap()
}

#[test]
fn split_update_collapse_and_reuse_across_committed_wal_snapshots() {
    for mode in ["FULL", "INCREMENTAL"] {
        let Some(db) = Fixture::new() else { return };
        let mut main = db.seed(
            512,
            mode,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, tag TEXT UNIQUE, body BLOB);
            CREATE INDEX payload ON t(body DESC,tag);",
        );
        let roots = main.len() as u32 / 512;
        let mut wal = Vec::new();
        let mut frames = vec![WalFrame::default(); 8192];
        let mut scratch = [0; 4096];
        let insert = sql("INSERT INTO t VALUES(?,?,?)");
        let mut rows = std::collections::BTreeMap::new();
        let mut counts = Vec::new();
        for round in 0..4 {
            let start = wal.len().max(32);
            let mut batch =
                SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 4096).unwrap();
            match round {
                0 | 2 => {
                    let n = if round == 0 { 263 } else { 61 };
                    for i in 0..n {
                        let id = if round == 0 { i * 97 % n } else { 400 + i };
                        let len = [0, 15, 97, 125, 245, 425, 512, 1030, 1700][id as usize % 9];
                        let bytes = vec![id as u8; len];
                        batch
                            .execute(
                                &insert,
                                &[
                                    Value::Integer(id),
                                    Value::Text(format!("row{id}")),
                                    Value::Blob(bytes),
                                ],
                                &mut scratch,
                            )
                            .unwrap();
                        rows.insert(id, len);
                    }
                }
                1 => {
                    assert_eq!(
                        batch.execute(
                            &sql("UPDATE t SET body=? WHERE id>=220"),
                            &[Value::Blob(vec![17; 1333])],
                            &mut scratch
                        ),
                        Ok(43)
                    );
                    for len in rows.range_mut(220..).map(|(_, len)| len) {
                        *len = 1333;
                    }
                    assert_eq!(
                        batch.execute(
                            &sql("DELETE FROM t WHERE id>=9 AND id<213"),
                            &[],
                            &mut scratch
                        ),
                        Ok(204)
                    );
                    rows.retain(|&id, _| !(9..213).contains(&id));
                }
                _ => {
                    assert_eq!(
                        batch.execute(&sql("DELETE FROM t"), &[], &mut scratch),
                        Ok(rows.len() as u64)
                    );
                    rows.clear();
                }
            }
            batch.commit().unwrap();
            let query = "PRAGMA auto_vacuum;
                SELECT id,tag,length(body) FROM t INDEXED BY payload ORDER BY id;";
            let (pages, free, output) = db.check(&main, &wal, query);
            let mut expected = if mode == "FULL" { "1\n" } else { "2\n" }.to_owned();
            for (id, len) in &rows {
                expected.push_str(&format!("{id}|row{id}|{len}\n"));
            }
            assert_eq!(output, expected);
            if mode == "INCREMENTAL" && round == 1 {
                db.run("PRAGMA incremental_vacuum;");
                assert_eq!(
                    db.run("PRAGMA integrity_check; PRAGMA freelist_count;"),
                    "ok\n0\n"
                );
                assert_eq!(db.run(query), expected);
            }
            let (published, remainder) = wal[start..].as_chunks::<536>();
            assert!(remainder.is_empty());
            for frame in published {
                assert!(u32::from_be_bytes(frame[..4].try_into().unwrap()) <= pages);
            }
            counts.push((pages, free));
        }
        assert!(counts[0].0 > 310);
        if mode == "FULL" {
            assert!(counts.iter().all(|&(_, free)| free == 0));
            assert!(counts[1].0 < counts[0].0);
            assert_eq!(counts[3].0, roots);
        } else {
            assert!(counts[1].1 > 125);
            assert!(counts[2].1 < counts[1].1);
            assert_eq!(counts[2].0, counts[1].0);
            db.run("PRAGMA incremental_vacuum;");
            assert_eq!(
                db.run("PRAGMA integrity_check; PRAGMA page_count; PRAGMA freelist_count;"),
                format!("ok\n{roots}\n0\n")
            );
        }
    }
}

#[test]
fn full_moves_live_sqlite_schema_index_and_overflow_pages() {
    for size in [512, 4096] {
        let Some(db) = Fixture::new() else { return };
        let mut seed = format!(
            "CREATE TABLE discard(id INTEGER PRIMARY KEY, body BLOB);
            WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<100)
            INSERT INTO discard SELECT i,zeroblob({size}*4) FROM ids;
            CREATE TABLE keep(id INTEGER PRIMARY KEY, body BLOB);
            CREATE INDEX by_body ON keep(body);
            WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<64)
            INSERT INTO keep SELECT i,zeroblob({size}*2+i) FROM ids;"
        );
        for i in 0..12 {
            seed.push_str(&format!(
                "CREATE TABLE schema_{i}(id INTEGER PRIMARY KEY, col_{} BLOB);",
                "x".repeat(240)
            ));
        }
        let mut main = db.seed(size, "FULL", &seed);
        let mut wal = Vec::new();
        let mut batch = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 2048).unwrap();
        assert_eq!(
            batch.execute(&sql("DELETE FROM discard"), &[], &mut vec![0; size * 5]),
            Ok(100)
        );
        batch.commit().unwrap();
        let (pages, free, result) = db.check(
            &main,
            &wal,
            "SELECT count(*),sum(length(body)) FROM keep INDEXED BY by_body;
             SELECT count(*) FROM discard; SELECT count(*) FROM schema_11;",
        );
        assert_eq!(free, 0);
        assert!(pages as usize + 350 < main.len() / size);
        assert_eq!(result, format!("64|{}\n0\n0\n", 64 * size * 2 + 2080));
    }
}

#[test]
fn incremental_reuses_stock_freelist_and_rejects_a_mislabeled_trunk() {
    let Some(db) = Fixture::new() else { return };
    let mut main = db.seed(
        512,
        "INCREMENTAL",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, body BLOB);
         INSERT INTO t VALUES(1,zeroblob(100000)),(2,zeroblob(2000));
         DELETE FROM t WHERE id=1;",
    );
    let mut wal = Vec::new();
    let insert = sql("INSERT INTO t VALUES(3,?)");
    let params = [Value::Blob(vec![5; 74000])];
    let mut scratch = vec![0; 75000];
    let head = u32::from_be_bytes(main[32..36].try_into().unwrap()) as usize;
    let map = head - (head - 2) % 103;
    let slot = (map - 1) * 512 + (head - map - 1) * 5;
    assert_eq!(main[slot], 2);
    main[slot] = 1;
    let mut batch = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 256).unwrap();
    assert_eq!(
        batch.execute(&insert, &params, &mut scratch),
        Err(Error::Corrupt)
    );
    assert_eq!(batch.commit(), Err(Error::Poisoned));
    assert!(wal.is_empty());
    main[slot] = 2;
    let mut batch = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 256).unwrap();
    assert_eq!(batch.execute(&insert, &params, &mut scratch), Ok(1));
    batch.commit().unwrap();
    let (pages, free, result) = db.check(
        &main,
        &wal,
        "SELECT id,length(body),hex(substr(body,-1)) FROM t ORDER BY id;",
    );
    assert_eq!(pages as usize, main.len() / 512);
    assert!(free > 0 && free < 60);
    assert_eq!(result, "2|2000|00\n3|74000|05\n");
    let mut frames = [WalFrame::default(); 512];
    for (steps, expected, left) in [(7, 7, free - 7), (0, free - 7, 0)] {
        let mut batch =
            SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 256).unwrap();
        assert_eq!(batch.incremental_vacuum(steps), Ok(expected));
        batch.commit().unwrap();
        let (now, remaining, data) = db.check(
            &main,
            &wal,
            "SELECT id,length(body),hex(substr(body,-1)) FROM t ORDER BY id;",
        );
        assert_eq!(remaining, left);
        assert!(now <= pages - (free - left));
        assert_eq!(data, result);
    }
}

#[test]
fn compact_index_keys_survive_promotion_and_collapse() {
    let Some(db) = Fixture::new() else { return };
    let mut main = db.seed(
        512,
        "FULL",
        "CREATE TABLE t(id INTEGER PRIMARY KEY) WITHOUT ROWID;",
    );
    let mut wal = Vec::new();
    let mut frames = [WalFrame::default(); 16];
    let mut batch = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 16).unwrap();
    let insert = sql("INSERT INTO t VALUES(?)");
    for id in -42..=42 {
        assert_eq!(
            batch.execute(&insert, &[Value::Integer(id)], &mut [0; 512]),
            Ok(1)
        );
    }
    batch.commit().unwrap();
    let query = "SELECT count(*),sum(id) FROM t;";
    assert_eq!(db.check(&main, &wal, query).2, "85|0\n");
    let mut batch = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 16).unwrap();
    assert_eq!(
        batch.execute(&sql("DELETE FROM t WHERE id<=0"), &[], &mut [0; 512]),
        Ok(43)
    );
    batch.commit().unwrap();
    assert_eq!(db.check(&main, &wal, query), (3, 0, "42|903\n".to_owned()));
}

#[test]
fn root_changes_reuse_dropped_overflow_trees() {
    for mode in ["FULL", "INCREMENTAL", "NONE"] {
        let Some(db) = Fixture::new() else { return };
        let mut main = db.seed(
            512,
            mode,
            "CREATE TABLE old(id INTEGER PRIMARY KEY, body BLOB);
             CREATE INDEX old_index ON old(body);
             WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<80)
             INSERT INTO old SELECT i,zeroblob(1024+i) FROM ids;",
        );
        let mut wal = Vec::new();
        let mut scratch = [0; 2048];
        let mut batch = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 256).unwrap();
        batch.execute_ddl("DROP TABLE old", &mut scratch).unwrap();
        // This schema record fits on a normal leaf but needs the single-child
        // representation on page one because of the database header.
        let create = format!(
            "CREATE TABLE fresh(id INTEGER PRIMARY KEY, body TEXT DEFAULT '{}')",
            "x".repeat(350)
        );
        batch.execute_ddl(&create, &mut scratch).unwrap();
        batch
            .execute(&sql("INSERT INTO fresh VALUES(7,42)"), &[], &mut scratch)
            .unwrap();
        batch.commit().unwrap();
        let (pages, free, result) = db.check(&main, &wal, "SELECT * FROM fresh;");
        assert_eq!(result, "7|42\n");
        let maps = if mode == "NONE" {
            0
        } else {
            (pages - 1).div_ceil(103)
        };
        assert_eq!(pages - free - maps, 3);
        if mode == "FULL" {
            assert_eq!(free, 0);
        } else {
            assert_eq!(pages as usize, main.len() / 512);
        }
    }
}

#[test]
fn ddl_relocates_live_roots_and_overflow_pages_and_rebinds_the_catalog() {
    for mode in ["FULL", "INCREMENTAL"] {
        let Some(db) = Fixture::new() else { return };
        let mut main = db.seed(
            512,
            mode,
            "CREATE TABLE doomed(x TEXT UNIQUE, y INT); CREATE INDEX old_ix ON doomed(y);
            CREATE TABLE keep(id INTEGER PRIMARY KEY, k TEXT, v BLOB);
            WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<90)
            INSERT INTO keep SELECT i,printf('key%03d',i),zeroblob(1300+i) FROM ids;",
        );
        let mut wal = Vec::new();
        let mut scratch = [0; 4096];
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 512).unwrap();
        for ddl in [
            "CREATE UNIQUE INDEX keep_ix ON keep(k)",
            "CREATE TABLE temp_data(x TEXT PRIMARY KEY) WITHOUT ROWID",
            "DROP TABLE doomed",
            "ALTER TABLE keep ADD COLUMN extra INT DEFAULT 42",
            "DROP TABLE temp_data",
            "CREATE INDEX extra_ix ON keep(extra)",
        ] {
            tx.execute_ddl(ddl, &mut scratch)
                .unwrap_or_else(|e| panic!("{mode} {ddl}: {e:?}"));
        }
        tx.execute(
            &sql("UPDATE keep SET k='edited' WHERE id=70"),
            &[],
            &mut scratch,
        )
        .unwrap();
        tx.commit().unwrap();
        let (_, _, rows) = db.check(&main, &wal, "SELECT count(*),sum(length(v)) FROM keep; SELECT id,extra FROM keep INDEXED BY keep_ix WHERE k='edited'; PRAGMA incremental_vacuum; PRAGMA integrity_check;");
        assert_eq!(
            rows.lines().filter(|s| !s.is_empty()).collect::<Vec<_>>(),
            ["90|121095", "70|42", "ok"]
        );
    }
}

#[test]
fn compaction_errors_are_detected_before_wal_io() {
    let Some(db) = Fixture::new() else { return };
    let mut main = db.seed(
        512,
        "FULL",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v BLOB);
        INSERT INTO t VALUES(1,zeroblob(1050)),(2,zeroblob(1040));",
    );
    let mut wal = Vec::new();
    for (limit, error) in [(4, Error::Limit), (32, Error::Corrupt)] {
        if error == Error::Corrupt {
            let tail = main.len() / 512;
            let slot = 512 + (tail - 3) * 5;
            assert_eq!(main[slot], 4);
            main[slot + 1..slot + 5].copy_from_slice(&3u32.to_be_bytes());
        }
        let mut batch = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, limit).unwrap();
        assert_eq!(
            batch.execute(&sql("DELETE FROM t WHERE id=1"), &[], &mut [0; 2048]),
            Ok(1)
        );
        assert_eq!(batch.commit(), Err(error));
        assert!(wal.is_empty());
    }
}
