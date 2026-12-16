#![cfg(all(any(target_os = "linux", target_os = "macos"), feature = "unix-wal"))]

use std::os::unix::fs::{FileExt, symlink};

use krylite::sqlite::unix::{ExclusiveGuard, ReadGuard, write_online};

const EMPTY_INIT: &str = "/dev/null";

include!("fixtures/sqlite_online.rs");

#[test]
fn unrelated_closes_and_failed_opens_do_not_release_another_guards_locks() {
    let db = Fixture::new().unwrap();
    let mut sqlite = db.live();
    let mut first = ReadGuard::open(&db.path).unwrap();
    let shm = db.path.with_file_name("data.db-shm");
    drop(ReadGuard::open(&db.path).unwrap());
    drop(fs::File::open(&db.path).unwrap());
    drop(fs::File::open(&shm).unwrap());
    assert!(
        sqlite
            .run("PRAGMA wal_checkpoint(TRUNCATE);")
            .starts_with("1|")
    );

    write_online(&db.path, &mut [WalFrame::default(); 16], SALT, 4, |_| {
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(matches!(ReadGuard::open(&db.path), Err(Error::Busy)));
                assert_eq!(
                    write_online(&db.path, &mut [], SALT, 4, |_| Ok(())),
                    Err(Error::Busy)
                );
                drop(fs::File::open(&db.path).unwrap());
                drop(fs::File::open(&shm).unwrap());
            });
        });
        let blocked = db.command().arg("BEGIN IMMEDIATE;").output().unwrap();
        assert!(!blocked.status.success());
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("database is locked"));
        Ok(())
    })
    .unwrap();
    sqlite.run("UPDATE items SET amount=21;");
    assert_eq!(amount(&mut first), 20);
    assert!(
        sqlite
            .run("PRAGMA wal_checkpoint(TRUNCATE);")
            .starts_with("1|")
    );
    drop(first);
    assert_eq!(sqlite.run("PRAGMA wal_checkpoint(TRUNCATE);"), "0|0|0");
    sqlite.close();
}

#[test]
fn stale_index_does_not_authorize_publication_and_links_are_refused() {
    let db = Fixture::new().unwrap();
    drop(db.live());
    let shm = db.path.with_file_name("data.db-shm");
    let wal = db.path.with_file_name("data.db-wal");
    let before = fs::read(&shm).unwrap();
    let log = fs::read(&wal).unwrap();
    assert_eq!(
        write_online(&db.path, &mut [WalFrame::default(); 16], SALT, 4, |_| {
            panic!("abandoned mapping reached the writer")
        }),
        Err::<(), _>(Error::Busy)
    );
    assert_eq!(fs::read(&shm).unwrap(), before);
    assert_eq!(fs::read(&wal).unwrap(), log);
    let alias = db.path.with_file_name("alias.db");
    fs::hard_link(&db.path, &alias).unwrap();
    assert!(matches!(ReadGuard::open(&db.path), Err(Error::Unsupported)));
    fs::remove_file(&alias).unwrap();
    symlink(db.path.file_name().unwrap(), &alias).unwrap();
    assert!(matches!(
        ExclusiveGuard::open(&alias),
        Err(Error::Unsupported)
    ));
    fs::remove_file(&shm).unwrap();
    symlink(wal.file_name().unwrap(), &shm).unwrap();
    assert!(matches!(
        ExclusiveGuard::open(&db.path),
        Err(Error::Unsupported)
    ));
    assert_eq!(fs::read(&wal).unwrap(), log);
}

#[test]
fn inconsistent_live_index_is_rejected_before_the_callback() {
    let db = Fixture::new().unwrap();
    let _sqlite = db.live();
    let shm = db.path.with_file_name("data.db-shm");
    let wal = db.path.with_file_name("data.db-wal");
    let before = fs::read(&wal).unwrap();
    // Inject an impossible hash slot and then a bad published page number
    // while the disposable CLI is idle.
    let file = OpenOptions::new().read(true).write(true).open(shm).unwrap();
    for (offset, bytes) in [(16384, &[0xff; 2][..]), (136, &[0; 4][..])] {
        let mut original = vec![0; bytes.len()];
        file.read_exact_at(&mut original, offset).unwrap();
        file.write_all_at(bytes, offset).unwrap();
        assert_eq!(
            write_online(&db.path, &mut [WalFrame::default(); 16], SALT, 4, |_| {
                panic!("inconsistent mapping reached the writer")
            }),
            Err::<(), _>(Error::Corrupt)
        );
        assert_eq!(fs::read(&wal).unwrap(), before);
        file.write_all_at(&original, offset).unwrap();
    }
}
