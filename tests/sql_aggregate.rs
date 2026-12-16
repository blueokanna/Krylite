use krylite::Value::{Blob, Integer as I, Null, Real as R, Text};
use krylite::sqlite::{SqliteReader, export_sqlite};
use krylite::{Config, Database, Error, MemoryStorage, Output, Statement, Value};
use std::ops::ControlFlow;
use std::process::Command;

const CREATE: &str = "CREATE TABLE scores(id INTEGER PRIMARY KEY, team TEXT, n BLOB, tag TEXT)";
const SEED: &str = "INSERT INTO scores VALUES (-2,'b',3,'x'),(0,NULL,NULL,'z'),(1,'a',2,'x'),(2,'a',2.0,'x'),(3,'b',-1,'y'),(4,'a',NULL,'y'),(5,'c',NULL,'x'),(6,NULL,5,'x'),(7,'a',7,'y')";

fn database(seed: &str) -> Database<MemoryStorage> {
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    for sql in [CREATE, seed] {
        if !sql.is_empty() {
            Statement::prepare(sql)
                .unwrap()
                .execute(&mut tx, &[])
                .unwrap();
        }
    }
    db.commit(tx).unwrap();
    db
}

fn image(db: &Database<MemoryStorage>) -> Vec<u8> {
    let mut bytes = Vec::new();
    export_sqlite(&db.snapshot(), &mut bytes, 512).unwrap();
    bytes
}

fn query_image(
    bytes: &[u8],
    statement: &Statement,
    parameters: &[Value],
) -> krylite::Result<Output> {
    let mut reader = SqliteReader::open(bytes, [0; 512])?;
    let mut rows = Vec::new();
    let columns = statement.query_sqlite(&mut reader, parameters, &mut [0; 2048], |row| {
        rows.push(row.to_vec());
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(Output::Rows { columns, rows })
}

fn check(seed: &str, sql: &str, parameters: &[Value], names: &[&str], rows: Vec<Vec<Value>>) {
    let db = database(seed);
    let statement = Statement::prepare(sql).unwrap();
    assert_eq!(statement.parameter_count(), parameters.len());
    let mut streamed = Vec::new();
    statement
        .query_each(&db.snapshot(), parameters, |row| {
            assert!(row.get(names.len()).is_none());
            streamed.push(row.values().cloned().collect::<Vec<_>>());
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(streamed, rows, "{sql}");
    let expected = Output::Rows {
        columns: names.iter().map(|s| s.to_string()).collect(),
        rows,
    };
    assert_eq!(
        statement.query(&db.snapshot(), parameters).unwrap(),
        expected,
        "{sql}"
    );
    assert_eq!(
        statement.execute(&mut db.begin(), parameters).unwrap(),
        expected,
        "{sql}"
    );
    assert_eq!(
        query_image(&image(&db), &statement, parameters).unwrap(),
        expected,
        "{sql}"
    );
}

#[test]
fn empty_inputs_nulls_and_multiple_counts() {
    let sql = "SELECT SUM(n), AVG(n), MIN(n), MAX(n), TOTAL(n), COUNT(n), COUNT(*) FROM scores";
    let names = [
        "SUM(n)", "AVG(n)", "MIN(n)", "MAX(n)", "TOTAL(n)", "COUNT(n)", "COUNT(*)",
    ];
    for (seed, tail, count) in [
        ("", "", 0),
        (SEED, " WHERE id>100", 0),
        (SEED, " WHERE n IS NULL", 3),
    ] {
        check(
            seed,
            &format!("{sql}{tail}"),
            &[],
            &names,
            vec![vec![Null, Null, Null, Null, R(0.0), I(0), I(count)]],
        );
    }
    check(
        SEED,
        "SELECT COUNT(*), COUNT(n), COUNT(team) nt FROM scores",
        &[],
        &["COUNT(*)", "COUNT(n)", "nt"],
        vec![vec![I(9), I(6), I(7)]],
    );
    check(
        "",
        "SELECT team, COUNT(*) AS n FROM scores GROUP BY team",
        &[],
        &["team", "n"],
        vec![],
    );
    check(
        "",
        "SELECT COUNT(*) c FROM scores HAVING c = 0",
        &[],
        &["c"],
        vec![vec![I(0)]],
    );
    check(
        "",
        "SELECT SUM(n) AS s FROM scores HAVING s IS NOT NULL",
        &[],
        &["s"],
        vec![],
    );
    check(
        SEED,
        "SELECT AVG(n) a FROM scores LIMIT 1 OFFSET 1",
        &[],
        &["a"],
        vec![],
    );
}

#[test]
fn grouped_aliases_filters_parameters_and_paging() {
    check(
        SEED,
        "SELECT s.team AS grp, SUM(s.n) score, COUNT(*) AS c FROM scores AS s WHERE s.id>=?2 GROUP BY grp HAVING COUNT(*)>=? AND score>=?4 ORDER BY score DESC, 1 LIMIT ?1 OFFSET ?",
        &[I(2), I(-2), I(2), I(1), I(1)],
        &["grp", "score", "c"],
        vec![vec![Null, I(5), I(2)], vec![Text("b".into()), I(2), I(2)]],
    );
    check(
        SEED,
        "SELECT team, tag FROM scores GROUP BY 1,tag HAVING MAX(n) IS NOT NULL ORDER BY SUM(n) DESC,team LIMIT 1,2",
        &[],
        &["team", "tag"],
        vec![
            vec![Null, Text("x".into())],
            vec![Text("a".into()), Text("x".into())],
        ],
    );
    check(
        SEED,
        "SELECT COUNT(?2) c, SUM(?) s, TOTAL(?1) t, MIN(?4) m FROM scores WHERE id >= ?5",
        &[Text("4.25units".into()), Null, I(3), Blob(vec![1, 2]), I(6)],
        &["c", "s", "t", "m"],
        vec![vec![I(0), I(6), R(8.5), Blob(vec![1, 2])]],
    );
    check(
        SEED,
        "SELECT team, sum(n) s FROM scores GROUP BY team HAVING s > '0'",
        &[],
        &["team", "s"],
        vec![],
    );
}

#[test]
fn numeric_prefixes_distinct_and_storage_class_order() {
    let seed = "INSERT INTO scores VALUES(1,'a',1,'x'),(2,'a',1.0,'x'),(3,'a',' 2 ','x'),(4,'a','3e1more','x'),(5,'a','bad','x'),(6,'a',x'342e35ff','x'),(7,'a',NULL,'x')";
    check(
        seed,
        "SELECT SUM(n), AVG(n), TOTAL(n), MIN(n), MAX(n), COUNT(DISTINCT n), SUM(DISTINCT n) FROM scores",
        &[],
        &[
            "SUM(n)",
            "AVG(n)",
            "TOTAL(n)",
            "MIN(n)",
            "MAX(n)",
            "COUNT(DISTINCT n)",
            "SUM(DISTINCT n)",
        ],
        vec![vec![
            R(38.5),
            R(38.5 / 6.0),
            R(38.5),
            I(1),
            Blob(vec![52, 46, 53, 255]),
            I(5),
            R(37.5),
        ]],
    );
    check(
        seed,
        "SELECT n, COUNT(*) c FROM scores GROUP BY n ORDER BY n NULLS LAST LIMIT 2",
        &[],
        &["n", "c"],
        vec![vec![I(1), I(2)], vec![Text(" 2 ".into()), I(1)]],
    );
}

#[test]
fn sum_overflow_is_deferred_and_total_and_average_stay_real() {
    let seed = "INSERT INTO scores VALUES(1,'a',9223372036854775807,'a'),(2,'a',1,'b'),(3,'a',-9223372036854775808,'c'),(4,'a',0.0,'d')";
    let db = database(seed);
    let stmt = Statement::prepare("SELECT SUM(n) FROM scores WHERE id<=3").unwrap();
    assert_eq!(stmt.query(&db.snapshot(), &[]), Err(Error::InvalidValue));
    assert_eq!(
        query_image(&image(&db), &stmt, &[]),
        Err(Error::InvalidValue)
    );
    check(
        seed,
        "SELECT AVG(n), TOTAL(n) FROM scores WHERE id<=3",
        &[],
        &["AVG(n)", "TOTAL(n)"],
        vec![vec![R(0.0), R(0.0)]],
    );
    check(
        seed,
        "SELECT SUM(n) FROM scores",
        &[],
        &["SUM(n)"],
        vec![vec![R(0.0)]],
    );
    check(
        seed,
        "SELECT SUM(n) FROM scores WHERE id<=3 LIMIT 0",
        &[],
        &["SUM(n)"],
        vec![],
    );
    check(
        "INSERT INTO scores VALUES(1,'a',1e16,'x'),(2,'a',1,'x'),(3,'a',-1e16,'x')",
        "SELECT SUM(n), TOTAL(n) FROM scores",
        &[],
        &["SUM(n)", "TOTAL(n)"],
        vec![vec![R(1.0), R(1.0)]],
    );
}

#[test]
fn early_group_exit_does_not_finalize_an_unvisited_sum() {
    let seed =
        "INSERT INTO scores VALUES(1,'a',1,'x'),(2,'b',9223372036854775807,'x'),(3,'b',1,'y')";
    for tail in ["LIMIT 1", "ORDER BY team LIMIT 1", "HAVING team='a'"] {
        check(
            seed,
            &format!("SELECT team,SUM(n) s FROM scores GROUP BY team {tail}"),
            &[],
            &["team", "s"],
            vec![vec![Text("a".into()), I(1)]],
        );
    }
    let db = database(seed);
    check(
        "INSERT INTO scores VALUES(1,'a',9223372036854775807,'x'),(2,'a',1,'x'),(3,'b',73,'y')",
        "SELECT team,SUM(n) s FROM scores GROUP BY team ORDER BY 1 DESC LIMIT 1",
        &[],
        &["team", "s"],
        vec![vec![Text("b".into()), I(73)]],
    );
    let stmt = Statement::prepare("SELECT team,SUM(n) FROM scores GROUP BY team").unwrap();
    let mut calls = 0;
    stmt.query_each(&db.snapshot(), &[], |_| {
        calls += 1;
        Ok(ControlFlow::Break(()))
    })
    .unwrap();
    assert_eq!(calls, 1);
    let stmt =
        Statement::prepare("SELECT team,SUM(n) s FROM scores GROUP BY team ORDER BY s LIMIT 1")
            .unwrap();
    assert_eq!(stmt.query(&db.snapshot(), &[]), Err(Error::InvalidValue));
}

#[test]
fn ranking_peers_and_aggregate_windows_before_final_order() {
    check(
        SEED,
        "SELECT id, ROW_NUMBER() OVER(PARTITION BY team ORDER BY n DESC) rn, RANK() OVER(PARTITION BY team ORDER BY n DESC) r, DENSE_RANK() OVER(PARTITION BY team ORDER BY n DESC) d, SUM(n) OVER(PARTITION BY team ORDER BY n DESC) s FROM scores WHERE team=? ORDER BY id LIMIT ?",
        &[Text("a".into()), I(3)],
        &["id", "rn", "r", "d", "s"],
        vec![
            vec![I(1), I(2), I(2), I(2), R(11.0)],
            vec![I(2), I(3), I(2), I(2), R(11.0)],
            vec![I(4), I(4), I(4), I(3), R(11.0)],
        ],
    );
    check(
        SEED,
        "SELECT team, SUM(n) AS s, RANK() OVER(ORDER BY SUM(n) DESC) r FROM scores GROUP BY team HAVING count(n)>0 ORDER BY r DESC LIMIT 2",
        &[],
        &["team", "s", "r"],
        vec![vec![Text("b".into()), I(2), I(3)], vec![Null, I(5), I(2)]],
    );
    check(
        "",
        "SELECT ROW_NUMBER() OVER() rn FROM scores",
        &[],
        &["rn"],
        vec![],
    );
}

#[test]
fn errors_bind_before_scanning_and_visitors_stop() {
    let db = database(SEED);
    let bytes = image(&db);
    for sql in [
        "SELECT sum(missing) FROM scores LIMIT 0",
        "SELECT team, sum(n) FROM scores GROUP BY team HAVING max(bad)>0 LIMIT 0",
        "SELECT team, sum(n) FROM scores GROUP BY team HAVING count(*)>count(bad) LIMIT 0",
        "SELECT count(*) FROM scores GROUP BY missing LIMIT 0",
        "SELECT rank() over(partition by bad order by n) FROM scores LIMIT 0",
        "SELECT row_number() over(order by n) FROM scores ORDER BY missing LIMIT 0",
        "SELECT sum(x.n) FROM scores y WHERE id=900",
    ] {
        let stmt = Statement::prepare(sql).unwrap();
        assert_eq!(
            stmt.query(&db.snapshot(), &[]),
            Err(Error::NoSuchColumn),
            "{sql}"
        );
        assert_eq!(
            query_image(&bytes, &stmt, &[]),
            Err(Error::NoSuchColumn),
            "{sql}"
        );
    }
    for sql in [
        "SELECT SUM(*) FROM scores",
        "SELECT AVG() FROM scores",
        "SELECT SUM(MIN(n)) FROM scores",
        "SELECT rank(1) over() FROM scores",
        "SELECT count(distinct n) over() FROM scores",
        "SELECT SUM(n) FROM scores; DELETE FROM scores",
        "SELECT sum(n) FROM scores HAVING sum(n)>?0",
    ] {
        assert!(Statement::prepare(sql).is_err(), "{sql}");
    }
    for sql in [
        "SELECT team, SUM(n) FROM scores",
        "SELECT COUNT(*) AS c FROM scores GROUP BY c",
        "SELECT rank() over() r FROM scores GROUP BY team HAVING r>1",
    ] {
        assert_eq!(
            Statement::prepare(sql).unwrap().query(&db.snapshot(), &[]),
            Err(Error::Unsupported),
            "{sql}"
        );
    }
    let stmt = Statement::prepare(
        "SELECT team, COUNT(*) c FROM scores GROUP BY team HAVING c>=? ORDER BY c DESC LIMIT ?",
    )
    .unwrap();
    assert_eq!(stmt.query(&db.snapshot(), &[I(1)]), Err(Error::Bindings));
    assert_eq!(
        stmt.query(&db.snapshot(), &[I(1), R(1.5)]),
        Err(Error::InvalidValue)
    );
    let mut calls = 0;
    stmt.query_each(&db.snapshot(), &[I(1), I(-1)], |row| {
        calls += 1;
        assert_eq!(row.get(1), Some(&I(4)));
        Ok(ControlFlow::Break(()))
    })
    .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(
        stmt.query_each(&db.snapshot(), &[I(1), I(2)], |_| Err(Error::Busy)),
        Err(Error::Busy)
    );
    let mut reader = SqliteReader::open(bytes.as_slice(), [0; 512]).unwrap();
    let mut prepared = stmt.prepare_sqlite(&mut reader, &mut [0; 1024]).unwrap();
    assert_eq!(
        prepared.query(&[], &mut [], |_| unreachable!()),
        Err(Error::Bindings)
    );
    for minimum in [1, 3, 5, 1] {
        let mut rows = 0;
        prepared
            .query(&[I(minimum), I(-1)], &mut [0; 1024], |_| {
                rows += 1;
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(
            rows,
            match minimum {
                1 => 4,
                3 => 1,
                _ => 0,
            }
        );
    }
    assert_eq!(
        prepared.query(&[I(1), I(-1)], &mut [0; 1024], |_| Err(Error::Busy)),
        Err(Error::Busy)
    );
}

#[test]
fn joined_groups_bind_aliases_validate_ambiguity_and_filter_before_limit() {
    check(
        SEED,
        "SELECT a.team AS name, COUNT(*) AS num, COUNT(b.id) AS matches FROM scores a LEFT JOIN scores b ON a.team=b.team WHERE a.id>=? GROUP BY a.team HAVING num>=? ORDER BY num DESC,name LIMIT ? OFFSET ?",
        &[I(0), I(2), I(1), I(1)],
        &["name", "num", "matches"],
        vec![vec![Null, I(2), I(0)]],
    );
    let db = database(SEED);
    let bytes = image(&db);
    for sql in [
        "SELECT SUM(id) FROM scores a JOIN scores b ON a.id=b.id LIMIT 0",
        "SELECT COUNT(*) AS n FROM scores a JOIN scores b ON a.id=b.id HAVING n>1",
    ] {
        let stmt = Statement::prepare(sql).unwrap();
        assert_eq!(stmt.query(&db.snapshot(), &[]), Err(Error::InvalidSchema));
        assert_eq!(query_image(&bytes, &stmt, &[]), Err(Error::InvalidSchema));
    }
}

#[test]
fn prepared_rowid_only_and_transaction_range_tracking() {
    let mut db = database(SEED);
    let bytes = image(&db);
    let mut reader = SqliteReader::open(bytes.as_slice(), [0; 512]).unwrap();
    let statement =
        Statement::prepare("SELECT sum(rowid), max(id), count(*) FROM scores WHERE id>=? AND id<?")
            .unwrap();
    let mut prepared = statement
        .prepare_sqlite(&mut reader, &mut [0; 1024])
        .unwrap();
    let mut result = Vec::new();
    prepared
        .query(&[I(1), I(4)], &mut [], |row| {
            result.push(row.to_vec());
            Ok(ControlFlow::Break(()))
        })
        .unwrap();
    assert_eq!(result, vec![vec![I(6), I(3), I(3)]]);
    let mut read = db.begin();
    statement.execute(&mut read, &[I(1), I(4)]).unwrap();
    let mut writer = db.begin();
    writer.delete("scores", 2).unwrap();
    db.commit(writer).unwrap();
    assert_eq!(db.commit(read), Err(Error::Conflict));
}

// The fixed fixtures contain no commas, apostrophes or newlines in text values.
fn quoted(value: &str) -> Value {
    if value == "NULL" {
        return Null;
    }
    if let Some(s) = value.strip_prefix('\'') {
        return Text(s.strip_suffix('\'').unwrap().into());
    }
    if let Some(hex) = value.strip_prefix("x'") {
        let hex = hex.strip_suffix('\'').unwrap();
        return Blob(
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect(),
        );
    }
    if let Ok(i) = value.parse() {
        return I(i);
    }
    R(value.parse().unwrap())
}

#[test]
fn stock_sqlite_differential_native_rowid_and_without_rowid() {
    let Some(sqlite) = std::env::var_os("KRYLITE_SQLITE3") else {
        return;
    };
    let extra = "INSERT INTO scores VALUES(8,'d',' 12 ','x'),(9,'d',x'322e35ff','y'),(10,'d','-2.5e1units','y'),(11,'d','n/a','z'),(12,'d','1e','x'),(13,'d',x'00','x'),(14,'d','0x10','x')";
    let queries = [
        "SELECT COUNT(*),COUNT(team),COUNT(n),SUM(n),AVG(n),MIN(n),MAX(n),TOTAL(n) FROM scores",
        "SELECT team, MIN(n), MAX(n), SUM(n), TOTAL(n), AVG(n), COUNT(*), COUNT(n) FROM scores GROUP BY team ORDER BY team",
        "SELECT team AS k,COUNT(DISTINCT n) dc, SUM(DISTINCT n) s FROM scores GROUP BY k HAVING COUNT(*)>=2 AND s IS NOT NULL ORDER BY dc DESC,k LIMIT 2 OFFSET 1",
        "SELECT team,tag,COUNT(*) AS c FROM scores WHERE id>=0 GROUP BY 1,2 HAVING c>=1 ORDER BY MAX(n) DESC,1,2 LIMIT 1,7",
        "SELECT tag AS k,COUNT(n) AS c FROM scores WHERE tag='x' AND id>0 GROUP BY k HAVING c>0 ORDER BY c, k",
        "SELECT COUNT(*),COUNT(n),SUM(n),MIN(n),MAX(n),AVG(n),TOTAL(n) FROM scores WHERE id>100 HAVING COUNT(n)=0",
        "SELECT s.team,COUNT(*) AS cnt FROM scores s WHERE s.n IS NOT NULL GROUP BY s.team HAVING SUM(n)>5 ORDER BY cnt DESC,s.team",
        "SELECT team,tag FROM scores GROUP BY tag,team ORDER BY team NULLS LAST,tag DESC",
        "SELECT team,COUNT(*) AS c FROM scores GROUP BY team HAVING c>COUNT(n) ORDER BY 1",
        "SELECT team,MIN(n) AS lo FROM scores GROUP BY team HAVING MAX(n)>lo AND 1<COUNT(n) ORDER BY lo,team",
        "SELECT id FROM scores ORDER BY ROW_NUMBER() OVER(ORDER BY tag,id DESC) LIMIT 3",
        "SELECT team,COUNT(*) AS c,rank() OVER(ORDER BY COUNT(*) DESC) r FROM scores GROUP BY team HAVING COUNT(*)>=2 ORDER BY r,1",
        "SELECT id,ROW_NUMBER() OVER(PARTITION BY team ORDER BY n DESC,id) rn,RANK() OVER(PARTITION BY team ORDER BY n DESC) r,DENSE_RANK() OVER(PARTITION BY team ORDER BY n DESC) d FROM scores ORDER BY id",
        "SELECT id,rank() OVER(PARTITION BY team,tag ORDER BY n ASC NULLS LAST) r,COUNT(n) OVER(PARTITION BY tag) c FROM scores ORDER BY r,id LIMIT 8",
        "SELECT s.*,row_number() OVER(ORDER BY s.id DESC) AS rn FROM scores s WHERE s.id>=1 ORDER BY rn LIMIT 3 OFFSET 1",
        "SELECT id,SUM(n) OVER(PARTITION BY team ORDER BY n) s, COUNT(*) OVER(PARTITION BY team ORDER BY n) c, TOTAL(n) OVER(PARTITION BY team) t FROM scores ORDER BY id",
        "SELECT id,ROW_NUMBER() OVER(ORDER BY n DESC) rn,ROW_NUMBER() OVER(ORDER BY id DESC) other FROM scores ORDER BY id",
        "SELECT id,rank() OVER() r,dense_rank() OVER() d,MIN(n) OVER() m,AVG(n) OVER() a FROM scores ORDER BY id LIMIT 1",
        "SELECT id,SUM(id) OVER(PARTITION BY team ORDER BY id ROWS UNBOUNDED PRECEDING),AVG(id) OVER(PARTITION BY team ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING),COUNT(n) OVER(PARTITION BY team ORDER BY id ROWS CURRENT ROW) FROM scores ORDER BY id",
        "SELECT id,COUNT(*) OVER(ORDER BY team RANGE BETWEEN CURRENT ROW AND CURRENT ROW),SUM(id) OVER(ORDER BY team GROUPS UNBOUNDED PRECEDING),RANK() OVER(ORDER BY team ROWS CURRENT ROW) FROM scores ORDER BY id",
        "SELECT id,COUNT(*) OVER(ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW),MIN(id) OVER(GROUPS CURRENT ROW) FROM scores ORDER BY id",
        "SELECT n,COUNT(*) FROM scores WHERE id<8 GROUP BY n ORDER BY 1",
        "SELECT tag,SUM(id) s FROM scores WHERE tag='x' AND id>=1 AND id<=7 GROUP BY tag ORDER BY 1",
        "SELECT a.team AS k,COUNT(*),COUNT(b.id),SUM(b.id) AS total FROM scores a LEFT JOIN scores b ON a.team=b.team GROUP BY k HAVING COUNT(*)>1 ORDER BY total DESC,k",
        "SELECT a.tag,COUNT(DISTINCT b.team),MIN(c.id),MAX(c.id) FROM scores a JOIN scores b ON a.team=b.team LEFT JOIN scores c ON b.id=c.id WHERE a.id>=1 GROUP BY a.tag ORDER BY 1 LIMIT 2 OFFSET 1",
        "SELECT a.id,b.tag,ROW_NUMBER() OVER(PARTITION BY b.team ORDER BY a.id) AS rn FROM scores a JOIN scores b ON a.id=b.id ORDER BY rn,a.id",
        "SELECT a.tag, SUM(a.id) AS score, RANK() OVER(ORDER BY SUM(a.id) DESC) r FROM scores a JOIN scores b ON a.id=b.id WHERE EXISTS(SELECT 1 FROM scores c WHERE c.team=b.team) GROUP BY a.tag ORDER BY r,a.tag",
        "SELECT SUM(a.n), COUNT(*), TOTAL(b.id) FROM scores a LEFT JOIN scores b ON a.team=b.team WHERE a.id>99",
        "SELECT a.team, SUM(a.id), COUNT(*) FROM scores a WHERE a.id IN (SELECT s.id FROM scores s WHERE s.tag='x') GROUP BY a.team ORDER BY 1",
    ];
    let mut db = database(SEED);
    let mut tx = db.begin();
    Statement::prepare(extra)
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    db.commit(tx).unwrap();
    for create in [
        CREATE,
        "CREATE TABLE scores(id INTEGER,team TEXT,n BLOB,tag TEXT,PRIMARY KEY(tag,id)) WITHOUT ROWID",
    ] {
        let name = format!(
            "krylite-aggregate-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let script = format!(
            "PRAGMA page_size=512; {create}; {SEED}; {extra}; VACUUM INTO '{name}'; {};",
            queries.join("; SELECT '---'; ")
        );
        let output = Command::new(&sqlite)
            .args([
                "-batch",
                "-bail",
                "-noheader",
                "-quote",
                ":memory:",
                &script,
            ])
            .output()
            .unwrap();
        let bytes = std::fs::read(&name);
        if bytes.is_ok() {
            std::fs::remove_file(&name).unwrap();
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = bytes.unwrap();
        let reference = String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n");
        let expected: Vec<_> = reference.split("'---'\n").collect();
        assert_eq!(expected.len(), queries.len());
        for (sql, reference) in queries.iter().zip(expected) {
            let expected: Vec<Vec<Value>> = reference
                .lines()
                .map(|line| line.split(',').map(quoted).collect())
                .collect();
            let stmt = Statement::prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let native = stmt
                .query(&db.snapshot(), &[])
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            let Output::Rows { rows, .. } = &native else {
                unreachable!()
            };
            assert_eq!(rows, &expected, "{sql}");
            assert_eq!(
                query_image(&bytes, &stmt, &[]),
                Ok(native),
                "{create}: {sql}"
            );
        }
        if create.ends_with("WITHOUT ROWID") {
            let bad = Statement::prepare("SELECT SUM(rowid) FROM scores LIMIT 0").unwrap();
            assert_eq!(query_image(&bytes, &bad, &[]), Err(Error::NoSuchColumn));
        }
    }
}
