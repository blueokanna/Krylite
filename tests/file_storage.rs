#[path = "../examples/support/mod.rs"]
mod support;

use std::fs;
use std::path::PathBuf;

use krylite::{Config, Database, Statement, Value};
use support::FileStorage;

#[test]
fn separate_wal_and_checkpoint_directories_are_both_exclusive() {
    let base = std::env::var_os("KRYLITE_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("krylite-storage-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let hot = root.join("wal");
    let other = root.join("other");
    let cold = root.join("checkpoint");
    let open =
        || Database::open(FileStorage::open(&hot, &cold).unwrap(), Config::default()).unwrap();
    let mut db = open();
    assert!(FileStorage::open(&hot, &other).is_err());
    assert!(FileStorage::open(&other, &cold).is_err());
    for sql in [
        "CREATE TABLE t(id INTEGER PRIMARY KEY)",
        "INSERT INTO t VALUES (1),(2)",
    ] {
        let mut tx = db.begin();
        Statement::prepare(sql)
            .unwrap()
            .execute(&mut tx, &[])
            .unwrap();
        db.commit(tx).unwrap();
        db.checkpoint().unwrap();
        assert!(FileStorage::open(&other, &cold).is_err());
    }
    let root_hash = db.snapshot().integrity_root();
    drop(db);
    let reopened = open();
    assert_eq!(reopened.snapshot().integrity_root(), root_hash);
    assert_eq!(reopened.snapshot().count("t"), Ok(2));
    drop(reopened);
    fs::write(cold.join("checkpoint.sqr"), []).unwrap();
    assert!(
        matches!(FileStorage::open(&hot, &cold), Err(error) if error.kind() == std::io::ErrorKind::InvalidData)
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn opens_and_updates_native_files_created_before_the_rename() {
    let base = std::env::var_os("KRYLITE_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("krylite-format-v1-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("checkpoint.sqr"),
        include_bytes!("fixtures/checkpoint-v1.bin"),
    )
    .unwrap();
    fs::write(
        root.join("database.wal"),
        include_bytes!("fixtures/wal-v1.bin"),
    )
    .unwrap();

    let open =
        || Database::open(FileStorage::open(&root, &root).unwrap(), Config::default()).unwrap();
    let mut db = open();
    let snapshot = db.snapshot();
    assert_eq!(snapshot.sequence(), 2);
    assert_eq!(
        snapshot.integrity_root(),
        [
            0xd0, 0x33, 0x27, 0x4f, 0x85, 0x69, 0xe6, 0x2b, 0xd8, 0xc7, 0xf0, 0x30, 0x63, 0x43,
            0x78, 0x53, 0xea, 0x33, 0xc8, 0xc0, 0x07, 0xcf, 0x1e, 0x0c, 0x78, 0xfe, 0x2d, 0x3b,
            0x2e, 0xdb, 0xe0, 0x40,
        ]
    );
    assert_eq!(snapshot.count("entries"), Ok(3));
    for (key, text) in [(-2, "updated"), (9, "retained"), (42, "from WAL")] {
        let expected = [Value::Integer(key), Value::Text(text.into())];
        assert_eq!(snapshot.get("entries", key), Ok(Some(expected.as_slice())));
    }

    let mut tx = db.begin();
    tx.insert(
        "entries",
        vec![Value::Integer(43), Value::Text("appended".into())],
    )
    .unwrap();
    assert_eq!(db.commit(tx).unwrap().sequence, 3);
    let expected_root = db.snapshot().integrity_root();
    db.checkpoint().unwrap();
    drop(db);
    let reopened = open();
    assert_eq!(reopened.snapshot().integrity_root(), expected_root);
    assert_eq!(reopened.snapshot().count("entries"), Ok(4));
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}
