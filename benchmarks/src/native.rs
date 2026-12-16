//! Isolate CPU work from file synchronization, worker scheduling and connection setup.
use std::hint::black_box;
use std::time::{Duration, Instant};

use krylite::{Config, Database, MemoryStorage, Output, Snapshot, Statement, Value};

use super::{CREATE, INSERT, READ, payload};

const ROWS: i64 = 65_536;
const GROUP: i64 = 64;
const BATCH: i64 = 8;

fn trial() -> [Duration; 5] {
    let config = Config::default();
    let mut db = Database::open(MemoryStorage::default(), config).unwrap();
    let mut tx = db.begin();
    Statement::prepare(CREATE)
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    db.commit(tx).unwrap();
    let insert = Statement::prepare(INSERT).unwrap();
    let mut prepare = Duration::ZERO;
    let mut commit = Duration::ZERO;
    for base in (1..=ROWS).step_by((GROUP * BATCH) as usize) {
        let start = Instant::now();
        let group: Vec<_> = (0..GROUP)
            .map(|writer| {
                let mut tx = db.begin();
                let first = base + writer * BATCH;
                for id in first..first + BATCH {
                    insert
                        .execute(&mut tx, &[Value::Integer(id), Value::Integer(payload(id))])
                        .unwrap();
                }
                tx
            })
            .collect();
        prepare += start.elapsed();
        let start = Instant::now();
        let results = db.commit_batch(group);
        commit += start.elapsed();
        assert_eq!(results.len(), GROUP as usize);
        assert!(results.iter().all(Result::is_ok));
    }
    let root = db.snapshot().integrity_root();
    let storage = db.into_storage();
    let start = Instant::now();
    let db = Database::open(storage, config).unwrap();
    let replay = start.elapsed();
    let snapshot = db.snapshot();
    assert_eq!(snapshot.integrity_root(), root);
    assert_eq!(snapshot.count("items"), Ok(ROWS as u64));
    let point = Statement::prepare(READ).unwrap();
    let start = Instant::now();
    for i in 0..ROWS {
        let key = i * 4051 % ROWS + 1;
        let Output::Rows { rows, .. } =
            black_box(point.query(&snapshot, &[Value::Integer(key)]).unwrap())
        else {
            unreachable!()
        };
        assert_eq!(rows[0][0], Value::Integer(payload(key)));
    }
    let lookups = start.elapsed();
    let range = Statement::prepare("SELECT COUNT(*) FROM items WHERE id >= ? AND id < ?").unwrap();
    let start = Instant::now();
    for i in 0..256 {
        let key = 1 + i * 127;
        let Output::Rows { rows, .. } = black_box(
            range
                .query(
                    &snapshot,
                    &[Value::Integer(key), Value::Integer(key + ROWS / 2)],
                )
                .unwrap(),
        ) else {
            unreachable!()
        };
        assert_eq!(rows[0][0], Value::Integer(ROWS / 2));
    }
    [prepare, commit, replay, lookups, start.elapsed()]
}

pub fn run() {
    println!("trial,prepare_ns,commit_ns,replay_ns,point_ns,count_ns");
    for trial_id in 0..=7 {
        let [prepare, commit, replay, point, count] = trial().map(|d| d.as_nanos());
        if trial_id > 0 {
            println!("{trial_id},{prepare},{commit},{replay},{point},{count}");
        }
    }
}

fn seed_validation(db: &mut Database<MemoryStorage>, rows: i64, offset: i64) {
    for first in (0..rows).step_by(512) {
        let mut tx = db.begin();
        for index in first..(first + 512).min(rows) {
            let key = index * 2 + offset;
            tx.replace(
                "items",
                vec![Value::Integer(key), Value::Integer(payload(key))],
            )
            .unwrap();
        }
        db.commit(tx).unwrap();
    }
}

fn measure_validation(
    db: &mut Database<MemoryStorage>,
    base: &Snapshot,
    points: i64,
    transactions: u32,
) -> u128 {
    let mut elapsed = Duration::ZERO;
    let sequence = db.snapshot().sequence();
    for _ in 0..transactions {
        let mut tx = base.begin();
        for index in 0..points {
            assert!(tx.get("items", index * 2).unwrap().is_some());
        }
        let start = Instant::now();
        let commit = black_box(db.commit(tx)).unwrap();
        elapsed += start.elapsed();
        assert_eq!(commit.sequence, sequence);
    }
    elapsed.as_nanos() / u128::from(transactions)
}

pub fn run_validation() {
    const POINTS: i64 = 16_384;
    let mut db = Database::open(MemoryStorage::default(), Config::default()).unwrap();
    let mut tx = db.begin();
    Statement::prepare(CREATE)
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    db.commit(tx).unwrap();
    seed_validation(&mut db, POINTS, 0);
    let base = db.snapshot();
    let mut writer = db.begin();
    writer
        .insert("items", vec![Value::Integer(3), Value::Integer(payload(3))])
        .unwrap();
    db.commit(writer).unwrap();

    println!("trial,change,points,transactions,ns_per_commit");
    for (change, cases) in [
        ("one", &[(8, 4096), (64, 1024), (POINTS, 64)][..]),
        ("interleaved", &[(POINTS, 64)][..]),
    ] {
        if change == "interleaved" {
            seed_validation(&mut db, POINTS, 1);
        }
        for trial in 0..=7 {
            for &(points, transactions) in cases {
                let ns = measure_validation(&mut db, &base, points, transactions);
                if trial != 0 {
                    println!("{trial},{change},{points},{transactions},{ns}");
                }
            }
        }
    }
}
