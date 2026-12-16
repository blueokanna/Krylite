use krylite::sqlite::{SqliteImageWriter, SqliteValue, SqliteWriteBatch, WalFrame};
use krylite::{Error, Statement};
use std::{
    env, fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

const SALT: [u32; 2] = [0x78901234, 0x5678abcd];

fn empty() -> Vec<u8> {
    let mut main = Vec::new();
    SqliteImageWriter::begin(&mut main, 512, 8192)
        .unwrap()
        .finish()
        .unwrap();
    main[18..20].fill(2);
    main
}

fn run(main: &mut Vec<u8>, steps: &[&str]) -> Vec<u8> {
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(main, &mut wal, &mut [], SALT, 4096).unwrap();
    let mut scratch = [0; 8192];
    for step in steps {
        let result = if step.starts_with("ALTER") || step.starts_with("CREATE") {
            tx.execute_ddl(step, &mut scratch)
        } else {
            tx.execute(&Statement::prepare(step).unwrap(), &[], &mut scratch)
                .map(|_| ())
        };
        result.unwrap_or_else(|e| panic!("{step}: {e:?}"));
    }
    tx.commit().unwrap();
    wal
}

#[test]
fn drop_rewrites_stored_fields_and_keeps_missing_defaults_distinct_from_null() {
    let mut main = empty();
    let mut wal = run(
        &mut main,
        &[
            "CREATE TABLE t(discard TEXT, id INTEGER PRIMARY KEY, v BLOB)",
            "INSERT INTO t VALUES('old',-7,X'01FF')",
            "ALTER TABLE t ADD COLUMN extra TEXT DEFAULT 'tail'",
            "INSERT INTO t VALUES('new',4,NULL,NULL)",
            "ALTER TABLE t ADD required INT NOT NULL DEFAULT 17",
            "ALTER TABLE t DROP discard",
            "ALTER TABLE t RENAME COLUMN extra TO label",
            "UPDATE t SET v=X'02' WHERE id=4",
        ],
    );
    let mut frames = [WalFrame::default(); 32];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 16).unwrap();
    let mut reader = tx.reader([0; 1024]).unwrap();
    let mut scratch = [0; 1024];
    let root = reader
        .find_table("t", &mut scratch)
        .unwrap()
        .unwrap()
        .root_page;
    for (id, expected) in [
        (-7, vec![SqliteValue::Null, SqliteValue::Blob(&[1, 255])]),
        (
            4,
            vec![
                SqliteValue::Null,
                SqliteValue::Blob(&[2]),
                SqliteValue::Null,
                SqliteValue::Integer(17),
            ],
        ),
    ] {
        let row = reader.get(root, id, &mut scratch).unwrap().unwrap();
        assert_eq!(
            row.values().collect::<krylite::Result<Vec<_>>>().unwrap(),
            expected
        );
    }
}

#[test]
fn unsafe_changes_poison_the_whole_batch_and_preserve_a_committed_wal() {
    let mut main = empty();
    let mut wal = run(
        &mut main,
        &[
            "CREATE TABLE p(id TEXT PRIMARY KEY, v TEXT UNIQUE, other INT, watched INT, input INT, spare TEXT, CHECK(other>0))",
            "CREATE TABLE c(k TEXT, n INT, flag INT, PRIMARY KEY(k,n), FOREIGN KEY(k) REFERENCES p(v)) WITHOUT ROWID",
            "CREATE INDEX expr ON p(lower(spare)) WHERE input>0",
            "CREATE TABLE log(v TEXT, id INT)",
            "CREATE TRIGGER tr AFTER UPDATE OF watched ON p BEGIN INSERT INTO log(v,id) VALUES(NEW.v,OLD.rowid); END",
            "CREATE TABLE one(a INT)",
            "CREATE TABLE child(id INTEGER PRIMARY KEY, link TEXT, FOREIGN KEY(link) REFERENCES p(v))",
            "INSERT INTO p(id,v,other) VALUES(1,'v',1)",
        ],
    );
    let original = (main.clone(), wal.clone());
    for ddl in [
        "ALTER TABLE p DROP id",
        "ALTER TABLE p DROP v",
        "ALTER TABLE p DROP other",
        "ALTER TABLE p DROP COLUMN spare",
        "ALTER TABLE p DROP input",
        "ALTER TABLE p DROP watched",
        "ALTER TABLE log DROP v",
        "ALTER TABLE child DROP link",
        "ALTER TABLE child DROP id",
        "ALTER TABLE c DROP n",
        "ALTER TABLE c DROP rowid",
        "ALTER TABLE one DROP a",
        "ALTER TABLE p RENAME spare TO V",
        "ALTER TABLE p RENAME spare TO rowid",
        "ALTER TABLE p RENAME missing TO x",
        "ALTER TABLE p RENAME COLUMN input TO x; DROP TABLE p",
        "ALTER TABLE c DROP staged garbage",
    ] {
        let mut frames = [WalFrame::default(); 64];
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 64).unwrap();
        let mut scratch = [0; 4096];
        tx.execute_ddl("ALTER TABLE c RENAME flag TO staged", &mut scratch)
            .unwrap();
        assert!(tx.execute_ddl(ddl, &mut scratch).is_err(), "{ddl}");
        assert_eq!(tx.commit(), Err(Error::Poisoned), "{ddl}");
        assert_eq!(main, original.0);
        assert_eq!(wal, original.1);
    }
}

#[test]
fn failure_after_a_chunk_of_replacements_does_not_publish_any_pages() {
    let mut main = empty();
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 64).unwrap();
    let mut scratch = [0; 4096];
    tx.execute_ddl(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, discard INT, value BLOB)",
        &mut scratch,
    )
    .unwrap();
    let insert = Statement::prepare("INSERT INTO t VALUES(NULL,7,?)").unwrap();
    for i in 0..80 {
        let blob = krylite::Value::Blob(vec![3; if i == 79 { 1700 } else { 30 }]);
        tx.execute(&insert, &[blob], &mut scratch).unwrap();
    }
    tx.commit().unwrap();
    let original = (main.clone(), wal.clone());
    let mut frames = [WalFrame::default(); 64];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 64).unwrap();
    assert!(matches!(
        tx.execute_ddl("ALTER TABLE t DROP discard", &mut scratch[..512]),
        Err(Error::BufferTooSmall { .. })
    ));
    assert!(tx.dirty_pages() > 0);
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert_eq!((main, wal), original);
}

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Fixture {
    fn new() -> Option<Self> {
        env::var_os("KRYLITE_SQLITE3")?;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = PathBuf::from("target").join(format!(
            "sqlite-alter-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all("target").unwrap();
        fs::create_dir(&path).unwrap();
        Some(Self(path))
    }

    fn sqlite(&self, file: &str, sql: &str) -> String {
        let out = Command::new(env::var_os("KRYLITE_SQLITE3").unwrap())
            .args(["-batch", "-bail"])
            .arg(self.0.join(file))
            .arg(sql)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{file}: {sql}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n")
    }
}

#[test]
fn positional_insert_and_unbound_views_block_unsafe_changes() {
    let Some(db) = Fixture::new() else { return };
    db.sqlite(
        "main.db",
        "PRAGMA journal_mode=WAL; CREATE TABLE src(a INT); CREATE TABLE dest(a INT, b TEXT);
         CREATE TRIGGER tr AFTER INSERT ON src BEGIN INSERT INTO dest VALUES(NEW.a,'a'); END;",
    );
    let reject = |ddl: &str| {
        let mut main = fs::read(db.0.join("main.db")).unwrap();
        let mut wal = Vec::new();
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 16).unwrap();
        assert_eq!(tx.execute_ddl(ddl, &mut [0; 1024]), Err(Error::Unsupported));
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    };
    reject("ALTER TABLE dest DROP b");
    db.sqlite(
        "main.db",
        "DROP TRIGGER tr; CREATE VIEW v AS SELECT a FROM dest;",
    );
    reject("ALTER TABLE dest RENAME a TO x");
}

fn differential(seed: &str, steps: &[&str], inspect: &str) {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.sqlite(
        "main.db",
        &format!(
            "PRAGMA page_size=512; PRAGMA auto_vacuum=FULL; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; {seed}"
        ),
    );
    let mut main = fs::read(fixture.0.join("main.db")).unwrap();
    fs::write(fixture.0.join("oracle.db"), &main).unwrap();
    let wal = run(&mut main, steps);
    fs::write(fixture.0.join("main.db-wal"), wal).unwrap();
    fixture.sqlite(
        "oracle.db",
        &format!(
            "PRAGMA foreign_keys=ON; BEGIN; {}; COMMIT;",
            steps.join(";")
        ),
    );
    let sql = format!(
        "PRAGMA foreign_keys=ON; PRAGMA integrity_check; PRAGMA foreign_key_check; PRAGMA schema_version; {inspect}; PRAGMA integrity_check; PRAGMA foreign_key_check;"
    );
    let expected = fixture.sqlite("oracle.db", &sql);
    assert!(expected.starts_with("ok\n") && expected.ends_with("ok\n"));
    assert_eq!(fixture.sqlite("main.db", &sql), expected);
}

#[test]
fn scoped_renames_preserve_literals_constraints_functions_and_trigger_targets() {
    differential(
        "CREATE TABLE lower(id INTEGER PRIMARY KEY, lower\"TEXT\", tag INT, note TEXT DEFAULT 'lower',
           CONSTRAINT lower UNIQUE(lower COLLATE BINARY DESC,tag), CHECK(lower<>'bad'));
         CREATE INDEX by_value ON lower(lower(/*lower*/ lower) DESC,tag) WHERE lower<>'lower' AND tag>0;
         CREATE TABLE link(lower TEXT, tag INT, FOREIGN KEY(lower,tag) REFERENCES lower(lower,tag) ON UPDATE CASCADE);
         CREATE TABLE audit(lower TEXT, prev TEXT, note TEXT);
         CREATE TRIGGER lower AFTER UPDATE OF lower,tag ON lower FOR EACH ROW
           WHEN NEW.lower<>OLD.lower AND NEW.note IS NOT NULL BEGIN
             INSERT INTO audit(lower,prev,note) VALUES(NEW.lower,OLD.lower,'lower'); END;
         INSERT INTO lower(id,lower,tag) VALUES(1,'Alpha',4),(2,'lower',5);
         INSERT INTO link VALUES('Alpha',4);",
        &[
            "ALTER TABLE LOWER RENAME COLUMN [LoWer] TO \"new\"\"name\"",
            "ALTER TABLE link RENAME tag TO linked",
            "ALTER TABLE audit RENAME lower TO logged",
            "UPDATE lower SET \"new\"\"name\"='Beta' WHERE id=1",
        ],
        "PRAGMA table_info(lower); PRAGMA foreign_key_list(link); PRAGMA index_xinfo(by_value);
         SELECT * FROM lower INDEXED BY by_value WHERE \"new\"\"name\"<>'lower' AND tag>0 ORDER BY tag;
         SELECT * FROM link; SELECT * FROM audit;
         SELECT instr(sql,'/*lower*/')>0 FROM sqlite_schema WHERE name='by_value';
         UPDATE lower SET \"new\"\"name\"='Gamma' WHERE id=1;
         SELECT * FROM audit ORDER BY rowid; SELECT * FROM link; SELECT * FROM lower ORDER BY id",
    );
}

#[test]
fn guard_and_write_steps_resolve_owner_and_destination_columns_separately() {
    differential(
        "CREATE TABLE src(id INTEGER PRIMARY KEY, label TEXT, unused INT);
         CREATE TABLE dst(id INTEGER PRIMARY KEY, label TEXT, prev TEXT);
         CREATE TABLE pending(label TEXT, info TEXT);
         INSERT INTO src VALUES(1,'start',1); INSERT INTO dst VALUES(1,'was','old');
         INSERT INTO pending VALUES('start','entry'),('changed','other');
         CREATE TRIGGER guard BEFORE UPDATE OF label ON src BEGIN
           SELECT CASE WHEN NEW.label='bad' OR NEW.label IS NULL THEN RAISE(ABORT,'label') END; END;
         CREATE TRIGGER moves AFTER UPDATE OF label ON src
           WHEN (OLD.label<>NEW.label OR OLD.label IS NULL) AND NEW.id>0 BEGIN
           UPDATE dst SET label=NEW.label, prev=dst.label WHERE dst.id=NEW.id;
           DELETE FROM pending WHERE label=OLD.label; END;",
        &[
            "ALTER TABLE src RENAME label TO source",
            "ALTER TABLE src DROP unused",
            "ALTER TABLE dst RENAME label TO dest",
            "ALTER TABLE pending RENAME label TO tracking",
            "UPDATE src SET source='changed' WHERE id=1",
        ],
        "SELECT * FROM dst; SELECT * FROM pending;
         UPDATE src SET source='again' WHERE id=1; SELECT * FROM dst; SELECT * FROM pending;
         SELECT instr(sql,'''label''')>0 FROM sqlite_schema WHERE name='guard'",
    );
}

#[test]
fn rowid_drop_preserves_overflow_extreme_keys_and_added_column_defaults() {
    differential(
        "CREATE TABLE t(junk DECIMAL(10,2), id INTEGER PRIMARY KEY, gone BLOB, v TEXT, n REAL);
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<245)
         INSERT INTO t SELECT i,i,zeroblob(i%12*137),printf('v%04d',i),i*1.25 FROM seq;
         INSERT INTO t VALUES(1,-9223372036854775808,X'00','first',4);
         ALTER TABLE t ADD COLUMN extra INTEGER NOT NULL DEFAULT '17';
         ALTER TABLE t ADD COLUMN removed TEXT DEFAULT 'old';
         ALTER TABLE t ADD COLUMN tail TEXT DEFAULT ('gone');
         INSERT INTO t VALUES(1,9223372036854775807,X'AB','last',3,29,'new',NULL);
         CREATE INDEX surviving ON t(extra,v DESC);
         CREATE TABLE audit(v TEXT); CREATE TRIGGER changed AFTER UPDATE ON t BEGIN INSERT INTO audit VALUES(NEW.v); END;
         CREATE TABLE small(only_physical TEXT); INSERT INTO small VALUES('gone');
         ALTER TABLE small ADD required TEXT NOT NULL DEFAULT 'kept';
         CREATE TABLE shortened(v TEXT, discard INT); INSERT INTO shortened VALUES('v',123);",
        &[
            "ALTER TABLE t DROP COLUMN gone",
            "ALTER TABLE t DROP junk",
            "ALTER TABLE t DROP removed",
            "ALTER TABLE t RENAME extra TO score",
            "ALTER TABLE t ADD COLUMN appended TEXT NOT NULL DEFAULT 'ok'",
            "UPDATE t SET n=23.5 WHERE id=2",
            "ALTER TABLE small DROP only_physical",
            "ALTER TABLE shortened DROP discard",
            "ALTER TABLE shortened ADD restored INT NOT NULL DEFAULT 9",
        ],
        "SELECT * FROM shortened; PRAGMA table_info(t); SELECT id,v,typeof(n),n,score,typeof(score),quote(tail),appended FROM t ORDER BY id;
         SELECT count(*),sum(score) FROM t INDEXED BY surviving; SELECT * FROM audit;
         SELECT rowid,required FROM small; INSERT INTO small DEFAULT VALUES; SELECT * FROM small",
    );
}

#[test]
fn self_references_strict_types_and_autoincrement_survive_column_changes() {
    differential(
        "CREATE TABLE tree(id INTEGER PRIMARY KEY AUTOINCREMENT, obsolete BLOB,
           parent INTEGER REFERENCES tree(id) ON UPDATE CASCADE, name ANY,
           enabled INT NOT NULL DEFAULT 1 CHECK(enabled>=0)) STRICT;
         INSERT INTO tree(name) VALUES('001'); INSERT INTO tree(parent,name) VALUES(1,123);
         INSERT INTO tree(name) VALUES('gone'); DELETE FROM tree WHERE id=3;",
        &[
            "ALTER TABLE tree RENAME id TO node",
            "ALTER TABLE tree RENAME COLUMN parent TO ancestor",
            "ALTER TABLE tree DROP obsolete",
            "ALTER TABLE tree RENAME enabled TO flag",
            "INSERT INTO tree(ancestor,name) VALUES(1,'004')",
        ],
        "PRAGMA foreign_key_list(tree); PRAGMA table_info(tree);
         UPDATE tree SET node=7 WHERE node=1;
         SELECT node,ancestor,typeof(name),quote(name),flag FROM tree ORDER BY node;
         SELECT * FROM sqlite_sequence; SELECT strict FROM pragma_table_list WHERE name='tree'",
    );
}

#[test]
fn drop_resumes_in_primary_order_after_overflow_records_are_rewritten() {
    differential(
        "CREATE TABLE t(a INT, b TEXT, discarded BLOB, retained BLOB, PRIMARY KEY(b DESC,a)) WITHOUT ROWID;
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<143)
         INSERT INTO t SELECT i-70,printf('k%02d',i%9),zeroblob(i%4*121),zeroblob(4120+i) FROM seq;
         CREATE INDEX by_a ON t(a);",
        &["ALTER TABLE t DROP COLUMN discarded"],
        "SELECT a,b,length(retained) FROM t ORDER BY b DESC,a;
         SELECT count(*),sum(length(retained)) FROM t INDEXED BY by_a;",
    );
}

#[test]
fn without_rowid_keeps_primary_order_secondary_indexes_and_short_records() {
    differential(
        "CREATE TABLE t(gone BLOB, v TEXT, a INTEGER, b TEXT, tail TEXT, PRIMARY KEY(b DESC,a), UNIQUE(a,v)) WITHOUT ROWID;
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<220)
         INSERT INTO t SELECT zeroblob(i%7*95),printf('v%04d',i),i,printf('b%02d',i%19),'tail' FROM seq;
         ALTER TABLE t ADD extra INTEGER NOT NULL DEFAULT 34;
         INSERT INTO t VALUES(X'CAFE','later',400,'b00',NULL,96);
         CREATE INDEX by_extra ON t(extra,v DESC);
         CREATE TABLE c(a INT,b TEXT,FOREIGN KEY(b,a) REFERENCES t(b,a) ON UPDATE CASCADE);
         INSERT INTO c VALUES(400,'b00');",
        &[
            "ALTER TABLE t RENAME a TO k",
            "ALTER TABLE t DROP gone",
            "ALTER TABLE t DROP COLUMN tail",
            "UPDATE t SET k=401 WHERE k=400",
            "INSERT INTO t(v,k,b) VALUES('fresh',500,'b03')",
        ],
        "PRAGMA table_info(t); PRAGMA foreign_key_list(c); PRAGMA index_xinfo(by_extra);
         SELECT * FROM t ORDER BY b DESC,k; SELECT * FROM c;
         SELECT count(*),sum(extra) FROM t INDEXED BY by_extra; UPDATE t SET v='changed' WHERE k=500",
    );
}
