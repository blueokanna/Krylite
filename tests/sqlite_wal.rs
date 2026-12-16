use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use krylite::sqlite::{
    ReadAt, SqliteValue, TextEncoding, WalFrame, WalSnapshot, WriteImage, checkpoint_sqlite_wal,
};
use krylite::{Error, StorageError};

const PAGE: usize = 512;
const HEADER: usize = 32;
const FRAME_HEADER: usize = 24;
const FRAME: usize = FRAME_HEADER + PAGE;

fn image(size: usize, pages: u32) -> Vec<u8> {
    let mut bytes = vec![0; size * pages as usize];
    bytes[..16].copy_from_slice(b"SQLite format 3\0");
    let encoded = if size == 65536 { 1 } else { size as u16 };
    bytes[16..18].copy_from_slice(&encoded.to_be_bytes());
    bytes[18..20].copy_from_slice(&[2, 2]);
    bytes[21..24].copy_from_slice(&[64, 32, 32]);
    put_u32(&mut bytes, 28, pages);
    bytes[100] = 13;
    bytes
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

struct Log {
    bytes: Vec<u8>,
    sums: (u32, u32),
    big_endian: bool,
}

impl Log {
    fn new(size: usize, big_endian: bool, version: u32) -> Self {
        let mut bytes = vec![0; HEADER];
        put_u32(&mut bytes, 0, 0x377f_0682 + u32::from(big_endian));
        put_u32(&mut bytes, 4, version);
        put_u32(&mut bytes, 8, size as u32);
        bytes[16..24].copy_from_slice(b"saltWAL!");
        let sums = Self::sum(&bytes[..24], (0, 0), big_endian);
        put_u32(&mut bytes, 24, sums.0);
        put_u32(&mut bytes, 28, sums.1);
        Self {
            bytes,
            sums,
            big_endian,
        }
    }

    fn sum(bytes: &[u8], mut sums: (u32, u32), big_endian: bool) -> (u32, u32) {
        let (words, tail) = bytes.as_chunks::<4>();
        assert!(tail.is_empty());
        let mut words = words.iter().copied().map(|word| {
            if big_endian {
                u32::from_be_bytes(word)
            } else {
                u32::from_le_bytes(word)
            }
        });
        while let Some(first) = words.next() {
            sums.0 = sums.0.wrapping_add(sums.1).wrapping_add(first);
            sums.1 = sums
                .1
                .wrapping_add(sums.0)
                .wrapping_add(words.next().unwrap());
        }
        sums
    }

    fn push(&mut self, page: u32, commit: u32, data: &[u8]) {
        let mut frame = [0; FRAME_HEADER];
        put_u32(&mut frame, 0, page);
        put_u32(&mut frame, 4, commit);
        frame[8..16].copy_from_slice(&self.bytes[16..24]);
        self.sums = Self::sum(&frame[..8], self.sums, self.big_endian);
        self.sums = Self::sum(data, self.sums, self.big_endian);
        put_u32(&mut frame, 16, self.sums.0);
        put_u32(&mut frame, 20, self.sums.1);
        self.bytes.extend(frame);
        self.bytes.extend(data);
    }
}

#[test]
fn overlays_only_committed_frames_in_both_checksum_orders() {
    for big_endian in [false, true] {
        let mut main = image(PAGE, 3);
        main[PAGE..2 * PAGE].fill(0x12);
        main[2 * PAGE..].fill(0x13);
        let mut wal = Log::new(PAGE, big_endian, 3_007_000);
        wal.push(2, 0, &[0x22; PAGE]);
        wal.push(4, 4, &[0x24; PAGE]);
        wal.push(2, 4, &[0x32; PAGE]);
        wal.push(2, 0, &[0x42; PAGE]);

        let mut scratch = [0; PAGE];
        let mut index = [WalFrame::default(); 3];
        let mut snapshot =
            WalSnapshot::open(&main[..], &wal.bytes[..], &mut scratch, &mut index).unwrap();
        assert_eq!(snapshot.page_size(), PAGE);
        assert_eq!(snapshot.page_count(), 4);
        assert_eq!(snapshot.byte_len(), Ok(4 * PAGE as u64));
        let mut bytes = [0; 8];
        snapshot
            .read_exact_at(3 * PAGE as u64 - 4, &mut bytes)
            .unwrap();
        assert_eq!(bytes, [0x13, 0x13, 0x13, 0x13, 0x24, 0x24, 0x24, 0x24]);
        snapshot.read_exact_at(PAGE as u64, &mut bytes).unwrap();
        assert_eq!(bytes, [0x32; 8]);
        snapshot.read_exact_at(16, &mut bytes).unwrap();
        assert_eq!(bytes, main[16..24]);
        assert_eq!(snapshot.read_exact_at(4 * PAGE as u64, &mut []), Ok(()));
        for offset in [4 * PAGE as u64 - 7, u64::MAX] {
            assert_eq!(
                snapshot.read_exact_at(offset, &mut bytes),
                Err(StorageError(1))
            );
            assert_eq!(bytes, main[16..24]);
        }
        assert_eq!(snapshot.into_reader([0; PAGE]).unwrap().page_count(), 4);
        assert_eq!(
            WalSnapshot::open(&main[..], &wal.bytes[..], &mut scratch, &mut index[..2]).map(|_| ()),
            Err(Error::BufferTooSmall { required: 3 }),
        );
    }
}

#[test]
fn commit_size_truncates_and_absent_main_bytes_are_zero_filled() {
    let main = image(PAGE, 6);
    let mut wal = Log::new(PAGE, false, 3_007_000);
    wal.push(6, 6, &[0x66; PAGE]);
    wal.push(2, 2, &[0x22; PAGE]);
    let mut index = [WalFrame::default(); 3];
    let mut scratch = [0; PAGE];
    let mut bytes = [0; 8];
    let mut snapshot =
        WalSnapshot::open(&main[..], &wal.bytes[..], &mut scratch, &mut index).unwrap();
    assert_eq!(snapshot.byte_len(), Ok(2 * PAGE as u64));
    assert_eq!(
        snapshot.read_exact_at(2 * PAGE as u64, &mut bytes),
        Err(StorageError(1))
    );
    assert_eq!(snapshot.into_reader([0; PAGE]).unwrap().page_count(), 2);

    wal.push(8, 8, &[0x88; PAGE]);
    let mut snapshot =
        WalSnapshot::open(&main[..], &wal.bytes[..], &mut scratch, &mut index).unwrap();
    snapshot.read_exact_at(6 * PAGE as u64, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 8]);
    snapshot.read_exact_at(5 * PAGE as u64, &mut bytes).unwrap();
    assert_eq!(bytes, [0x66; 8]);
}

#[test]
fn stops_at_the_first_invalid_or_partial_frame() {
    let main = image(PAGE, 2);
    let mut wal = Log::new(PAGE, false, 3_007_000);
    wal.push(2, 2, &[1; PAGE]);
    wal.push(2, 0, &[2; PAGE]);
    wal.push(2, 2, &[3; PAGE]);
    wal.push(2, 2, &[4; PAGE]);
    let mut scratch = [0; PAGE];
    let mut index = [WalFrame::default(); 1];
    let mut bytes = [0; 12];
    let third = HEADER + 2 * FRAME;
    for changed in [third + 8, third + 16, third + FRAME_HEADER + PAGE - 1] {
        let mut corrupt = wal.bytes.clone();
        corrupt[changed] ^= 1;
        let mut snapshot =
            WalSnapshot::open(&main[..], &corrupt[..], &mut scratch, &mut index).unwrap();
        snapshot.read_exact_at(PAGE as u64, &mut bytes).unwrap();
        assert_eq!(bytes, [1; 12]);
    }
    for end in [third, third + 1, third + FRAME_HEADER, third + FRAME - 1] {
        let mut snapshot =
            WalSnapshot::open(&main[..], &wal.bytes[..end], &mut scratch, &mut index).unwrap();
        snapshot.read_exact_at(PAGE as u64, &mut bytes).unwrap();
        assert_eq!(bytes, [1; 12]);
    }
    for (page, commit) in [
        (0, 2),
        (u32::MAX, 2),
        (0x4000_0000 / PAGE as u32 + 1, 2),
        (2, u32::MAX),
    ] {
        let mut invalid = Log::new(PAGE, false, 3_007_000);
        invalid.push(page, commit, &[8; PAGE]);
        invalid.push(2, 2, &[9; PAGE]);
        let mut snapshot =
            WalSnapshot::open(&main[..], &invalid.bytes[..], &mut scratch, &mut []).unwrap();
        snapshot.read_exact_at(PAGE as u64, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 12]);
    }
    let mut uncommitted = Log::new(PAGE, false, 3_007_000);
    uncommitted.push(2, 0, &[5; PAGE]);
    let mut snapshot =
        WalSnapshot::open(&main[..], &uncommitted.bytes[..], &mut scratch, &mut []).unwrap();
    snapshot.read_exact_at(PAGE as u64, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 12]);
}

#[test]
fn distinguishes_corrupt_headers_unsupported_versions_and_scratch_limits() {
    let main = image(PAGE, 2);
    let mut wal = Log::new(PAGE, false, 3_007_000);
    for empty in [&[][..], &wal.bytes[..]] {
        assert_eq!(
            WalSnapshot::open(&main[..], empty, &mut [], &mut [])
                .unwrap()
                .page_count(),
            2
        );
    }
    for end in [1, 16, HEADER - 1] {
        assert_eq!(
            WalSnapshot::open(&main[..], &wal.bytes[..end], &mut [], &mut []).map(|_| ()),
            Err(Error::Corrupt)
        );
    }
    for changed in [0, 16, 31] {
        let mut corrupt = wal.bytes.clone();
        corrupt[changed] ^= 1;
        assert_eq!(
            WalSnapshot::open(&main[..], &corrupt[..], &mut [], &mut []).map(|_| ()),
            Err(Error::Corrupt)
        );
    }
    let future = Log::new(PAGE, true, 3_007_001);
    assert_eq!(
        WalSnapshot::open(&main[..], &future.bytes[..], &mut [], &mut []).map(|_| ()),
        Err(Error::Unsupported)
    );
    let wrong_size = Log::new(1024, true, 3_007_000);
    assert_eq!(
        WalSnapshot::open(&main[..], &wrong_size.bytes[..], &mut [], &mut []).map(|_| ()),
        Err(Error::Corrupt)
    );
    assert_eq!(
        WalSnapshot::open(&main[..main.len() - 1], &wal.bytes[..], &mut [], &mut []).map(|_| ()),
        Err(Error::Corrupt)
    );
    wal.push(2, 2, &[0; PAGE]);
    assert_eq!(
        WalSnapshot::open(&main[..], &wal.bytes[..], &mut [0; PAGE - 1], &mut []).map(|_| ()),
        Err(Error::BufferTooSmall { required: PAGE }),
    );

    let large_page = 65536;
    let main = image(large_page, 1);
    let mut wal = Log::new(large_page, true, 3_007_000);
    wal.push(2, 2, &vec![0x7f; large_page]);
    let mut scratch = vec![0; large_page];
    let mut index = [WalFrame::default()];
    let mut snapshot =
        WalSnapshot::open(&main[..], &wal.bytes[..], &mut scratch, &mut index).unwrap();
    let mut bytes = [0; 4];
    snapshot
        .read_exact_at((2 * large_page - 4) as u64, &mut bytes)
        .unwrap();
    assert_eq!(bytes, [0x7f; 4]);
}

struct FaultSource<'a> {
    bytes: &'a [u8],
    fail_offset: u64,
    fail_len: usize,
}

impl ReadAt for FaultSource<'_> {
    fn byte_len(&self) -> Result<u64, StorageError> {
        self.bytes.byte_len()
    }

    fn read_exact_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), StorageError> {
        assert!(offset.checked_add(buffer.len() as u64).unwrap() <= self.bytes.len() as u64);
        if offset == self.fail_offset && buffer.len() == self.fail_len {
            return Err(StorageError(71));
        }
        self.bytes.read_exact_at(offset, buffer)
    }
}

#[test]
fn propagates_source_errors_without_treating_them_as_a_torn_tail() {
    let main = image(PAGE, 2);
    let mut wal = Log::new(PAGE, false, 3_007_000);
    wal.push(2, 2, &[1; PAGE]);
    wal.push(2, 2, &[2; PAGE]);
    let offset = (HEADER + FRAME + FRAME_HEADER) as u64;
    let mut scratch = [0; PAGE];
    let mut index = [WalFrame::default(); 2];
    let broken = FaultSource {
        bytes: &wal.bytes,
        fail_offset: offset,
        fail_len: PAGE,
    };
    assert_eq!(
        WalSnapshot::open(&main[..], broken, &mut scratch, &mut index).map(|_| ()),
        Err(Error::Storage(StorageError(71))),
    );
    let broken = FaultSource {
        bytes: &wal.bytes,
        fail_offset: offset,
        fail_len: 5,
    };
    let mut snapshot = WalSnapshot::open(&main[..], broken, &mut scratch, &mut index).unwrap();
    assert_eq!(
        snapshot.read_exact_at(PAGE as u64, &mut [0; 5]),
        Err(StorageError(71))
    );
}

struct CheckpointImage<'a> {
    visible: Vec<u8>,
    durable: Vec<u8>,
    calls: &'a Cell<usize>,
    fault: Option<(usize, bool)>,
}

impl<'a> CheckpointImage<'a> {
    fn new(bytes: &[u8], calls: &'a Cell<usize>, fault: Option<(usize, bool)>) -> Self {
        Self {
            visible: bytes.to_vec(),
            durable: bytes.to_vec(),
            calls,
            fault,
        }
    }

    fn change(
        &mut self,
        update: impl FnOnce(&mut Self) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let operation = self.calls.get() + 1;
        self.calls.set(operation);
        if self.fault == Some((operation, false)) {
            return Err(StorageError(81));
        }
        update(self)?;
        if self.fault == Some((operation, true)) {
            return Err(StorageError(81));
        }
        Ok(())
    }
}

impl ReadAt for CheckpointImage<'_> {
    fn byte_len(&self) -> Result<u64, StorageError> {
        self.visible.as_slice().byte_len()
    }

    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), StorageError> {
        self.visible.as_slice().read_exact_at(offset, bytes)
    }
}

impl WriteImage for CheckpointImage<'_> {
    fn set_len(&mut self, length: u64) -> Result<(), StorageError> {
        self.change(|disk| WriteImage::set_len(&mut disk.visible, length))
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        assert!(offset + bytes.len() as u64 <= self.visible.len() as u64);
        self.change(|disk| disk.visible.write_all_at(offset, bytes))
    }

    fn sync(&mut self) -> Result<(), StorageError> {
        self.change(|disk| {
            disk.durable.clone_from(&disk.visible);
            Ok(())
        })
    }
}

#[test]
fn interrupted_checkpoint_preserves_the_committed_snapshot_at_every_write_boundary() {
    let initial = image(PAGE, 2);
    let mut expected = image(PAGE, 3);
    expected[PAGE..2 * PAGE].fill(0x24);
    expected[2 * PAGE..].fill(0x31);
    let mut log = Log::new(PAGE, false, 3_007_000);
    log.push(1, 0, &expected[..PAGE]);
    log.push(2, 0, &[0x22; PAGE]);
    log.push(3, 3, &expected[2 * PAGE..]);
    log.push(2, 3, &expected[PAGE..2 * PAGE]);
    log.push(3, 0, &[0x93; PAGE]);

    let calls = Cell::new(0);
    let mut main = CheckpointImage::new(&initial, &calls, None);
    let mut wal = CheckpointImage::new(&log.bytes, &calls, None);
    let result = checkpoint_sqlite_wal(&mut main, &mut wal, &mut [0; PAGE]).unwrap();
    assert!(result.wal_reset);
    assert_eq!(result.database_pages, 3);
    assert_eq!(result.frames_copied, 4);
    assert_eq!(main.durable, expected);
    assert!(wal.durable.is_empty());

    let operations = calls.get();
    for index in 1..=operations {
        for after in [false, true] {
            calls.set(0);
            let fault = Some((index, after));
            let mut main = CheckpointImage::new(&initial, &calls, fault);
            let mut wal = CheckpointImage::new(&log.bytes, &calls, fault);
            assert_eq!(
                checkpoint_sqlite_wal(&mut main, &mut wal, &mut [0; PAGE]),
                Err(Error::Storage(StorageError(81))),
                "fault {index}, after {after}",
            );
            for (main, wal) in [(&main.durable, &wal.durable), (&main.visible, &wal.visible)] {
                let mut restored_main = CheckpointImage::new(main, &calls, None);
                let mut restored_wal = CheckpointImage::new(wal, &calls, None);
                checkpoint_sqlite_wal(&mut restored_main, &mut restored_wal, &mut [0; PAGE])
                    .unwrap();
                assert_eq!(
                    restored_main.durable, expected,
                    "fault {index}, after {after}"
                );
                assert!(restored_wal.durable.is_empty());
            }
        }
    }
}

#[test]
fn checkpoint_rejects_inconsistent_page_one_before_touching_storage() {
    let original = image(PAGE, 2);
    let mut log = Log::new(PAGE, true, 3_007_000);
    log.push(1, 3, &original[..PAGE]);
    let calls = Cell::new(0);
    let mut main = CheckpointImage::new(&original, &calls, None);
    let mut wal = CheckpointImage::new(&log.bytes, &calls, None);
    assert_eq!(
        checkpoint_sqlite_wal(&mut main, &mut wal, &mut [0; PAGE]),
        Err(Error::Corrupt)
    );
    assert_eq!(calls.get(), 0);
}

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = PathBuf::from(format!(
            ".sqlite-wal-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn read(&self, name: &str) -> Vec<u8> {
        fs::read(self.0.join(name)).unwrap()
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn stock_sqlite_wal_snapshot() {
    let configured = std::env::var_os("KRYLITE_SQLITE3");
    let mut sqlite = configured
        .clone()
        .unwrap_or_else(|| OsString::from("sqlite3"));
    let path = PathBuf::from(&sqlite);
    if path.is_relative() && path.is_file() {
        sqlite = std::env::current_dir().unwrap().join(path).into_os_string();
    }
    for page_size in [512, 4096, 65536] {
        if !verify_stock_sqlite_wal(&sqlite, configured.is_some(), page_size) {
            return;
        }
    }
    println!("sqlite-wal-oracle: verified");
}

fn verify_stock_sqlite_wal(sqlite: &OsStr, explicit_cli: bool, page_size: usize) -> bool {
    let fixture = FixtureDir::new();
    fs::write(fixture.0.join("sqlite-init.sql"), []).unwrap();
    let blob_len = page_size * 8;
    let sql = format!(
        r#"
        PRAGMA page_size={page_size};
        PRAGMA auto_vacuum=FULL;
        VACUUM;
        CREATE TABLE items(id INTEGER PRIMARY KEY, note TEXT, payload BLOB);
        CREATE TABLE untouched(id INTEGER PRIMARY KEY, note TEXT);
        INSERT INTO items VALUES(1, 'baseline', zeroblob(16));
        INSERT INTO untouched VALUES(7, 'from-main');
        PRAGMA journal_mode=WAL;
        PRAGMA wal_autocheckpoint=0;
        UPDATE items SET note='first-commit' WHERE id=1;
        INSERT INTO items VALUES(2, 'growth', zeroblob({blob_len}));
        SELECT writefile('grow.db', readfile('fixture.db'));
        SELECT writefile('grow.wal', readfile('fixture.db-wal'));
        PRAGMA wal_checkpoint(FULL);
        SELECT writefile('grow-expected.db', readfile('fixture.db'));
        BEGIN;
        DELETE FROM items WHERE id=2;
        UPDATE items SET note='after-shrink' WHERE id=1;
        COMMIT;
        SELECT writefile('shrink.db', readfile('fixture.db'));
        SELECT writefile('shrink.wal', readfile('fixture.db-wal'));
        PRAGMA wal_checkpoint(TRUNCATE);
        SELECT writefile('shrink-expected.db', readfile('fixture.db'));
        PRAGMA integrity_check;
    "#
    );
    let output = match Command::new(sqlite)
        .current_dir(&fixture.0)
        .args([
            "-batch",
            "-bail",
            "-init",
            "sqlite-init.sql",
            "fixture.db",
            &sql,
        ])
        .output()
    {
        Err(error) if error.kind() == ErrorKind::NotFound && !explicit_cli => {
            eprintln!("sqlite-wal-oracle: skipped (sqlite3 was not found)");
            return false;
        }
        result => result.unwrap(),
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.lines().any(|line| line == "wal"), "{stdout}");
    assert_eq!(stdout.lines().last(), Some("ok"), "{stdout}");

    for (name, note, has_growth_row) in [
        ("grow", "first-commit", true),
        ("shrink", "after-shrink", false),
    ] {
        let main = fixture.read(&format!("{name}.db"));
        let wal = fixture.read(&format!("{name}.wal"));
        let expected = fixture.read(&format!("{name}-expected.db"));
        assert_eq!(main.len() < expected.len(), has_growth_row);
        assert_ne!(main.len(), expected.len());
        let calls = Cell::new(0);
        let mut main_target = CheckpointImage::new(&main, &calls, None);
        let mut wal_target = CheckpointImage::new(&wal, &calls, None);
        let mut scratch = vec![0; page_size];
        let checkpoint =
            checkpoint_sqlite_wal(&mut main_target, &mut wal_target, &mut scratch).unwrap();
        assert_eq!(
            checkpoint.database_pages as usize * page_size,
            expected.len()
        );
        assert_eq!(
            main_target.durable, expected,
            "checkpoint {name} ({page_size})"
        );
        assert!(wal_target.durable.is_empty());
        let complete_frames = (wal.len() - HEADER) / (FRAME_HEADER + page_size);
        assert!(complete_frames > 0);
        let mut index = vec![WalFrame::default(); complete_frames];
        let mut snapshot =
            WalSnapshot::open(&main[..], &wal[..], &mut scratch, &mut index).unwrap();
        let length = snapshot.byte_len().unwrap() as usize;
        assert_eq!(length, expected.len());
        let mut applied = vec![0; length];
        snapshot.read_exact_at(0, &mut applied).unwrap();
        assert_eq!(applied, expected, "{name}");

        let mut reader = snapshot.into_reader(vec![0; page_size * 2]).unwrap();
        let mut record = vec![0; blob_len + 128];
        let items = reader.find_table("items", &mut record).unwrap().unwrap();
        let row = reader
            .get(items.root_page, 1, &mut record)
            .unwrap()
            .unwrap();
        assert_eq!(
            row.values().nth(1).unwrap().unwrap(),
            SqliteValue::Text(note.as_bytes(), TextEncoding::Utf8)
        );
        assert_eq!(
            reader
                .get(items.root_page, 2, &mut record)
                .unwrap()
                .is_some(),
            has_growth_row
        );
        let untouched = reader
            .find_table("untouched", &mut record)
            .unwrap()
            .unwrap();
        let row = reader
            .get(untouched.root_page, 7, &mut record)
            .unwrap()
            .unwrap();
        assert_eq!(
            row.values().nth(1).unwrap().unwrap(),
            SqliteValue::Text(b"from-main", TextEncoding::Utf8)
        );
    }
    true
}
