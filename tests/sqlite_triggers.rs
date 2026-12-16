use krylite::sqlite::{SqliteWriteBatch, WalFrame};
use krylite::{Error, Statement};
use std::{
    env, fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

const SALT: [u32; 2] = [0x1234_abcd, 0x56ef_9876];
const OPTIONS: &str =
    "PRAGMA foreign_keys=ON; PRAGMA recursive_triggers=OFF; PRAGMA legacy_alter_table=OFF;";

struct Db(PathBuf);

impl Db {
    fn new() -> Option<Self> {
        env::var_os("KRYLITE_SQLITE3")?;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        fs::create_dir_all("target").unwrap();
        let dir = PathBuf::from("target").join(format!(
            "krylite-triggers-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Some(Self(dir))
    }

    fn command(&self, sql: &str) -> Output {
        Command::new(env::var_os("KRYLITE_SQLITE3").unwrap())
            .args(["-batch", "-bail"])
            .arg(self.0.join("main.db"))
            .arg(format!("{OPTIONS} {sql}"))
            .output()
            .unwrap()
    }

    fn run(&self, sql: &str) -> String {
        let output = self.command(sql);
        assert!(
            output.status.success(),
            "{sql}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n")
    }

    fn reject(&self, sql: &str, message: &str) {
        let output = self.command(sql);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && error.contains(message),
            "{sql}\n{error}"
        );
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn compare(seed: &str, ddl: &[&str], changes: &[(&str, u64)], inspect: &str) {
    let Some(db) = Db::new() else { return };
    let oracle = Db::new().unwrap();
    db.run(&format!(
        "PRAGMA page_size=512; PRAGMA journal_mode=WAL; {seed}"
    ));
    let mut main = fs::read(db.0.join("main.db")).unwrap();
    fs::write(oracle.0.join("main.db"), &main).unwrap();
    let mut wal = Vec::new();
    let mut record = [0; 8192];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 256).unwrap();
    let mut script = String::from("BEGIN;");
    for sql in ddl {
        tx.execute_ddl(sql, &mut record)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        script.push_str(sql);
        script.push(';');
    }
    let mut counts = String::new();
    for &(sql, count) in changes {
        let statement = Statement::prepare(sql).unwrap();
        assert_eq!(tx.execute(&statement, &[], &mut record), Ok(count), "{sql}");
        counts.push_str(&format!("{count}\n"));
        script.push_str(sql);
        script.push_str("; SELECT changes();");
    }
    tx.commit().unwrap();
    fs::write(db.0.join("main.db-wal"), &wal).unwrap();
    script.push_str("COMMIT;");
    assert_eq!(oracle.run(&script), counts);
    let inspect = format!("PRAGMA integrity_check; PRAGMA foreign_key_check; {inspect}");
    let expected = oracle.run(&inspect);
    assert!(expected.starts_with("ok\n"));
    assert_eq!(db.run(&inspect), expected);
}

#[test]
fn replacement_rechecks_unique_indexes_after_each_cascade() {
    compare(
        "CREATE TABLE p(id INTEGER PRIMARY KEY, x TEXT UNIQUE, y TEXT UNIQUE, mark TEXT);
         CREATE TABLE c(id INTEGER PRIMARY KEY REFERENCES p ON DELETE CASCADE);
         CREATE TABLE log(id INTEGER PRIMARY KEY, removed INT);
         INSERT INTO p VALUES(1,'a','b',NULL),(2,'c','d',NULL),(3,'e','f',NULL),(4,'g','h',NULL);
         INSERT INTO c VALUES(1),(2),(3),(4);",
        &[
            "CREATE TRIGGER audit AFTER DELETE ON c BEGIN INSERT INTO log(removed) VALUES(OLD.id); UPDATE p SET x='moved' WHERE id=2 AND OLD.id=1; END",
            "CREATE TRIGGER skipped BEFORE DELETE ON p BEGIN SELECT RAISE(ABORT,'explicit only'); END",
        ],
        &[
            (
                "INSERT INTO p VALUES(5,'c','f',NULL) ON CONFLICT DO UPDATE SET mark='chosen'",
                1,
            ),
            (
                "INSERT INTO p VALUES(6,'c','h',NULL) ON CONFLICT DO UPDATE SET mark='other'",
                1,
            ),
            ("REPLACE INTO p VALUES(1,'c','f','new')", 1),
            ("UPDATE OR REPLACE p SET x='moved' WHERE id=1", 1),
        ],
        "SELECT * FROM log ORDER BY id; SELECT * FROM p ORDER BY id; SELECT * FROM c ORDER BY id;",
    );
}

#[test]
fn update_conflicts_exclude_self_and_propagate_to_trigger_updates() {
    compare(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, tag TEXT NOT NULL DEFAULT 'z', n INT CHECK(n>0), folded TEXT AS(lower(tag)) STORED) STRICT;
         CREATE UNIQUE INDEX ux ON t(folded) WHERE n>1;
         CREATE TABLE s(a INT, b TEXT, u INT UNIQUE, PRIMARY KEY(b DESC,a)) WITHOUT ROWID;
         CREATE TABLE log(k INT, tag TEXT);
         INSERT INTO t(id,tag,n) VALUES(1,'A',2),(2,'B',2),(3,'C',3);
         INSERT INTO s VALUES(1,'x',1),(2,'x',2),(3,'x',3);",
        &["CREATE TRIGGER changed AFTER UPDATE ON t BEGIN INSERT INTO log VALUES(NEW.id,NEW.tag); UPDATE s SET u=2 WHERE a=1; END"],
        &[
            ("UPDATE OR IGNORE t SET tag='b' WHERE id=1", 0),
            ("UPDATE OR IGNORE t SET n=0", 0),
            ("UPDATE OR IGNORE t SET tag=NULL", 0),
            ("UPDATE OR IGNORE t SET tag='a' WHERE id=1", 1),
            ("UPDATE OR REPLACE t SET id=2,tag='c' WHERE id=1", 1),
            ("UPDATE OR REPLACE t SET tag=NULL WHERE id=2", 1),
            ("UPDATE OR IGNORE s SET a=3 WHERE a=1", 0),
            ("UPDATE OR REPLACE s SET a=3 WHERE a=1", 1),
            ("UPDATE OR ABORT s SET b='y' WHERE a=3", 1),
        ],
        "SELECT * FROM t ORDER BY id; SELECT * FROM s ORDER BY a; SELECT * FROM log ORDER BY rowid;",
    );
}

#[test]
fn replace_cascades_before_insertion_without_firing_parent_delete_triggers() {
    compare(
        "CREATE TABLE p(id INTEGER PRIMARY KEY, tag TEXT UNIQUE);
         CREATE TABLE c(k INTEGER PRIMARY KEY, parent INT REFERENCES p ON DELETE CASCADE);
         CREATE TABLE log(id INTEGER PRIMARY KEY, action TEXT, k INT);
         INSERT INTO p VALUES(1,'old'),(2,'other');
         INSERT INTO c VALUES(10,1),(11,1),(12,2);",
        &[
            "CREATE TRIGGER skipped BEFORE DELETE ON p BEGIN SELECT RAISE(ABORT,'explicit only'); END",
            "CREATE TRIGGER removed AFTER DELETE ON p BEGIN INSERT INTO log(action,k) VALUES('parent',OLD.id); END",
            "CREATE TRIGGER cascaded AFTER DELETE ON c BEGIN INSERT INTO log(action,k) VALUES('child',OLD.k); END",
            "CREATE TRIGGER added AFTER INSERT ON p BEGIN INSERT INTO log(action,k) VALUES('added',NEW.id); END",
        ],
        &[("REPLACE INTO p VALUES(1,'new'),(3,'other')", 2)],
        "SELECT * FROM log ORDER BY id; SELECT * FROM p ORDER BY id; SELECT * FROM c ORDER BY k;",
    );
}

#[test]
fn after_steps_bind_owner_and_target_rows_across_renames_and_reopen() {
    compare(
        "CREATE TABLE src(id INTEGER PRIMARY KEY, n INTEGER, tag TEXT);
         CREATE TABLE mirror(k TEXT, n INTEGER, previous INTEGER, tag TEXT, data BLOB);
         CREATE INDEX by_n ON mirror(n,tag);
         CREATE TABLE pending(k INTEGER, tag TEXT, PRIMARY KEY(k DESC,tag)) WITHOUT ROWID;
         CREATE TABLE trace(op TEXT, a, b);
         INSERT INTO src VALUES(1,3,'a'),(2,NULL,'b'),(3,7,'c');
         INSERT INTO mirror VALUES('01',3,0,'a',NULL),('1',7,0,'a',NULL),('2',NULL,0,'b',NULL),('3',7,0,'c',NULL);
         INSERT INTO pending VALUES(1,'a'),(1,'other'),(2,'b'),(3,'c');",
        &[
            "CREATE TRIGGER logged AFTER UPDATE OF n ON mirror BEGIN INSERT INTO trace VALUES('changed', OLD.n, NEW.n); END",
            "CREATE TRIGGER removed AFTER DELETE ON pending BEGIN INSERT INTO trace VALUES('removed', OLD.k, OLD.tag); END",
            "CREATE TRIGGER \"sync data\" AFTER UPDATE OF n,tag ON src FOR EACH ROW
             WHEN NEW.tag IS NOT OLD.tag AND (OLD.n IS NULL OR NEW.n>=OLD.n) BEGIN
               UPDATE mirror SET n=NEW.n,previous=n,tag=NEW.tag,data=X'00FE'
                 WHERE mirror.k=OLD.id AND (n=OLD.n OR n IS NULL) AND OLD.tag=tag;
               DELETE FROM pending WHERE NEW.id=k AND tag=OLD.tag AND NEW.n IS NOT NULL;
               INSERT INTO trace VALUES('owner''s tag',OLD.tag,NEW.tag);
             END",
            "CREATE TRIGGER cleanup AFTER DELETE ON src BEGIN DELETE FROM mirror WHERE k=OLD.id; END",
            "ALTER TABLE mirror RENAME TO \"mirror table\"",
            "ALTER TABLE pending RENAME TO \"pend\"\"ing\"",
            "ALTER TABLE src RENAME TO source",
        ],
        &[
            ("UPDATE source SET n=6,tag='can''t'", 3),
            ("UPDATE source SET n=8 WHERE id=2", 1),
            ("DELETE FROM source WHERE id=3", 1),
        ],
        "SELECT k,n,previous,tag,quote(data) FROM \"mirror table\" INDEXED BY by_n ORDER BY n,k;
         SELECT * FROM \"pend\"\"ing\" ORDER BY k,tag;
         UPDATE source SET tag='reopened',n=8 WHERE id=1;
         SELECT * FROM trace ORDER BY rowid;
         SELECT k,n,previous,tag,quote(data) FROM \"mirror table\" ORDER BY rowid;",
    );
}

#[test]
fn nested_key_changes_and_fk_actions_finish_before_the_next_step() {
    compare(
        "CREATE TABLE requests(prev INTEGER PRIMARY KEY, next INTEGER);
         CREATE TABLE parent(id INTEGER PRIMARY KEY, v TEXT UNIQUE);
         CREATE TABLE child(id INTEGER PRIMARY KEY, pid INT REFERENCES parent ON UPDATE CASCADE ON DELETE CASCADE);
         CREATE TABLE trace(op TEXT, a, b);
         INSERT INTO parent VALUES(1,'one'),(2,'two');
         INSERT INTO child VALUES(10,1),(11,1),(12,2);
         CREATE TRIGGER child_u AFTER UPDATE OF pid ON child BEGIN INSERT INTO trace VALUES('child u',OLD.id,NEW.pid); END;
         CREATE TRIGGER child_d AFTER DELETE ON child BEGIN INSERT INTO trace VALUES('child d',OLD.id,OLD.pid); END;
         CREATE TRIGGER parent_u AFTER UPDATE ON parent BEGIN INSERT INTO trace VALUES('parent u',OLD.id,NEW.rowid); END;
         CREATE TRIGGER parent_d AFTER DELETE ON parent BEGIN INSERT INTO trace VALUES('parent d',OLD.id,OLD.v); END;
         CREATE TRIGGER named AFTER UPDATE OF id ON parent BEGIN INSERT INTO trace VALUES('named',OLD.id,NEW.id); END;",
        &[
            "CREATE TRIGGER first AFTER INSERT ON requests BEGIN INSERT INTO trace VALUES('first',NEW.prev,NEW.next); END",
            "CREATE TRIGGER move AFTER INSERT ON requests BEGIN
               UPDATE parent SET rowid=NEW.next WHERE id=NEW.prev;
               INSERT INTO trace VALUES('moved',NEW.prev,NEW.next);
             END",
            "CREATE TRIGGER remove AFTER DELETE ON requests BEGIN
               DELETE FROM parent WHERE id=OLD.next;
               INSERT INTO trace VALUES('deleted',OLD.prev,OLD.next);
             END",
        ],
        &[("INSERT INTO requests VALUES(1,9),(2,12)",2),("DELETE FROM requests WHERE prev=1",1)],
        "SELECT * FROM parent; SELECT * FROM child; SELECT * FROM trace ORDER BY rowid;",
    );
}

#[test]
fn nested_writes_revisit_current_rows_without_reentering_an_active_trigger() {
    compare(
        "CREATE TABLE source(n INT); CREATE TABLE items(id INTEGER PRIMARY KEY, v INT, previous INT);
         CREATE TABLE other(id INTEGER PRIMARY KEY, v INT); CREATE TABLE log(a,b,c);
         INSERT INTO items VALUES(1,1,NULL),(2,2,NULL),(3,3,NULL);
         INSERT INTO other VALUES(1,0);
         CREATE TRIGGER item_log AFTER UPDATE ON items BEGIN INSERT INTO log VALUES(OLD.id,OLD.v,NEW.v); END;
         CREATE TRIGGER item_u AFTER UPDATE ON items BEGIN UPDATE other SET v=NEW.v WHERE id=OLD.id; END;
         CREATE TRIGGER other_u AFTER UPDATE ON other BEGIN
            UPDATE items SET v=44 WHERE id=2;
            DELETE FROM items WHERE id=3;
            UPDATE items SET v=55 WHERE id=1;
         END;",
        &["CREATE TRIGGER sync AFTER INSERT ON source BEGIN UPDATE items SET v=NEW.n,previous=v; END"],
        &[("INSERT INTO source VALUES(9)",1)],
        "SELECT * FROM items ORDER BY id; SELECT * FROM other; SELECT * FROM log ORDER BY rowid;",
    );
}

#[test]
fn top_level_changes_skip_deleted_keys_and_read_nested_updates() {
    for layout in [
        "CREATE TABLE items(id INTEGER PRIMARY KEY, v INT, x INT)",
        "CREATE TABLE items(id INT, v INT, x INT, PRIMARY KEY(id,x DESC)) WITHOUT ROWID",
    ] {
        let seed = format!(
            "{layout};
            CREATE TABLE commands(id INT); CREATE TABLE trace(id INT, old_v INT, new_v INT);
            INSERT INTO items VALUES(1,0,1),(2,0,2),(3,0,3);
            CREATE TRIGGER changed AFTER UPDATE OF v ON items BEGIN
              INSERT INTO trace VALUES(NEW.id,OLD.v,NEW.v);
            END;
            CREATE TRIGGER issue AFTER UPDATE OF v ON items WHEN NEW.id=1 BEGIN
              INSERT INTO commands VALUES(2);
            END;
            CREATE TRIGGER apply AFTER INSERT ON commands BEGIN
              UPDATE items SET v=55 WHERE id=NEW.id;
              DELETE FROM items WHERE id=3;
              INSERT INTO items VALUES(4,10,4);
            END;"
        );
        compare(
            &seed,
            &[],
            &[("UPDATE items SET v=4 WHERE v=0", 2)],
            "SELECT * FROM items ORDER BY id; SELECT * FROM trace ORDER BY rowid;",
        );
    }
}

#[test]
fn before_guards_reopen_and_abort_the_whole_unpublished_batch() {
    let Some(db) = Db::new() else { return };
    let oracle = Db::new().unwrap();
    db.run(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE t(id INTEGER PRIMARY KEY, qty INT, label TEXT);
        CREATE TABLE log(id INT, qty INT); CREATE TABLE requests(id INT, qty INT);
        CREATE TABLE details(id INT REFERENCES t ON DELETE CASCADE);
        INSERT INTO t VALUES(1,1,'protected'),(2,2,'free'),(3,3,'child');
        INSERT INTO details VALUES(3);",
    );
    let mut main = fs::read(db.0.join("main.db")).unwrap();
    fs::write(oracle.0.join("main.db"), &main).unwrap();
    let ddl = [
        "CREATE TRIGGER add_guard BEFORE INSERT ON t WHEN NEW.qty IS NULL OR NEW.qty<0 BEGIN SELECT RAISE(ABORT,'can''t add'); END",
        "CREATE TRIGGER change_guard BEFORE UPDATE OF qty ON t BEGIN SELECT CASE WHEN NEW.qty<OLD.qty THEN RAISE(ABORT,'decrease') ELSE NULL END; END",
        "CREATE TRIGGER remove_guard BEFORE DELETE ON t BEGIN SELECT RAISE(ABORT,'protected') WHERE OLD.label='protected'; END",
        "CREATE TRIGGER detail_guard BEFORE DELETE ON details WHEN OLD.id=3 BEGIN SELECT RAISE(ABORT,'child guard'); END",
        "CREATE TRIGGER log_insert AFTER INSERT ON t BEGIN INSERT INTO log VALUES(NEW.id,NEW.qty); END",
        "CREATE TRIGGER apply AFTER INSERT ON requests BEGIN INSERT INTO log VALUES(NEW.id,NEW.qty); UPDATE t SET qty=NEW.qty WHERE id=NEW.id; END",
        "CREATE TRIGGER protect_log BEFORE DELETE ON log BEGIN SELECT RAISE(ABORT,'read only'); END",
    ];
    let good = [
        "INSERT INTO t VALUES(4,'5','ok')",
        "UPDATE t SET label='changed' WHERE id=2",
        "UPDATE t SET qty=2 WHERE id=1",
        "DELETE FROM t WHERE id=2",
    ];
    let mut wal = Vec::new();
    let mut scratch = [0; 8192];
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 128).unwrap();
    for sql in ddl {
        tx.execute_ddl(sql, &mut scratch)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    for sql in good {
        assert_eq!(
            tx.execute(&Statement::prepare(sql).unwrap(), &[], &mut scratch),
            Ok(1)
        );
    }
    tx.commit().unwrap();
    oracle.run(&format!("{}; {};", ddl.join(";"), good.join(";")));
    let committed = wal.clone();
    let original = main.clone();
    for (sql, message) in [
        ("INSERT INTO t VALUES(5,1,'ok'),(6,-1,'bad')", "can't add"),
        (
            "INSERT OR IGNORE INTO t VALUES(1,NULL,'ignore')",
            "can't add",
        ),
        (
            "INSERT INTO t VALUES(1,-1,'upsert') ON CONFLICT(id) DO UPDATE SET qty=excluded.qty",
            "can't add",
        ),
        ("UPDATE t SET qty=1 WHERE id=1", "decrease"),
        ("INSERT INTO requests VALUES(4,4)", "decrease"),
        ("DELETE FROM t WHERE id=1", "protected"),
        ("DELETE FROM t WHERE id=3", "child guard"),
        ("DELETE FROM log", "read only"),
    ] {
        let mut frames = [WalFrame::default(); 128];
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut frames, SALT, 128).unwrap();
        let first = "INSERT INTO log VALUES(-1,-1)";
        tx.execute(&Statement::prepare(first).unwrap(), &[], &mut scratch)
            .unwrap();
        assert_eq!(
            tx.execute(&Statement::prepare(sql).unwrap(), &[], &mut scratch),
            Err(Error::Constraint),
            "{sql}"
        );
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert_eq!(main, original);
        assert_eq!(wal, committed);
        // RAISE(ABORT) rolls back one SQLite statement. Roll back the surrounding
        // transaction too, matching SqliteWriteBatch's failure contract.
        oracle.reject(&format!("BEGIN; {first}; {sql}; ROLLBACK;"), message);
    }
    fs::write(db.0.join("main.db-wal"), wal).unwrap();
    db.reject("INSERT INTO t VALUES(8,NULL,'bad')", "can't add");
    db.reject("UPDATE t SET qty=0 WHERE id=1", "decrease");
    db.reject("DELETE FROM t WHERE id=1", "protected");
    let inspect = "PRAGMA integrity_check; PRAGMA foreign_key_check; SELECT * FROM t ORDER BY id; SELECT * FROM log ORDER BY rowid; SELECT * FROM requests; SELECT * FROM details;";
    assert_eq!(db.run(inspect), oracle.run(inspect));
}

#[test]
fn late_unique_failure_in_nested_update_discards_deletes_and_earlier_rows() {
    let Some(db) = Db::new() else { return };
    db.run("PRAGMA journal_mode=WAL;
        CREATE TABLE src(id INTEGER PRIMARY KEY, v TEXT);
        CREATE TABLE dst(k INT, sub TEXT, v TEXT UNIQUE, PRIMARY KEY(k DESC,sub)) WITHOUT ROWID;
        CREATE TABLE pending(k INT);
        CREATE TABLE audit(k INT, v TEXT);
        INSERT INTO dst VALUES(1,'x','a'),(1,'y','b'); INSERT INTO pending VALUES(1);
        CREATE TRIGGER changed AFTER UPDATE OF v ON dst BEGIN INSERT INTO audit VALUES(OLD.k,NEW.v); END;
        CREATE TRIGGER issue AFTER INSERT ON src BEGIN
          DELETE FROM pending WHERE k=NEW.id;
          UPDATE dst SET v=NEW.v WHERE k=NEW.id;
        END;");
    let inspect = "PRAGMA integrity_check; SELECT * FROM src; SELECT * FROM dst ORDER BY sub; SELECT * FROM pending; SELECT * FROM audit;";
    let before = db.run(inspect);
    let mut main = fs::read(db.0.join("main.db")).unwrap();
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 64).unwrap();
    let sql = "INSERT INTO src VALUES(1,'duplicate')";
    assert_eq!(
        tx.execute(&Statement::prepare(sql).unwrap(), &[], &mut [0; 4096]),
        Err(Error::Constraint)
    );
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert!(wal.is_empty());
    db.reject(sql, "UNIQUE constraint failed");
    assert_eq!(db.run(inspect), before);
}

#[test]
fn excessive_trigger_depth_aborts_before_any_wal_is_published() {
    let Some(db) = Db::new() else { return };
    let mut seed = String::from("PRAGMA journal_mode=WAL; CREATE TABLE t0(x INT);");
    for i in 1..=34 {
        let prior = i - 1;
        seed.push_str(&format!("CREATE TABLE t{i}(x INT); CREATE TRIGGER tr{i} AFTER INSERT ON t{prior} BEGIN INSERT INTO t{i} VALUES(NEW.x); END;"));
    }
    db.run(&seed);
    let mut main = fs::read(db.0.join("main.db")).unwrap();
    let mut wal = Vec::new();
    let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 128).unwrap();
    let sql = Statement::prepare("INSERT INTO t0 VALUES(1)").unwrap();
    assert_eq!(tx.execute(&sql, &[], &mut [0; 4096]), Err(Error::Limit));
    assert_eq!(tx.commit(), Err(Error::Poisoned));
    assert!(wal.is_empty());
}

#[test]
fn self_writes_share_sequence_and_respect_the_outer_conflict_policy() {
    compare(
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, n INT UNIQUE NOT NULL DEFAULT 12, seen INT);
         CREATE TABLE audit(id INTEGER PRIMARY KEY AUTOINCREMENT, who INT UNIQUE);
         CREATE TABLE removed(k INT);
         INSERT INTO audit(who) VALUES(42);",
        &[
            "CREATE TRIGGER guard BEFORE INSERT ON t WHEN NEW.rowid>0 AND NEW.n=10 BEGIN SELECT RAISE(ABORT,'explicit'); END",
            "CREATE TRIGGER extra AFTER INSERT ON t WHEN NEW.n=10 BEGIN INSERT INTO t(n) VALUES(11); END",
            "CREATE TRIGGER stamp AFTER INSERT ON t BEGIN UPDATE t SET seen=NEW.id WHERE id=NEW.id; END",
            "CREATE TRIGGER duplicate AFTER INSERT ON t WHEN NEW.n=20 BEGIN INSERT INTO audit(who) VALUES(42); END",
            "CREATE TRIGGER log_delete AFTER DELETE ON t BEGIN INSERT INTO removed VALUES(OLD.id); END",
            "ALTER TABLE t RENAME COLUMN seen TO original",
        ],
        &[
            ("INSERT INTO t(n) VALUES(10),(14)", 2),
            ("INSERT OR IGNORE INTO t(n) VALUES(10),(20),(21)", 2),
            ("REPLACE INTO t(n) VALUES(14),(NULL)", 2),
            ("DELETE FROM t WHERE n=21", 1),
        ],
        "SELECT * FROM t ORDER BY id; SELECT * FROM removed; SELECT * FROM audit; SELECT * FROM sqlite_sequence ORDER BY name;",
    );
}

#[test]
fn invalid_contexts_and_dangling_targets_fail_without_publication() {
    let Some(db) = Db::new() else { return };
    db.run("PRAGMA journal_mode=WAL; CREATE TABLE a(id INT); CREATE TABLE b(id INT); CREATE TABLE c(id INT);
            CREATE TRIGGER uses_b AFTER INSERT ON a BEGIN UPDATE b SET id=NEW.id; END;
            CREATE TRIGGER uses_c AFTER DELETE ON a BEGIN DELETE FROM c WHERE id=OLD.id; END;");
    let mut main = fs::read(db.0.join("main.db")).unwrap();
    for sql in [
        "CREATE TRIGGER wrong BEFORE UPDATE ON a WHEN OLD.id=1 BEGIN DELETE FROM b; END",
        "CREATE TRIGGER wrong AFTER UPDATE ON a WHEN NEW.id=1 BEGIN SELECT RAISE(ABORT,'bad'); END",
        "CREATE TRIGGER wrong AFTER INSERT ON a BEGIN UPDATE b SET id=OLD.id; END",
        "CREATE TRIGGER wrong AFTER DELETE ON a BEGIN DELETE FROM b WHERE NEW.id=id; END",
        "CREATE TRIGGER wrong BEFORE INSERT ON a WHEN OLD.id=1 BEGIN SELECT RAISE(ABORT,'bad'); END",
        "CREATE TRIGGER wrong BEFORE DELETE ON a WHEN OLD.id=1 BEGIN SELECT RAISE(FAIL,'bad'); END",
        "CREATE TRIGGER wrong AFTER UPDATE ON a BEGIN UPDATE a SET id=NEW.unknown; END",
        "CREATE TRIGGER wrong AFTER UPDATE ON a BEGIN UPDATE b SET id=?; END",
        "CREATE TRIGGER wrong AFTER UPDATE ON a BEGIN DELETE FROM b WHERE id=OLD.unknown; END",
        "DROP TABLE b",
        "DROP TABLE c",
    ] {
        let mut wal = Vec::new();
        let mut tx = SqliteWriteBatch::begin(&mut main, &mut wal, &mut [], SALT, 128).unwrap();
        assert!(tx.execute_ddl(sql, &mut [0; 8192]).is_err(), "{sql}");
        assert_eq!(tx.commit(), Err(Error::Poisoned));
        assert!(wal.is_empty());
    }
}
