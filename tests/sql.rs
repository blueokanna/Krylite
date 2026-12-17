use std::io::Write;
use std::ops::ControlFlow;
use std::process::{Command, Stdio};

use krylite::{Config, Database, Error, MemoryStorage, Output, Statement, Value};

const SCRIPT: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS readings (id INTEGER PRIMARY KEY, label TEXT, number NUMERIC, sample BLOB)",
    "INSERT INTO readings (label, number, sample) VALUES ('Bob''s café', '3.0e+5', x'00ff')",
    "INSERT INTO readings VALUES (-1, 25, 'text', NULL)",
    "INSERT OR REPLACE INTO readings VALUES (6, 'last', 2.5, x'00')",
    "UPDATE readings SET label = 'updated', number = '42' WHERE id = 6",
    "DELETE FROM readings WHERE id = -1",
];

#[test]
fn prepared_sql_supports_types_parameters_and_snapshot_reads() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for sql in SCRIPT {
        Statement::prepare(sql)
            .unwrap()
            .execute(&mut tx, &[])
            .unwrap();
    }
    let query = Statement::prepare("/* range */ SELECT id, label, number, sample FROM readings WHERE id >= ?2 AND id < ? ORDER BY id DESC LIMIT ?1; -- end").unwrap();
    assert_eq!(query.parameter_count(), 3);
    let parameters = [Value::Integer(2), Value::Integer(1), Value::Integer(7)];
    let expected = Output::Rows {
        columns: ["id", "label", "number", "sample"]
            .map(String::from)
            .to_vec(),
        rows: vec![
            vec![
                Value::Integer(6),
                Value::Text("updated".into()),
                Value::Integer(42),
                Value::Blob(vec![0]),
            ],
            vec![
                Value::Integer(1),
                Value::Text("Bob's café".into()),
                Value::Integer(300_000),
                Value::Blob(vec![0, 255]),
            ],
        ],
    };
    assert_eq!(query.execute(&mut tx, &parameters), Ok(expected));
    db.commit(tx).unwrap();
    assert_eq!(query.query(&db.snapshot(), &[]), Err(Error::Bindings));
    assert_eq!(
        Statement::prepare("SELECT COUNT(*) FROM readings WHERE id > 9223372036854775807")
            .unwrap()
            .query(&db.snapshot(), &[]),
        Ok(Output::Rows {
            columns: vec!["COUNT(*)".into()],
            rows: vec![vec![Value::Integer(0)]]
        })
    );
    assert!(Statement::prepare("SELECT * FROM readings; SELECT * FROM readings").is_err());
}

#[test]
fn native_upsert_reads_prior_values_and_discards_late_key_conflicts() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for (sql, count) in [
        ("CREATE TABLE t(id INTEGER PRIMARY KEY, x TEXT, y TEXT)", 0),
        ("INSERT INTO t VALUES(1,'one','a'),(7,'seven','b')", 2),
        (
            "INSERT INTO t VALUES(7,'new',NULL),(NULL,'four','c') ON CONFLICT(id) DO UPDATE SET x=excluded.x,y=t.x,id=3",
            2,
        ),
        (
            "INSERT INTO t VALUES(4,'first',NULL),(4,'second',NULL) ON CONFLICT DO UPDATE SET x=excluded.x,y=x",
            2,
        ),
    ] {
        assert_eq!(
            Statement::prepare(sql).unwrap().execute(&mut tx, &[]),
            Ok(Output::Changed(count))
        );
    }
    let conditional = Statement::prepare(
        "INSERT INTO t VALUES(1,'ignore',NULL),(1,'replace','a'),(1,'ignore','a') ON CONFLICT(id) DO UPDATE SET x=excluded.x,y=NULL WHERE t.y=excluded.y AND x IS NOT ?1 ON CONFLICT DO UPDATE SET x='unreachable'",
    ).unwrap();
    assert_eq!(
        conditional.execute(&mut tx, &[Value::Null]),
        Ok(Output::Changed(1))
    );
    assert_eq!(
        tx.get("t", 1).unwrap().unwrap()[1],
        Value::Text("replace".into())
    );
    let failed = Statement::prepare(
        "INSERT INTO t VALUES(5,'bad',NULL),(3,'lost',NULL) ON CONFLICT(id) DO UPDATE SET id=1",
    )
    .unwrap();
    assert_eq!(failed.execute(&mut tx, &[]), Err(Error::Constraint));
    assert!(tx.get("t", 5).unwrap().is_none());
    assert!(tx.get("t", 7).unwrap().is_none());
    assert_eq!(
        tx.get("t", 3).unwrap().unwrap()[2],
        Value::Text("seven".into())
    );
    assert_eq!(
        tx.get("t", 4).unwrap().unwrap()[2],
        Value::Text("first".into())
    );
    db.commit(tx).unwrap();
    assert_eq!(
        db.snapshot().get("t", 4).unwrap().unwrap()[1],
        Value::Text("second".into())
    );
}

#[test]
fn native_update_moves_keys_atomically_and_revisits_replaced_matches() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for (sql, count) in [
        ("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)", 0),
        ("INSERT INTO t VALUES(1,'a'),(2,'b'),(3,'c')", 3),
        ("UPDATE OR IGNORE t SET id=3", 1),
    ] {
        assert_eq!(
            Statement::prepare(sql).unwrap().execute(&mut tx, &[]),
            Ok(Output::Changed(count))
        );
    }
    let blocked = Statement::prepare("UPDATE OR ABORT t SET id=8").unwrap();
    assert_eq!(blocked.execute(&mut tx, &[]), Err(Error::Constraint));
    assert!(tx.get("t", 8).unwrap().is_none());
    assert_eq!(tx.count("t").unwrap(), 3);
    let replace = Statement::prepare("UPDATE OR REPLACE t SET id=?").unwrap();
    assert_eq!(
        replace.execute(&mut tx, &[Value::Integer(3)]),
        Ok(Output::Changed(3))
    );
    assert_eq!(tx.get("t", 3).unwrap().unwrap()[1], Value::Text("b".into()));
    assert_eq!(tx.count("t").unwrap(), 1);
    db.commit(tx).unwrap();
    let mut move_key = db.begin();
    Statement::prepare("UPDATE t SET id=9 WHERE id=3")
        .unwrap()
        .execute(&mut move_key, &[])
        .unwrap();
    let mut insert = db.begin();
    insert
        .insert("t", vec![Value::Integer(9), Value::Null])
        .unwrap();
    db.commit(insert).unwrap();
    assert_eq!(db.commit(move_key), Err(Error::Conflict));
}

#[test]
fn native_update_expressions_use_old_rows_and_stage_key_changes() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for text in [
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a BLOB, b BLOB, c BLOB, d BLOB, e BLOB)",
        "INSERT INTO t VALUES(1,7,4,NULL,NULL,NULL),(2,3,0,NULL,NULL,NULL)",
        "CREATE TABLE move(id INTEGER PRIMARY KEY, delta INTEGER, value INTEGER)",
        "INSERT INTO move VALUES(1,3,10),(2,3,20),(5,0,50)",
    ] {
        Statement::prepare(text)
            .unwrap()
            .execute(&mut tx, &[])
            .unwrap();
    }
    let update = Statement::prepare(
        "UPDATE t SET a=t.b,b=(a+?2)*? - -1,c=a/b,d=-(09223372036854775808),
         e=9223372036854775807+1 WHERE _rowid_>=-1 AND id>=?1",
    )
    .unwrap();
    assert_eq!(update.parameter_count(), 3);
    assert_eq!(update.execute(&mut tx, &[]), Err(Error::Bindings));
    assert_eq!(
        update.execute(
            &mut tx,
            &[Value::Integer(1), Value::Integer(2), Value::Integer(3)]
        ),
        Ok(Output::Changed(2)),
    );
    assert_eq!(
        tx.get("t", 1).unwrap().unwrap(),
        [
            Value::Integer(1),
            Value::Integer(4),
            Value::Integer(28),
            Value::Integer(1),
            Value::Integer(i64::MIN),
            Value::Real(9_223_372_036_854_775_808.0),
        ]
    );
    assert_eq!(tx.get("t", 2).unwrap().unwrap()[3], Value::Null);
    let unknown = Statement::prepare("UPDATE t SET a=missing+1 WHERE id=42").unwrap();
    assert_eq!(unknown.execute(&mut tx, &[]), Err(Error::NoSuchColumn));

    let blocked =
        Statement::prepare("UPDATE move SET rowid=id+delta,value=value+id WHERE id<5").unwrap();
    assert_eq!(blocked.execute(&mut tx, &[]), Err(Error::Constraint));
    assert!(tx.get("move", 4).unwrap().is_none());
    assert_eq!(tx.get("move", 1).unwrap().unwrap()[2], Value::Integer(10));
    for (text, count) in [
        (
            "UPDATE OR IGNORE move SET id=id+delta,value=value+id WHERE id<5",
            1,
        ),
        (
            "UPDATE OR REPLACE move SET id=id+delta,value=value+id WHERE id=2",
            1,
        ),
    ] {
        assert_eq!(
            Statement::prepare(text).unwrap().execute(&mut tx, &[]),
            Ok(Output::Changed(count)),
        );
    }
    db.commit(tx).unwrap();
    let snapshot = db.snapshot();
    assert_eq!(
        snapshot.get("move", 4).unwrap().unwrap()[2],
        Value::Integer(11)
    );
    assert_eq!(
        snapshot.get("move", 5).unwrap().unwrap()[2],
        Value::Integer(22)
    );
    assert_eq!(snapshot.count("move").unwrap(), 2);
}

#[test]
fn update_expression_limits_reject_deep_or_wide_input() {
    let deep = format!("UPDATE t SET a={}1{}", "(".repeat(64), ")".repeat(64));
    let wide = format!("UPDATE t SET a={}1", "1+".repeat(32));
    let unary = format!("UPDATE t SET a={}1", "+".repeat(64));
    for text in [deep, wide, unary] {
        assert!(matches!(Statement::prepare(&text), Err(Error::Limit)));
    }
    for text in ["UPDATE t SET a=(a+1", "UPDATE t SET a=1+ WHERE id=1"] {
        assert!(matches!(
            Statement::prepare(text),
            Err(Error::Syntax { .. })
        ));
    }
}

#[test]
fn ignored_native_primary_keys_do_not_replace_rows_or_inflate_counts() {
    let db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for (statement, count) in [
        ("CREATE TABLE t(id INTEGER PRIMARY KEY, value TEXT)", 0),
        ("INSERT INTO t DEFAULT VALUES", 1),
        (
            "INSERT OR IGNORE INTO t VALUES(1,'old'),(2,'keep'),(2,'other'),(NULL,'last')",
            2,
        ),
        (
            "INSERT INTO t VALUES(2,'lost') ON CONFLICT(id) DO NOTHING",
            0,
        ),
        ("REPLACE INTO t VALUES(3,'changed')", 1),
    ] {
        assert_eq!(
            Statement::prepare(statement).unwrap().execute(&mut tx, &[]),
            Ok(Output::Changed(count))
        );
    }
    assert_eq!(
        tx.get("t", 2).unwrap().unwrap()[1],
        Value::Text("keep".into())
    );
    assert_eq!(
        tx.get("t", 3).unwrap().unwrap()[1],
        Value::Text("changed".into())
    );
}

#[test]
fn sqlite_differential_fixture() {
    let Some(sqlite) = std::env::var_os("KRYLITE_SQLITE3") else {
        return;
    };
    let query = "SELECT id, label, number FROM readings WHERE id >= 1 AND id <= 6 ORDER BY id DESC LIMIT 2;";
    let mut child = Command::new(sqlite)
        .args(["-batch", "-noheader", ":memory:"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for sql in SCRIPT {
        writeln!(input, "{sql};").unwrap();
    }
    writeln!(input, "{query}").unwrap();
    drop(input);
    let reference = child.wait_with_output().unwrap();
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );

    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for sql in SCRIPT {
        Statement::prepare(sql)
            .unwrap()
            .execute(&mut tx, &[])
            .unwrap();
    }
    db.commit(tx).unwrap();
    let Output::Rows { rows, .. } = Statement::prepare(query)
        .unwrap()
        .query(&db.snapshot(), &[])
        .unwrap()
    else {
        panic!("query did not produce rows")
    };
    let actual = rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| match value {
                    Value::Integer(value) => value.to_string(),
                    Value::Text(value) => value,
                    other => panic!("unexpected fixture value {other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let expected = String::from_utf8(reference.stdout).unwrap();
    assert_eq!(
        actual,
        expected
            .trim_end_matches(['\r', '\n'])
            .replace("\r\n", "\n")
    );
}

#[test]
fn extended_sql_and_failed_multi_row_statement_are_atomic() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    Statement::prepare("CREATE TABLE [t] (id INTEGER, name VARCHAR(40), reading DOUBLE PRECISION, flag INTEGER, PRIMARY KEY(id))").unwrap().execute(&mut tx, &[]).unwrap();
    let insert = Statement::prepare(
        "INSERT INTO t VALUES (1,'a',1.25,NULL), (2,'b',2.5,0), (3,'c',3.75,NULL)",
    )
    .unwrap();
    assert_eq!(insert.execute(&mut tx, &[]), Ok(Output::Changed(3)));
    let rejected =
        Statement::prepare("INSERT INTO t VALUES (4,'residue',9.0,NULL), (2,'duplicate',9.0,NULL)")
            .unwrap();
    assert_eq!(rejected.execute(&mut tx, &[]), Err(Error::Constraint));
    assert!(tx.get("t", 4).unwrap().is_none());
    assert_eq!(tx.count("t"), Ok(3));
    let query = Statement::prepare("SELECT id, name FROM t WHERE rowid > 0.5 AND reading >= '1.25' AND flag IS NULL AND name <> 'x' ORDER BY id DESC LIMIT 1 OFFSET 1").unwrap();
    assert_eq!(
        query.execute(&mut tx, &[]),
        Ok(Output::Rows {
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec![Value::Integer(1), Value::Text("a".into())]]
        })
    );
    db.commit(tx).unwrap();
    let query =
        Statement::prepare("SELECT COUNT(*) FROM t WHERE reading != 2.5 AND flag IS NULL").unwrap();
    assert_eq!(
        query.query(&db.snapshot(), &[]),
        Ok(Output::Rows {
            columns: vec!["COUNT(*)".into()],
            rows: vec![vec![Value::Integer(2)]]
        })
    );
}

#[test]
fn sqlite_numeric_boundaries_survive_wal_recovery() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    Statement::prepare("CREATE TABLE t (id INTEGER PRIMARY KEY, n REAL, text TEXT)")
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    Statement::prepare("INSERT INTO t VALUES (-9223372036854775808, -1e999, 1e20), (9223372036854775807, 1e999, -1e999)").unwrap().execute(&mut tx, &[]).unwrap();
    db.commit(tx).unwrap();
    let db = Database::open(db.into_storage(), Config::default()).unwrap();
    let query = |sql| {
        Statement::prepare(sql)
            .unwrap()
            .query(&db.snapshot(), &[])
            .unwrap()
    };
    assert_eq!(
        query("SELECT text FROM t WHERE rowid > '-1e999' ORDER BY id"),
        Output::Rows {
            columns: vec!["text".into()],
            rows: vec![
                vec![Value::Text("1.0e+20".into())],
                vec![Value::Text("-Inf".into())]
            ],
        }
    );
    assert_eq!(
        query("SELECT id FROM t WHERE id = -9223372036854775808.0"),
        Output::Rows {
            columns: vec!["id".into()],
            rows: vec![]
        }
    );
    assert_eq!(
        query("SELECT n FROM t WHERE id = '-9223372036854775808'"),
        Output::Rows {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Real(f64::NEG_INFINITY)]]
        }
    );
}

#[test]
fn borrowed_projection_shares_blobs_and_propagates_early_exit() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, b BLOB)",
        "INSERT INTO t VALUES (-1,x'01'),(0,x'02'),(2,x'03'),(3,x'04')",
    ] {
        Statement::prepare(sql)
            .unwrap()
            .execute(&mut tx, &[])
            .unwrap();
    }
    db.commit(tx).unwrap();
    let snapshot = db.snapshot();
    let original = &snapshot.get("t", 2).unwrap().unwrap()[1];
    let query = Statement::prepare("SELECT b,id,b FROM t ORDER BY id DESC LIMIT 1,2").unwrap();
    let mut calls = 0;
    query
        .query_each(&snapshot, &[], |row| {
            calls += 1;
            assert!(std::ptr::eq(row.get(0).unwrap(), original));
            assert!(std::ptr::eq(row.get(2).unwrap(), original));
            assert_eq!(row.get(1), Some(&Value::Integer(2)));
            assert_eq!(row.get(3), None);
            Ok(ControlFlow::Break(()))
        })
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(
        query.query_each(&snapshot, &[], |_| Err(Error::Closed)),
        Err(Error::Closed)
    );
    for sql in [
        "SELECT b,id,b FROM t ORDER BY id DESC LIMIT 1,2",
        "SELECT id FROM t WHERE id = -1",
        "SELECT COUNT(*) FROM t WHERE id >= 0 AND id < 3",
        "SELECT COUNT(*) FROM t WHERE id = 99",
        "SELECT * FROM t LIMIT 0",
    ] {
        let query = Statement::prepare(sql).unwrap();
        let Output::Rows { rows, .. } = query.query(&snapshot, &[]).unwrap() else {
            unreachable!()
        };
        let mut streamed = Vec::new();
        query
            .query_each(&snapshot, &[], |row| {
                streamed.push(row.values().cloned().collect::<Vec<_>>());
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(rows, streamed);
    }
}

#[test]
fn range_writes_and_counts_detect_phantoms_and_preserve_statement_atomicity() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    let apply =
        |tx: &mut krylite::Transaction, sql| Statement::prepare(sql).unwrap().execute(tx, &[]);
    apply(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n NUMERIC, tag TEXT)",
    )
    .unwrap();
    apply(
        &mut tx,
        "INSERT INTO t VALUES (1,10,'a'),(2,20,NULL),(4,40,NULL),(5,50,'e')",
    )
    .unwrap();
    db.commit(tx).unwrap();
    let mut tx = db.begin();
    assert_eq!(
        apply(
            &mut tx,
            "UPDATE t SET tag='hit', n='100' WHERE id >= 2 AND id < 5 AND tag IS NULL"
        ),
        Ok(Output::Changed(2))
    );
    assert_eq!(
        apply(&mut tx, "DELETE FROM t WHERE tag = 'hit' AND n = 100"),
        Ok(Output::Changed(2))
    );
    let mut count = db.begin();
    assert_eq!(
        apply(
            &mut count,
            "SELECT COUNT(*) FROM t WHERE id > 1 AND id <= 4"
        ),
        Ok(Output::Rows {
            columns: vec!["COUNT(*)".into()],
            rows: vec![vec![Value::Integer(2)]]
        })
    );
    let mut phantom = db.begin();
    apply(&mut phantom, "INSERT INTO t VALUES (3,30,NULL)").unwrap();
    db.commit(phantom).unwrap();
    assert_eq!(db.commit(tx), Err(Error::Conflict));
    assert_eq!(db.commit(count), Err(Error::Conflict));
    let mut tx = db.begin();
    let update = Statement::prepare("UPDATE t SET tag='rejected', n=? WHERE n > 10").unwrap();
    assert_eq!(
        update.execute(&mut tx, &[Value::Real(f64::NAN)]),
        Err(Error::InvalidValue)
    );
    assert_eq!(tx.get("t", 2).unwrap().unwrap()[2], Value::Null);
    assert_eq!(
        apply(
            &mut tx,
            "DELETE FROM t WHERE id >= 2 AND id <= 4 AND tag IS NULL"
        ),
        Ok(Output::Changed(3))
    );
    assert_eq!(apply(&mut tx, "UPDATE t SET n=1"), Ok(Output::Changed(2)));
    assert_eq!(apply(&mut tx, "DELETE FROM t"), Ok(Output::Changed(2)));
    assert_eq!(
        tx.insert("t", vec![Value::Null, Value::Null, Value::Null]),
        Ok(1)
    );
    db.commit(tx).unwrap();
    assert_eq!(db.snapshot().count("t"), Ok(1));
}

#[test]
fn sql_limit_validates_filtered_gaps_and_ignores_the_unvisited_tail() {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut seed = db.begin();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, value INTEGER)",
        "INSERT INTO t VALUES (2,1),(4,0),(6,1),(8,1)",
    ] {
        Statement::prepare(sql)
            .unwrap()
            .execute(&mut seed, &[])
            .unwrap();
    }
    db.commit(seed).unwrap();
    let query = Statement::prepare(
        "SELECT id FROM t WHERE id >= 1 AND id <= 9 AND value = 1 ORDER BY id LIMIT 1 OFFSET 1",
    )
    .unwrap();
    let mut outside = db.begin();
    let mut inside = db.begin();
    for (tx, key) in [(&mut outside, 10), (&mut inside, 11)] {
        let Output::Rows { rows, .. } = query.execute(tx, &[]).unwrap() else {
            unreachable!()
        };
        assert_eq!(rows, vec![vec![Value::Integer(6)]]);
        tx.insert("t", vec![Value::Integer(key), Value::Integer(1)])
            .unwrap();
    }
    let mut writer = db.begin();
    writer.delete("t", 8).unwrap();
    db.commit(writer).unwrap();
    assert!(db.commit(outside).is_ok());
    let mut writer = db.begin();
    writer
        .replace("t", vec![Value::Integer(4), Value::Integer(1)])
        .unwrap();
    db.commit(writer).unwrap();
    assert_eq!(db.commit(inside), Err(Error::Conflict));
}

#[test]
fn sqlite_differential_generated_transactions_and_recovery() {
    let Some(sqlite) = std::env::var_os("KRYLITE_SQLITE3") else {
        return;
    };
    let mut reference = Command::new(sqlite)
        .args(["-batch", "-bail", "-noheader", ":memory:"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = reference.stdin.take().unwrap();
    let mut script = String::from(".mode list\n.nullvalue NULL\n");
    let config = Config::default();
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    let mut actual = Vec::new();
    let mut state = 0x5a17_2026_1216_0001_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % 101
    };
    let create = "CREATE TABLE samples (id INTEGER PRIMARY KEY, n NUMERIC, tag TEXT)";
    let mut tx = db.begin();
    Statement::prepare(create)
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    db.commit(tx).unwrap();
    script.push_str(&format!("{create};\n"));

    for round in 0..96 {
        let mut tx = db.begin();
        script.push_str("BEGIN;\n");
        for _ in 0..16 {
            let key = next() as i64 - 50;
            let end = key + (next() % 12) as i64;
            let value = next();
            let tag = if value % 3 == 0 { "NULL" } else { "'text'" };
            let sql = match next() % 4 {
                0 => format!("INSERT OR REPLACE INTO samples VALUES ({key},'{value}e0',{tag})"),
                1 => format!(
                    "UPDATE samples SET n={value}, tag={tag} WHERE id >= {key} AND id <= {end} AND n <> {value}"
                ),
                2 => {
                    format!("DELETE FROM samples WHERE id >= {key} AND id <= {end} AND tag IS NULL")
                }
                _ => format!("INSERT INTO samples(n,tag) VALUES ({value},{tag})"),
            };
            Statement::prepare(&sql)
                .unwrap()
                .execute(&mut tx, &[])
                .unwrap_or_else(|error| panic!("round {round}, {sql}: {error:?}"));
            script.push_str(&format!("{sql};\n"));
        }
        for (index, sql) in [
            format!("SELECT COUNT(*) FROM samples WHERE id > -30.5 AND id <= {} AND n >= 15", next()),
            format!("SELECT id,n,tag FROM samples WHERE rowid >= -50 AND n IS NOT NULL ORDER BY id DESC LIMIT {},20", next() % 9),
            String::from("SELECT id,n,tag FROM samples ORDER BY id"),
        ].into_iter().enumerate() {
            let marker = format!("round-{round}-query-{index}");
            script.push_str(&format!(".print {marker}\n{sql};\n"));
            actual.push(marker);
            let Output::Rows { rows, .. } = Statement::prepare(&sql).unwrap().execute(&mut tx, &[]).unwrap() else {
                unreachable!();
            };
            actual.extend(rows.into_iter().map(|row| {
                row.into_iter().map(|value| match value {
                    Value::Null => String::from("NULL"),
                    Value::Integer(value) => value.to_string(),
                    Value::Text(value) => value,
                    other => panic!("unexpected value from {sql}: {other:?}"),
                }).collect::<Vec<_>>().join("|")
            }));
        }
        if round % 11 == 0 {
            script.push_str("ROLLBACK;\n");
            drop(tx);
        } else {
            script.push_str("COMMIT;\n");
            db.commit(tx).unwrap();
        }
        if round % 5 == 0 {
            if round % 10 == 0 {
                db.checkpoint().unwrap();
            }
            let snapshot = db.snapshot();
            db = Database::open(db.into_storage(), config).unwrap();
            assert_eq!(db.snapshot().integrity_root(), snapshot.integrity_root());
            assert_eq!(db.snapshot().sequence(), snapshot.sequence());
        }
    }
    let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
    let result = reference.wait_with_output().unwrap();
    let written = writer.join().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    written.unwrap();
    let output = String::from_utf8(result.stdout).unwrap();
    let mut expected = output.lines();
    let mut marker = "";
    for line in &actual {
        if line.starts_with("round-") {
            marker = line;
        }
        assert_eq!(
            Some(line.as_str()),
            expected.next(),
            "SQLite divergence at {marker}"
        );
    }
    assert_eq!(expected.next(), None);
    println!(
        "sqlite_differential_queries={}",
        actual
            .iter()
            .filter(|line| line.starts_with("round-"))
            .count()
    );
}

#[test]
fn sqlite_differential_range_mutations_and_pagination() {
    let Some(sqlite) = std::env::var_os("KRYLITE_SQLITE3") else {
        return;
    };
    let statements = [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, tag TEXT)",
        "INSERT INTO t VALUES (-4,0,'a'),(-2,1,NULL),(0,3,NULL),(4,7,'z'),(6,8,NULL)",
        "UPDATE t SET tag='stage', n='15' WHERE id > -3.1 AND tag IS NULL AND n < 7",
        "DELETE FROM t WHERE id >= 4 AND tag IS NULL",
        "INSERT INTO t (tag,n) VALUES ('end',20),('tail',21)",
    ];
    let query = "SELECT id, n, tag FROM t ORDER BY id DESC LIMIT 1,4";
    let input = format!("{};{query};", statements.join(";"));
    let reference = Command::new(sqlite)
        .args(["-batch", "-noheader", ":memory:", &input])
        .output()
        .unwrap();
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for sql in statements {
        Statement::prepare(sql)
            .unwrap()
            .execute(&mut tx, &[])
            .unwrap();
    }
    let Output::Rows { rows, .. } = Statement::prepare(query)
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap()
    else {
        unreachable!()
    };
    let actual = rows
        .iter()
        .map(|row| {
            let [Value::Integer(id), Value::Integer(n), Value::Text(tag)] = row.as_slice() else {
                panic!("unexpected row {row:?}")
            };
            format!("{id}|{n}|{tag}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        actual,
        String::from_utf8(reference.stdout)
            .unwrap()
            .trim_end()
            .replace("\r\n", "\n")
    );
}
