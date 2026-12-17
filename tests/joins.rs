use std::ops::ControlFlow;
use std::process::Command;

use krylite::Value::{Blob, Integer as I, Null, Text};
use krylite::sqlite::{SqliteReader, export_sqlite};
use krylite::{Config, Database, Error, MemoryStorage, Output, Statement, Transaction, Value};

const SEED: &[&str] = &[
    "CREATE TABLE teams (title TEXT, id INTEGER PRIMARY KEY, code TEXT)",
    "CREATE TABLE people (id INTEGER PRIMARY KEY, team NUMERIC, name TEXT, data BLOB)",
    "INSERT INTO teams VALUES ('Red',1,'01'),('Blue',2,'2'),('Gold',3,NULL),('Green',4,'1')",
    "INSERT INTO people VALUES (-1,1,'Zoe',x'01'),(1,1,NULL,x'02'),(3,2,'Ada',NULL),(4,99,'Tom',NULL),(5,NULL,'May',x'01')",
];

fn execute(tx: &mut Transaction, sql: &str) -> Output {
    Statement::prepare(sql).unwrap().execute(tx, &[]).unwrap()
}

fn fixture() -> Database<MemoryStorage> {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for sql in SEED {
        execute(&mut tx, sql);
    }
    db.commit(tx).unwrap();
    db
}

fn check(sql: &str, parameters: &[Value], names: &[&str], expected: Vec<Vec<Value>>) {
    let db = fixture();
    let snapshot = db.snapshot();
    let query = Statement::prepare(sql).unwrap();
    let expected = Output::Rows {
        columns: names.iter().map(|name| name.to_string()).collect(),
        rows: expected,
    };
    assert_eq!(
        query.query(&snapshot, parameters).unwrap(),
        expected,
        "{sql}"
    );
    assert_eq!(
        query.execute(&mut db.begin(), parameters).unwrap(),
        expected,
        "{sql}"
    );
    let mut streamed = Vec::new();
    query
        .query_each(&snapshot, parameters, |row| {
            streamed.push(row.values().cloned().collect::<Vec<_>>());
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    let Output::Rows { columns, rows } = expected else {
        unreachable!()
    };
    assert_eq!(streamed, rows, "{sql}");
    let mut image = Vec::new();
    export_sqlite(&snapshot, &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    let mut actual = Vec::new();
    let names = query
        .query_sqlite(&mut reader, parameters, &mut [0; 1024], |row| {
            actual.push(row.to_vec());
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(columns, names, "{sql}");
    assert_eq!(actual, rows, "{sql}");
}

#[test]
fn aliases_duplicate_matches_order_and_window() {
    check(
        "SELECT t.title AS team_name, p.id person, name FROM teams AS t INNER JOIN people p ON p.team = T.id WHERE t.rowid >= ?2 AND p.id < ? ORDER BY t.id, p.id DESC LIMIT ?1 OFFSET ?",
        &[I(2), I(1), I(4), I(1)],
        &["team_name", "person", "name"],
        vec![
            vec![Text("Red".into()), I(-1), Text("Zoe".into())],
            vec![Text("Blue".into()), I(3), Text("Ada".into())],
        ],
    );
    check(
        "SELECT [p].id, `t`.* FROM people p LEFT OUTER JOIN teams t ON t._rowid_ = p.team WHERE p.id >= .5 ORDER BY t.title, p.id DESC LIMIT 1,2",
        &[],
        &["id", "title", "id", "code"],
        vec![
            vec![I(4), Null, Null, Null],
            vec![I(3), Text("Blue".into()), I(2), Text("2".into())],
        ],
    );
    check(
        "SELECT t.id, p.id FROM teams t LEFT JOIN people p ON t.code = p.team WHERE p.id >= -1 ORDER BY p.name, t.id DESC LIMIT 1 OFFSET 1",
        &[],
        &["id", "id"],
        vec![vec![I(1), I(1)]],
    );
    check(
        "SELECT * FROM people JOIN teams ON people.team = teams.id WHERE people.id = -1",
        &[],
        &["id", "team", "name", "data", "title", "id", "code"],
        vec![vec![
            I(-1),
            I(1),
            Text("Zoe".into()),
            Blob(vec![1]),
            Text("Red".into()),
            I(1),
            Text("01".into()),
        ]],
    );
}

#[test]
fn outer_rows_are_extended_before_where_and_count() {
    check(
        "SELECT t.id, p.id FROM teams t LEFT JOIN people p ON t.id = p.team WHERE p.name IS NULL ORDER BY t.id DESC",
        &[],
        &["id", "id"],
        vec![vec![I(4), Null], vec![I(3), Null], vec![I(1), I(1)]],
    );
    check(
        "SELECT p.id FROM people p LEFT JOIN teams t ON p.team = t.id WHERE t.id IS NULL ORDER BY p.id",
        &[],
        &["id"],
        vec![vec![I(4)], vec![I(5)]],
    );
    check(
        "SELECT COUNT(*) FROM teams t LEFT JOIN people p ON t.code = p.team",
        &[],
        &["COUNT(*)"],
        vec![vec![I(6)]],
    );
    check(
        "SELECT COUNT(p.name) AS n FROM teams t LEFT JOIN people p ON t.id = p.team",
        &[],
        &["n"],
        vec![vec![I(2)]],
    );
    check(
        "SELECT COUNT(p.id) FROM teams t JOIN people p ON t.id = p.team WHERE t.id < 1",
        &[],
        &["COUNT(p.id)"],
        vec![vec![I(0)]],
    );
    check(
        "SELECT COUNT(*) FROM teams t LEFT JOIN people p ON t.id = p.team LIMIT 1 OFFSET 1",
        &[],
        &["COUNT(*)"],
        vec![],
    );
    check(
        "SELECT p.id, q.id AS other FROM people p JOIN people q ON p.data = q.data WHERE p.name IS NOT NULL ORDER BY other DESC, p.id",
        &[],
        &["id", "other"],
        vec![
            vec![I(-1), I(5)],
            vec![I(5), I(5)],
            vec![I(-1), I(-1)],
            vec![I(5), I(-1)],
        ],
    );
}

#[test]
fn chained_joins_preserve_multiplicity_and_extend_each_left_input() {
    check(
        "SELECT t.id,p.id,z.id FROM teams t LEFT OUTER JOIN people p ON t.id=p.team LEFT JOIN teams z ON z.id=p.id ORDER BY t.id,p.id",
        &[],
        &["id", "id", "id"],
        vec![
            vec![I(1), I(-1), Null],
            vec![I(1), I(1), I(1)],
            vec![I(2), I(3), I(3)],
            vec![I(3), Null, Null],
            vec![I(4), Null, Null],
        ],
    );
    check(
        "SELECT t.id AS team,p.id,z.id,q.name FROM teams t INNER JOIN people p ON p.team=t.code LEFT JOIN teams z ON z.id=p.id LEFT JOIN people q ON q.team=t.id ORDER BY team DESC,p.id,q.id LIMIT ? OFFSET ?",
        &[I(3), I(1)],
        &["team", "id", "id", "name"],
        vec![
            vec![I(4), I(1), I(1), Null],
            vec![I(2), I(3), I(3), Text("Ada".into())],
            vec![I(1), I(-1), Null, Text("Zoe".into())],
        ],
    );
    check(
        "SELECT t.id,z.* FROM teams t LEFT JOIN people p ON t.id=p.team JOIN teams z ON z.id=t.code WHERE p.name IS NULL ORDER BY z.title,t.id DESC",
        &[],
        &["id", "title", "id", "code"],
        vec![
            vec![I(4), Text("Red".into()), I(1), Text("01".into())],
            vec![I(1), Text("Red".into()), I(1), Text("01".into())],
        ],
    );
    check(
        "SELECT COUNT(z.id) AS n FROM teams t LEFT JOIN people p ON t.id=p.team LEFT JOIN teams z ON z.id=p.id",
        &[],
        &["n"],
        vec![vec![I(2)]],
    );
}

#[test]
fn subqueries_respect_scope_null_membership_and_nested_windows() {
    check(
        "SELECT t.id FROM teams t WHERE t.code IN (SELECT p.team FROM people p WHERE p.id<t.id) ORDER BY t.id",
        &[],
        &["id"],
        vec![vec![I(1)], vec![I(4)]],
    );
    check(
        "SELECT id FROM teams WHERE id NOT IN (SELECT team FROM people)",
        &[],
        &["id"],
        vec![],
    );
    check(
        "SELECT COUNT(*) FROM people WHERE team NOT IN (SELECT id FROM teams LIMIT 0)",
        &[],
        &["COUNT(*)"],
        vec![vec![I(5)]],
    );
    check(
        "SELECT t.id FROM teams t WHERE NOT EXISTS (SELECT 1 FROM people p WHERE t.id=p.team AND p.name IS NOT NULL) ORDER BY t.id DESC",
        &[],
        &["id"],
        vec![vec![I(4)], vec![I(3)]],
    );
    check(
        "SELECT t.id FROM teams t WHERE EXISTS (SELECT * FROM people p WHERE p.team=t.id AND EXISTS (SELECT 1 FROM teams z WHERE z.id=p.id AND z.id=t.id))",
        &[],
        &["id"],
        vec![vec![I(1)]],
    );
    check(
        "SELECT t.title FROM teams t WHERE t.id IN (SELECT p.team FROM people p JOIN teams z ON z.id=p.team WHERE p.id>=?2 ORDER BY p.name DESC LIMIT ?1 OFFSET ?) AND t.id>=? ORDER BY t.id",
        &[I(1), I(-1), I(1), I(1)],
        &["title"],
        vec![vec![Text("Blue".into())]],
    );
    check(
        "SELECT p.id FROM people p LEFT JOIN teams t ON p.team=t.id WHERE NOT EXISTS (SELECT 1 FROM teams z WHERE z.id=t.id) ORDER BY p.id",
        &[],
        &["id"],
        vec![vec![I(4)], vec![I(5)]],
    );
}

#[test]
fn prepared_subqueries_rebind_and_borrow_across_three_tables() {
    let snapshot = fixture().snapshot();
    let mut image = Vec::new();
    export_sqlite(&snapshot, &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    let stmt = Statement::prepare("SELECT p.data,t.title,q.data FROM people p JOIN teams t ON p.team=t.id JOIN people q ON q.id=p.id WHERE t.id IN (SELECT id FROM teams WHERE id=?) ORDER BY p.id").unwrap();
    let mut prepared = stmt.prepare_sqlite(&mut reader, &mut [0; 512]).unwrap();
    for (key, title) in [(1, "Red"), (2, "Blue")] {
        let mut calls = 0;
        prepared
            .query(&[I(key)], &mut [0; 512], |row| {
                calls += 1;
                assert_eq!(row[1], Text(title.into()));
                assert_eq!(row[0], row[2]);
                Ok(ControlFlow::Break(()))
            })
            .unwrap();
        assert_eq!(calls, 1);
    }
    assert_eq!(
        prepared.query(&[I(1)], &mut [0; 512], |_| Err(Error::Closed)),
        Err(Error::Closed)
    );
    let original = &snapshot.get("people", -1).unwrap().unwrap()[3];
    let mut calls = 0;
    stmt.query_each(&snapshot, &[I(1)], |row| {
        calls += 1;
        assert!(std::ptr::eq(original, row.get(0).unwrap()));
        assert!(std::ptr::eq(original, row.get(2).unwrap()));
        assert_eq!(row.get(3), None);
        Ok(ControlFlow::Break(()))
    })
    .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(
        stmt.query_each(&snapshot, &[I(1)], |_| Err(Error::Closed)),
        Err(Error::Closed)
    );
}

#[test]
fn subqueries_see_staged_rows_and_track_phantoms() {
    let mut db = fixture();
    let sql = "SELECT t.id FROM teams t WHERE EXISTS (SELECT 1 FROM people p WHERE p.team=t.id AND p.id>5)";
    let mut reader = db.begin();
    assert_eq!(
        execute(&mut reader, sql),
        Output::Rows {
            columns: vec!["id".into()],
            rows: vec![]
        }
    );
    let mut writer = db.begin();
    execute(&mut writer, "INSERT INTO people VALUES (6,3,'Joe',NULL)");
    assert_eq!(
        execute(&mut writer, sql),
        Output::Rows {
            columns: vec!["id".into()],
            rows: vec![vec![I(3)]]
        }
    );
    db.commit(writer).unwrap();
    assert_eq!(db.commit(reader), Err(Error::Conflict));
}

#[test]
fn prepared_images_rebind_and_callbacks_stop() {
    let snapshot = fixture().snapshot();
    let mut image = Vec::new();
    export_sqlite(&snapshot, &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    let query = Statement::prepare("SELECT p.data, t.title, p.data FROM teams t JOIN people p ON t.id = p.team WHERE t.id >= ? ORDER BY t.id, p.id").unwrap();
    let mut prepared = query.prepare_sqlite(&mut reader, &mut [0; 512]).unwrap();
    assert_eq!(
        prepared.query(&[], &mut [], |_| unreachable!()),
        Err(Error::Bindings)
    );
    for (key, title) in [(1, "Red"), (2, "Blue")] {
        let mut calls = 0;
        prepared
            .query(&[I(key)], &mut [0; 512], |row| {
                calls += 1;
                assert_eq!(row[1], Text(title.into()));
                assert_eq!(row[0], row[2]);
                Ok(ControlFlow::Break(()))
            })
            .unwrap();
        assert_eq!(calls, 1);
    }
    assert_eq!(
        prepared.query(&[I(1)], &mut [0; 512], |_| Err(Error::Closed)),
        Err(Error::Closed)
    );
    let original = &snapshot.get("people", -1).unwrap().unwrap()[3];
    let mut calls = 0;
    query
        .query_each(&snapshot, &[I(1)], |row| {
            calls += 1;
            assert!(std::ptr::eq(row.get(0).unwrap(), original));
            assert!(std::ptr::eq(row.get(2).unwrap(), original));
            assert_eq!(row.get(3), None);
            Ok(ControlFlow::Break(()))
        })
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(
        query.query_each(&snapshot, &[I(1)], |_| Err(Error::Closed)),
        Err(Error::Closed)
    );
}

#[test]
fn transaction_tracks_missing_probes_range_phantoms_and_staged_rows() {
    let mut db = fixture();
    let probe = "SELECT t.id FROM people p LEFT JOIN teams t ON p.team = t.id WHERE p.id = 4";
    let mut point = db.begin();
    let mut range = db.begin();
    let mut unaffected = db.begin();
    assert_eq!(
        execute(&mut point, probe),
        Output::Rows {
            columns: vec!["id".into()],
            rows: vec![vec![Null]]
        }
    );
    execute(
        &mut range,
        "SELECT COUNT(*) FROM teams t JOIN people p ON p.team=t.id WHERE t.id=1",
    );
    execute(
        &mut unaffected,
        "SELECT t.title FROM people p JOIN teams t ON p.team=t.id WHERE p.id = 3",
    );
    let mut writer = db.begin();
    execute(&mut writer, "INSERT INTO teams VALUES ('New',99,NULL)");
    execute(&mut writer, "INSERT INTO people VALUES (6,1,'Alex',NULL)");
    assert_eq!(
        execute(&mut writer, probe),
        Output::Rows {
            columns: vec!["id".into()],
            rows: vec![vec![I(99)]]
        }
    );
    db.commit(writer).unwrap();
    assert_eq!(db.commit(point), Err(Error::Conflict));
    assert_eq!(db.commit(range), Err(Error::Conflict));
    db.commit(unaffected).unwrap();
}

#[test]
fn probes_resume_in_both_directions_and_group_duplicate_counts() {
    let mut db = fixture();
    let mut tx = db.begin();
    execute(
        &mut tx,
        "CREATE TABLE links (id INTEGER PRIMARY KEY, team INTEGER)",
    );
    for key in [i64::MIN].into_iter().chain(0..126).chain([i64::MAX]) {
        tx.insert("links", vec![I(key), I(1)]).unwrap();
    }
    db.commit(tx).unwrap();
    let snapshot = db.snapshot();
    let mut image = Vec::new();
    export_sqlite(&snapshot, &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    for (direction, end) in [("ASC", i64::MAX), ("DESC", i64::MIN)] {
        let query = Statement::prepare(&format!("SELECT l.id FROM links l JOIN teams t ON l.team=t.id ORDER BY l.id {direction} LIMIT -1 OFFSET 127")).unwrap();
        let expected = Output::Rows {
            columns: vec!["id".into()],
            rows: vec![vec![I(end)]],
        };
        assert_eq!(query.query(&snapshot, &[]).unwrap(), expected);
        assert_eq!(query.execute(&mut db.begin(), &[]).unwrap(), expected);
        let mut rows = Vec::new();
        query
            .query_sqlite(&mut reader, &[], &mut [0; 512], |row| {
                rows.push(row.to_vec());
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(rows, vec![vec![I(end)]]);
    }
    assert_eq!(
        execute(
            &mut db.begin(),
            "SELECT COUNT(*) FROM links a JOIN links b ON a.team=b.team"
        ),
        Output::Rows {
            columns: vec!["COUNT(*)".into()],
            rows: vec![vec![I(128 * 128)]],
        }
    );
}

#[test]
fn sqlite_break_skips_later_overflow_and_key_only_joins_skip_payloads() {
    let mut db = fixture();
    let mut tx = db.begin();
    tx.insert("people", vec![I(6), I(1), Null, Blob(vec![7; 8192])])
        .unwrap();
    db.commit(tx).unwrap();
    let mut image = Vec::new();
    export_sqlite(&db.snapshot(), &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    let query =
        Statement::prepare("SELECT p.data FROM people p JOIN teams t ON t.id=p.team ORDER BY p.id")
            .unwrap();
    let mut calls = 0;
    query
        .query_sqlite(&mut reader, &[], &mut [0; 512], |row| {
            calls += 1;
            assert_eq!(row, &[Blob(vec![1])]);
            Ok(ControlFlow::Break(()))
        })
        .unwrap();
    assert_eq!(calls, 1);
    let count =
        Statement::prepare("SELECT COUNT(*) FROM people p JOIN people q ON p.id=q.id").unwrap();
    let mut prepared = count.prepare_sqlite(&mut reader, &mut [0; 512]).unwrap();
    let mut rows = Vec::new();
    prepared
        .query(&[], &mut [], |row| {
            rows.push(row.to_vec());
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(rows, vec![vec![I(6)]]);
    for sql in [
        "SELECT COUNT(*) FROM people p WHERE EXISTS (SELECT * FROM people q WHERE q.id=p.id ORDER BY q.data)",
        "SELECT COUNT(*) FROM people p WHERE NOT EXISTS (SELECT 1 FROM people q WHERE q.data=p.id LIMIT 0)",
        "SELECT COUNT(*) FROM people p JOIN people q ON q.id=p.id JOIN people r ON q.id=r.id",
    ] {
        let stmt = Statement::prepare(sql).unwrap();
        let mut prepared = stmt.prepare_sqlite(&mut reader, &mut [0; 512]).unwrap();
        let mut rows = Vec::new();
        prepared
            .query(&[], &mut [], |row| {
                rows.push(row.to_vec());
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(rows, vec![vec![I(6)]], "{sql}");
    }
}

#[test]
fn left_join_applies_all_on_terms_before_where_and_aggregation() {
    check(
        "SELECT t.id,p.id FROM teams t LEFT JOIN people p ON p.id>? AND t.id=p.team AND p.name IS NOT NULL WHERE p.id IS NULL ORDER BY t.id",
        &[I(0)],
        &["id", "id"],
        vec![vec![I(1), Null], vec![I(3), Null], vec![I(4), Null]],
    );
    check(
        "SELECT t.id,COUNT(p.id) AS n FROM teams t LEFT JOIN people p ON t.id=p.team AND p.id<=? AND t.title<>? GROUP BY t.id ORDER BY t.id",
        &[I(3), Text("Blue".into())],
        &["id", "n"],
        vec![
            vec![I(1), I(2)],
            vec![I(2), I(0)],
            vec![I(3), I(0)],
            vec![I(4), I(0)],
        ],
    );
}

#[test]
fn using_projects_one_joined_column_and_preserves_qualified_stars() {
    check(
        "SELECT *,t.id AS left_id,p.id AS right_id FROM teams t FULL JOIN people p USING(id) WHERE id IN (SELECT q.id FROM people q WHERE q.id>=3) ORDER BY id",
        &[],
        &[
            "title", "id", "code", "team", "name", "data", "left_id", "right_id",
        ],
        vec![
            vec![
                Text("Gold".into()),
                I(3),
                Null,
                I(2),
                Text("Ada".into()),
                Null,
                I(3),
                I(3),
            ],
            vec![
                Text("Green".into()),
                I(4),
                Text("1".into()),
                I(99),
                Text("Tom".into()),
                Null,
                I(4),
                I(4),
            ],
            vec![
                Null,
                I(5),
                Null,
                Null,
                Text("May".into()),
                Blob(vec![1]),
                Null,
                I(5),
            ],
        ],
    );
    check(
        "SELECT t.*,p.*,id FROM teams t NATURAL RIGHT OUTER JOIN people p WHERE id=5",
        &[],
        &["title", "id", "code", "id", "team", "name", "data", "id"],
        vec![vec![
            Null,
            Null,
            Null,
            I(5),
            Null,
            Text("May".into()),
            Blob(vec![1]),
            I(5),
        ]],
    );
    check(
        "SELECT id,COUNT(t.id) AS left_rows,COUNT(p.id) AS right_rows FROM teams t FULL JOIN people p USING(id) GROUP BY id HAVING id>=? ORDER BY id",
        &[I(2)],
        &["id", "left_rows", "right_rows"],
        vec![
            vec![I(2), I(1), I(0)],
            vec![I(3), I(1), I(1)],
            vec![I(4), I(1), I(1)],
            vec![I(5), I(0), I(1)],
        ],
    );
}

#[test]
fn invalid_joins_fail_even_when_no_rows_are_requested() {
    let snapshot = fixture().snapshot();
    for sql in [
        "SELECT id FROM teams t JOIN people p ON t.id=p.team LIMIT 0",
        "SELECT x.id FROM teams t JOIN people p ON t.id=p.team",
        "SELECT * FROM teams t JOIN people p ON t.id=p.team AND p.unknown>0 LIMIT 0",
        "SELECT * FROM teams t JOIN people t ON t.id=t.team",
        "SELECT * FROM teams t JOIN people p ON p.team=t.id WHERE missing IS NULL",
        "SELECT * FROM teams t JOIN people p ON p.team=t.id ORDER BY id",
        "SELECT t.id FROM teams t JOIN people p ON p.team=t.id JOIN teams x ON p.id=t.id AND id=2 LIMIT 0",
        "SELECT * FROM teams t JOIN people p ON z.id=p.team JOIN teams z ON z.id=t.id",
        "SELECT * FROM teams t WHERE t.id IN (SELECT id, team FROM people) LIMIT 0",
        "SELECT * FROM teams t WHERE EXISTS (SELECT 1 FROM people p WHERE t.missing=p.id) LIMIT 0",
        "SELECT * FROM teams t WHERE NOT EXISTS (SELECT 1 FROM people t WHERE t.title='Red')",
        "SELECT * FROM teams t FULL JOIN people p USING(missing) LIMIT 0",
        "SELECT * FROM teams t RIGHT JOIN people p USING(rowid)",
        "SELECT * FROM teams t CROSS JOIN people p FULL JOIN teams z USING(id)",
        "SELECT team FROM people p NATURAL JOIN people q JOIN people r ON r.id=p.id LIMIT 0",
        "SELECT t.id FROM teams t WHERE t.id>=1 OR EXISTS (SELECT 1 FROM people p WHERE p.missing=t.id) LIMIT 0",
    ] {
        assert!(
            Statement::prepare(sql)
                .unwrap()
                .query(&snapshot, &[])
                .is_err(),
            "{sql}"
        );
    }
    for sql in [
        "SELECT * FROM teams t NATURAL RIGHT JOIN people p ON p.id=t.id",
        "SELECT * FROM teams t JOIN people p ON p.team<t.id AND",
        "SELECT * FROM teams t FULL JOIN people p USING()",
        "SELECT * FROM teams t JOIN people p ON p.team=t.id JOIN teams z ON z.id>",
        "SELECT * FROM teams WHERE id IN (1, 2,)",
        "SELECT * FROM teams WHERE (id=1 OR id=2 AND)",
        "SELECT * FROM teams WHERE EXISTS (SELECT 1 FROM people",
    ] {
        assert!(Statement::prepare(sql).is_err(), "{sql}");
    }
}

#[test]
fn stock_without_rowid_inputs_use_physical_primary_key_order() {
    let Some(sqlite) = std::env::var_os("KRYLITE_SQLITE3") else {
        return;
    };
    let queries = [
        "SELECT k.id,t.id FROM keyed k JOIN tags t ON t.id=k.id ORDER BY k.id",
        "SELECT t.id,k.id FROM tags t LEFT JOIN keyed k ON k.code=t.code ORDER BY t.id,k.id",
        "SELECT t.id,k.id,u.id FROM tags t LEFT JOIN keyed k ON k.code=t.code LEFT JOIN tags u ON u.id=k.id ORDER BY t.id,k.id",
        "SELECT k.id FROM keyed k WHERE k.code IN (SELECT code FROM tags WHERE id=1) AND EXISTS (SELECT 1 FROM keyed j WHERE j.id=k.id) ORDER BY k.id",
        "SELECT id,e.id,t.id FROM empty e RIGHT JOIN tags t USING(id) ORDER BY id",
        "SELECT id,k.id,e.id FROM keyed k FULL JOIN empty e USING(id) ORDER BY id",
        "SELECT code,t.id,n.id FROM tags t FULL JOIN numeric_tags n USING(code) ORDER BY code",
        "SELECT code,t.id,n.id FROM tags t FULL JOIN numeric_tags n USING(code) WHERE code=9 ORDER BY code",
        "SELECT code,t.id,n.id FROM tags t RIGHT JOIN numeric_tags n USING(code) WHERE code='9' ORDER BY code",
        "SELECT code,t.id,n.id FROM tags t FULL JOIN numeric_tags n USING(code) WHERE code='9'",
        "SELECT code,t.id,n.id FROM tags t FULL JOIN numeric_tags n USING(code) WHERE code IN ('9','01') ORDER BY code",
        "SELECT code,n.id,t.id FROM numeric_tags n FULL JOIN tags t USING(code) WHERE code='02'",
        "SELECT code,COUNT(*) FROM tags t FULL JOIN numeric_tags n USING(code) GROUP BY code HAVING code='9'",
        "SELECT id FROM empty e FULL JOIN empty f USING(id)",
    ];
    let path = format!(
        "krylite-joins-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    // Older SQLite releases assign no affinity to the merged FULL JOIN column.
    // Make the modern TEXT comparison explicit in the reference predicates.
    let reference_queries = queries.map(|sql| {
        if sql.contains("tags t FULL JOIN numeric_tags n USING(code)") {
            sql.replace("WHERE code", "WHERE CAST(code AS TEXT)")
                .replace("HAVING code", "HAVING CAST(code AS TEXT)")
        } else {
            sql.to_owned()
        }
    });
    let sql = format!("PRAGMA page_size=512;
        CREATE TABLE keyed(label TEXT, code TEXT, id INTEGER, PRIMARY KEY(code,id DESC)) WITHOUT ROWID;
        INSERT INTO keyed VALUES ('one','01',1),('two','01',2),('three','02',3);
        CREATE TABLE tags (id INTEGER PRIMARY KEY, code TEXT);
        CREATE TABLE empty (id INTEGER PRIMARY KEY) WITHOUT ROWID;
        CREATE TABLE numeric_tags (id INTEGER PRIMARY KEY, code NUMERIC);
        INSERT INTO tags VALUES (1,'01'),(2,'02'),(3,'03');
        INSERT INTO numeric_tags VALUES (11,1),(19,9);
        VACUUM INTO '{path}'; {};", reference_queries.join(";SELECT '---';"));
    let reference = Command::new(sqlite)
        .args([
            "-batch",
            "-bail",
            "-noheader",
            "-nullvalue",
            "NULL",
            ":memory:",
            &sql,
        ])
        .output()
        .unwrap();
    let image = std::fs::read(&path);
    if image.is_ok() {
        std::fs::remove_file(&path).unwrap();
    }
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let image = image.unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    let reference = String::from_utf8(reference.stdout)
        .unwrap()
        .replace("\r\n", "\n");
    let expected: Vec<_> = reference.split("---\n").collect();
    assert_eq!(expected.len(), queries.len());
    for (sql, expected) in queries.into_iter().zip(expected) {
        let mut actual = Vec::new();
        Statement::prepare(sql)
            .unwrap()
            .query_sqlite(&mut reader, &[], &mut [0; 1024], |row| {
                actual.push(render(row));
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(actual.join("\n"), expected.trim_end_matches('\n'), "{sql}");
    }
    let invalid =
        Statement::prepare("SELECT k.rowid FROM keyed k JOIN tags t ON t.id=k.id").unwrap();
    assert_eq!(
        invalid.query_sqlite(&mut reader, &[], &mut [0; 1024], |_| unreachable!()),
        Err(Error::NoSuchColumn)
    );
}

fn render(row: &[Value]) -> String {
    row.iter()
        .map(|value| match value {
            Null => "NULL".into(),
            I(n) => n.to_string(),
            Text(t) => t.clone(),
            _ => unreachable!(),
        })
        .collect::<Vec<_>>()
        .join("|")
}

#[test]
fn sqlite_differential_join_affinity_and_nulls() {
    let Some(sqlite) = std::env::var_os("KRYLITE_SQLITE3") else {
        return;
    };
    let snapshot = fixture().snapshot();
    let queries = [
        "SELECT t.id, p.id FROM teams t LEFT JOIN people p ON t.code=p.team ORDER BY t.id,p.id",
        "SELECT t.id,p.id FROM teams t JOIN people p ON p.team=p.id ORDER BY t.id,p.id",
        "SELECT t.id,p.id,x.id FROM teams t JOIN people p ON p.team=t.id JOIN teams x ON p.id=t.id ORDER BY t.id,p.id,x.id",
        "SELECT t.id,p.id FROM teams t JOIN people p ON p.team<t.id ORDER BY t.id,p.id DESC",
        "SELECT t.id,p.id,z.id FROM teams t JOIN people p ON p.team=t.id JOIN teams z ON z.id>p.id ORDER BY t.id,p.id,z.id",
        "SELECT t.id,p.id FROM teams t LEFT JOIN people p ON p.team<t.id AND p.name IS NULL ORDER BY t.id,p.id",
        "SELECT t.id,p.id FROM teams t CROSS JOIN people p WHERE t.id<=2 ORDER BY t.id,p.id LIMIT 7 OFFSET 2",
        "SELECT t.id,p.id FROM teams t LEFT JOIN people p ON p.team=t.code AND p.id=t.id AND t.id>1 WHERE p.id IS NULL ORDER BY t.id",
        "SELECT t.id,p.id FROM teams t LEFT JOIN people p ON p.team=t.id AND EXISTS (SELECT 1 FROM teams z WHERE z.id=p.id AND z.code=t.code) WHERE t.id IN (SELECT q.id FROM teams q) ORDER BY t.id,p.id",
        "SELECT t.id FROM teams t WHERE EXISTS (SELECT 1 FROM people p JOIN teams z ON z.id=p.team AND z.id=t.id AND p.id>=t.id) ORDER BY t.id",
        "SELECT p.id,t.title FROM people p LEFT JOIN teams t ON t.id=p.team WHERE p.id<>1 ORDER BY t.title DESC,p.id",
        "SELECT COUNT(p.name) FROM teams t LEFT JOIN people p ON p.team=t.id WHERE t.id>=1",
        "SELECT t.id,p.id FROM teams t JOIN people p ON p.team=t.id WHERE p.name IS NOT NULL ORDER BY p.name LIMIT 1 OFFSET 1",
        "SELECT t.id,p.id,z.id FROM teams t LEFT JOIN people p ON t.id=p.team LEFT JOIN teams z ON z.id=p.id WHERE z.id IS NULL ORDER BY t.id,p.id",
        "SELECT t.id,p.id,z.id FROM teams t LEFT JOIN people p ON t.id=p.team JOIN teams z ON z.id=t.code ORDER BY t.id,p.id",
        "SELECT t.id,p.id,z.id,q.name FROM teams t JOIN people p ON p.team=t.code LEFT JOIN teams z ON z.id=p.id LEFT JOIN people q ON q.team=t.id ORDER BY t.id DESC,p.id,q.id",
        "SELECT COUNT(q.name) FROM teams t JOIN people p ON t.id=p.team LEFT JOIN people q ON p.team=q.team",
        "SELECT id FROM teams WHERE code IN (SELECT team FROM people) ORDER BY id",
        "SELECT id FROM teams WHERE code NOT IN (SELECT team FROM people) ORDER BY id",
        "SELECT p.id FROM people p WHERE p.team NOT IN (SELECT q.team FROM people q WHERE q.id<p.id) ORDER BY p.id",
        "SELECT p.id FROM people p WHERE p.team NOT IN (SELECT q.team FROM people q WHERE q.id>p.id) ORDER BY p.id",
        "SELECT p.id FROM people p WHERE p.team NOT IN (SELECT id FROM teams LIMIT 0) ORDER BY p.id",
        "SELECT p.id FROM people p WHERE p.data IN (SELECT q.data FROM people q WHERE q.id<1) ORDER BY p.id",
        "SELECT t.id FROM teams t WHERE EXISTS (SELECT NULL FROM people p WHERE t.id=p.team LIMIT 1 OFFSET 1) ORDER BY t.id",
        "SELECT t.id FROM teams t WHERE NOT EXISTS (SELECT 1 FROM people p JOIN teams z ON z.id=p.team WHERE p.team=t.id AND z.id=t.id) ORDER BY t.id",
        "SELECT t.id FROM teams t WHERE t.id IN (SELECT COUNT(*) FROM people p WHERE p.team=t.id) ORDER BY t.id",
        "SELECT t.id FROM teams t WHERE EXISTS (SELECT count(*) FROM people p WHERE p.team=t.id) ORDER BY t.id",
        "SELECT t.id FROM teams t WHERE t.id IN (SELECT p.team FROM people p WHERE p.id<t.id ORDER BY p.id DESC LIMIT 1) ORDER BY t.id",
        "SELECT t.id,p.id FROM teams t LEFT JOIN people p ON t.id=p.team WHERE EXISTS (SELECT 1 FROM teams z WHERE z.id=t.id AND p.id IS NULL) ORDER BY t.id",
        "SELECT t.id FROM teams t WHERE EXISTS (SELECT 1 FROM people p WHERE p.team=t.id AND EXISTS (SELECT 1 FROM teams z WHERE z.id=p.id AND z.id=t.id)) ORDER BY t.id",
        "SELECT t.id FROM teams t WHERE t.id IN (SELECT p.team FROM people p JOIN teams x ON x.id=p.team JOIN people q ON p.data=q.data WHERE q.name IS NOT NULL ORDER BY p.id LIMIT 3) AND NOT EXISTS (SELECT 1 FROM people p WHERE p.team=t.id AND p.name IS NULL) ORDER BY t.id",
        "SELECT t.id,p.id FROM teams t RIGHT JOIN people p ON t.id=p.team ORDER BY t.id,p.id",
        "SELECT t.id,p.id FROM teams t FULL JOIN people p ON t.id=p.team AND p.name IS NOT NULL ORDER BY t.id,p.id",
        "SELECT t.id,p.id FROM teams t FULL JOIN people p ON t.id<p.team ORDER BY t.id,p.id LIMIT 6 OFFSET 2",
        "SELECT t.id,p.id FROM teams t FULL JOIN people p ON t.code=p.team WHERE t.code IS NULL ORDER BY t.id,p.id",
        "SELECT t.id,p.id FROM teams t RIGHT JOIN people p ON t.id=p.team WHERE t.id IS NULL ORDER BY p.id",
        "SELECT t.id,p.id FROM teams t FULL JOIN people p ON t.id=p.team WHERE p.id IS NULL ORDER BY t.id",
        "SELECT t.id,p.id FROM teams t FULL JOIN people p ON t.id=p.team AND p.id>100 ORDER BY t.id,p.id",
        "SELECT id,t.id,p.id FROM teams t FULL JOIN people p USING(id) ORDER BY id",
        "SELECT title,id,team FROM teams NATURAL RIGHT JOIN people WHERE id>0 ORDER BY id",
        "SELECT title,id,team,name FROM teams NATURAL LEFT JOIN people ORDER BY id",
        "SELECT p.id,q.id,team FROM people p FULL JOIN people q USING(team) ORDER BY p.id,q.id",
        "SELECT p.id,q.id,team FROM people p LEFT JOIN people q USING(team,name) ORDER BY p.id,q.id",
        "SELECT t.title,id,p.name,z.id FROM teams t FULL JOIN people p USING(id) FULL JOIN teams z USING(id) ORDER BY id",
        "SELECT id,t.id,p.id,z.id FROM teams t FULL JOIN people p USING(id) JOIN people z USING(id) ORDER BY id",
        "SELECT t.id,p.id,z.id FROM teams t FULL JOIN people p ON t.id=p.team RIGHT JOIN teams z ON p.team=z.id ORDER BY t.id,p.id,z.id",
        "SELECT COUNT(p.id) FROM teams t FULL JOIN people p ON t.id=p.team WHERE t.id IS NULL",
        "SELECT id,COUNT(t.id),COUNT(p.id) FROM teams t FULL JOIN people p USING(id) GROUP BY id HAVING id>=1 ORDER BY id",
        "SELECT z.id FROM teams z WHERE EXISTS (SELECT 1 FROM teams t FULL JOIN people p USING(id) WHERE id=z.id AND p.id IS NULL) ORDER BY z.id",
        "SELECT z.id FROM teams z WHERE EXISTS (SELECT 1 FROM teams t RIGHT JOIN people p ON t.id=p.team WHERE t.id=z.id) ORDER BY z.id",
        "SELECT id FROM teams t FULL JOIN people p USING(id) WHERE id IN (SELECT z.id FROM people z WHERE z.id>0) ORDER BY id",
        "SELECT t.id,p.id FROM teams t FULL JOIN people p ON t.id=p.team AND EXISTS (SELECT 1 FROM teams z WHERE z.id=t.id AND z.id=p.id) ORDER BY t.id,p.id",
        "SELECT p.id FROM people p WHERE p.id=4 OR p.id>=1 AND p.name IS NULL ORDER BY p.id",
        "SELECT p.id FROM people p WHERE (p.id=1 OR p.id=4) AND p.name IS NULL ORDER BY p.id",
        "SELECT t.id,p.id FROM teams t FULL JOIN people p ON t.id=p.team OR (t.id=p.id AND p.name IS NOT NULL) WHERE t.id IS NULL OR p.id IS NULL ORDER BY t.id,p.id",
        "SELECT t.id FROM teams t WHERE EXISTS (SELECT 1 FROM people p WHERE p.team=t.id OR (p.id=t.id AND p.name IS NULL)) OR t.id=4 ORDER BY t.id",
        "SELECT p.id FROM people p WHERE p.team IN ('01', NULL) OR p.name IN ('May') ORDER BY p.id",
        "SELECT p.id FROM people p WHERE p.team NOT IN (1, NULL) OR p.team NOT IN () ORDER BY p.id",
        "SELECT p.id FROM people p WHERE p.team IN () OR p.team NOT IN (1, NULL) ORDER BY p.id",
    ];
    let sql = format!("{};{};", SEED.join(";"), queries.join(";SELECT '---';"));
    let reference = Command::new(sqlite)
        .args([
            "-batch",
            "-bail",
            "-noheader",
            "-nullvalue",
            "NULL",
            ":memory:",
            &sql,
        ])
        .output()
        .unwrap();
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let mut image = Vec::new();
    export_sqlite(&snapshot, &mut image, 512).unwrap();
    let mut reader = SqliteReader::open(image.as_slice(), [0; 512]).unwrap();
    let mut actual = Vec::new();
    for (index, sql) in queries.into_iter().enumerate() {
        if index != 0 {
            actual.push("---".into());
        }
        let stmt = Statement::prepare(sql).unwrap();
        let Output::Rows { rows, .. } = stmt.query(&snapshot, &[]).unwrap() else {
            unreachable!()
        };
        let mut sqlite_rows = Vec::new();
        stmt.query_sqlite(&mut reader, &[], &mut [0; 1024], |row| {
            sqlite_rows.push(row.to_vec());
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
        assert_eq!(sqlite_rows, rows, "{sql}");
        actual.extend(rows.iter().map(|row| render(row)));
    }
    assert_eq!(
        actual.join("\n"),
        String::from_utf8(reference.stdout)
            .unwrap()
            .trim_end()
            .replace("\r\n", "\n")
    );
}
