#[cfg(not(feature = "native-file"))]
#[path = "../src/native_file.rs"]
mod support;

use std::fs;
use std::path::PathBuf;
use std::process::{self, Command};

#[cfg(feature = "native-file")]
use krylite::native_file::FileStorage;
use krylite::{Config, Database, Region, Statement, Storage, StorageError, Value};
#[cfg(not(feature = "native-file"))]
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
    fs::remove_file(cold.join("checkpoint.sqr")).unwrap();
    drop(FileStorage::open(&hot, &cold).unwrap());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejects_non_regular_database_entries_before_recovery() {
    let base = std::env::var_os("KRYLITE_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("krylite-irregular-entry-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let rejected = || {
        assert!(matches!(FileStorage::open(&root, &root), Err(error)
            if error.kind() == std::io::ErrorKind::InvalidData));
    };
    for name in ["database.wal", "checkpoint.lock", "checkpoint.sqr"] {
        let entry = root.join(name);
        fs::create_dir(&entry).unwrap();
        rejected();
        fs::remove_dir(&entry).unwrap();
    }

    let staging = root.join("checkpoint.tmp");
    fs::create_dir(&staging).unwrap();
    let open =
        || Database::open(FileStorage::open(&root, &root).unwrap(), Config::default()).unwrap();
    let mut db = open();
    let mut tx = db.begin();
    Statement::prepare("CREATE TABLE t(id INTEGER PRIMARY KEY)")
        .unwrap()
        .execute(&mut tx, &[])
        .unwrap();
    db.commit(tx).unwrap();
    assert!(db.checkpoint().is_err());
    drop(db);
    let recovered = open();
    assert_eq!(recovered.snapshot().count("t"), Ok(0));
    drop(recovered);
    fs::remove_dir(&staging).unwrap();

    #[cfg(unix)]
    {
        let wal = root.join("database.wal");
        let unrelated = root.join("unrelated.txt");
        fs::write(&unrelated, b"unchanged").unwrap();
        if wal.exists() {
            fs::remove_file(&wal).unwrap();
        }
        std::os::unix::fs::symlink(&unrelated, &wal).unwrap();
        rejected();
        assert_eq!(fs::read(&unrelated).unwrap(), b"unchanged");
    }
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

const CRASH_EXIT: i32 = 87;

struct CrashStorage {
    file: FileStorage,
    cut: String,
}

impl CrashStorage {
    fn cut_at(&self, stage: &str) {
        if self.cut == stage {
            process::exit(CRASH_EXIT);
        }
    }
}

impl Storage for CrashStorage {
    fn len(&mut self, region: Region) -> Result<u64, StorageError> {
        self.file.len(region)
    }

    fn read_exact(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), StorageError> {
        self.file.read_exact(region, offset, bytes)
    }

    fn write_all(&mut self, region: Region, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        if region == Region::Log && self.cut == "torn-wal" {
            self.file
                .write_all(region, offset, &bytes[..bytes.len() / 2])?;
            self.file.sync(region)?;
            self.cut_at("torn-wal");
        }
        self.file.write_all(region, offset, bytes)
    }

    fn truncate(&mut self, region: Region, len: u64) -> Result<(), StorageError> {
        self.file.truncate(region, len)
    }

    fn sync(&mut self, region: Region) -> Result<(), StorageError> {
        self.file.sync(region)?;
        match region {
            Region::Log if self.file.len(region)? == 0 => self.cut_at("wal-reset"),
            Region::Log => self.cut_at("wal-synced"),
            Region::Staging => self.cut_at("staging-synced"),
            Region::Checkpoint => {}
        }
        Ok(())
    }

    fn publish_checkpoint(&mut self) -> Result<(), StorageError> {
        self.file.publish_checkpoint()?;
        self.cut_at("checkpoint-published");
        Ok(())
    }
}

fn crash_fixture_insert<S: Storage>(db: &mut Database<S>) {
    let mut tx = db.begin();
    tx.insert("t", vec![Value::Integer(2), Value::Blob(vec![0xab; 4096])])
        .unwrap();
    db.commit(tx).unwrap();
}

#[test]
fn crash_worker() {
    let Some(root) = std::env::var_os("KRYLITE_CRASH_TEST_ROOT").map(PathBuf::from) else {
        return;
    };
    let cut = std::env::var("KRYLITE_CRASH_TEST_CUT").unwrap();
    let mut db = Database::open(
        CrashStorage {
            file: FileStorage::open(&root, &root).unwrap(),
            cut,
        },
        Config::default(),
    )
    .unwrap();
    crash_fixture_insert(&mut db);
    db.checkpoint().unwrap();
    panic!("crash hook did not run");
}

#[test]
fn real_files_recover_after_subprocess_exits_mid_commit_and_checkpoint() {
    let base = std::env::var_os("KRYLITE_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("krylite-process-crash-{}", process::id()));
    fs::create_dir(&root).unwrap();
    let crash_points = [
        "torn-wal",
        "wal-synced",
        "staging-synced",
        "checkpoint-published",
        "wal-reset",
    ];
    for cut in crash_points {
        let dir = root.join(cut);
        let open =
            || Database::open(FileStorage::open(&dir, &dir).unwrap(), Config::default()).unwrap();
        let mut db = open();
        let mut tx = db.begin();
        for sql in [
            "CREATE TABLE t (id INTEGER PRIMARY KEY, payload BLOB)",
            "INSERT INTO t VALUES (1,x'ff')",
        ] {
            Statement::prepare(sql)
                .unwrap()
                .execute(&mut tx, &[])
                .unwrap();
        }
        db.commit(tx).unwrap();
        db.checkpoint().unwrap();
        let previous = db.snapshot().integrity_root();
        drop(db);

        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_worker"])
            .env("KRYLITE_CRASH_TEST_ROOT", &dir)
            .env("KRYLITE_CRASH_TEST_CUT", cut)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(CRASH_EXIT), "{cut}: {output:?}");

        let mut db = open();
        let recovered = db.snapshot();
        assert_eq!(
            recovered.get("t", 1).unwrap().unwrap()[1],
            Value::Blob(vec![0xff])
        );
        if cut == "torn-wal" {
            assert_eq!(recovered.sequence(), 1);
            assert_eq!(recovered.integrity_root(), previous);
            assert_eq!(recovered.get("t", 2), Ok(None));
            crash_fixture_insert(&mut db);
        } else {
            assert_eq!(recovered.sequence(), 2);
            assert_eq!(
                recovered.get("t", 2).unwrap().unwrap()[1],
                Value::Blob(vec![0xab; 4096])
            );
        }
        let root_hash = db.snapshot().integrity_root();
        db.checkpoint().unwrap();
        drop(db);
        let reopened = open();
        assert_eq!(reopened.snapshot().integrity_root(), root_hash);
        assert_eq!(reopened.snapshot().count("t"), Ok(2));
    }
    fs::remove_dir_all(root).unwrap();
    println!("native_crash_processes={}", crash_points.len());
}
