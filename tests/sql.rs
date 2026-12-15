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
