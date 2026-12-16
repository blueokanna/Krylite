use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use krylite::sqlite::{
    BlobTarget, ReadAt, WalSnapshot, WalTransaction, WriteImage, overwrite_blob,
};
use krylite::{Error, StorageError};

const PAGE: usize = 4096;
const SALT: [u32; 2] = [0x9639_5aa1, 0x5320_68cc];
const DEFAULT_LEN: u64 = 1024 * 1024 + 251;
const TARGET: BlobTarget<'_> = BlobTarget {
    table: "T",
    rowid: 42,
    column: "BODY",
};

struct Image(File);

impl Image {
    fn open(path: &Path, create: bool) -> Self {
        Self(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(create)
                .truncate(false)
                .open(path)
                .unwrap(),
        )
    }
}

impl ReadAt for Image {
    fn byte_len(&self) -> Result<u64, StorageError> {
        self.0
            .metadata()
            .map(|meta| meta.len())
            .map_err(|_| StorageError(1))
    }

    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), StorageError> {
        self.0
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.0.read_exact(bytes))
            .map_err(|_| StorageError(1))
    }
}

impl WriteImage for Image {
    fn set_len(&mut self, len: u64) -> Result<(), StorageError> {
        self.0.set_len(len).map_err(|_| StorageError(1))
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.0
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.0.write_all(bytes))
            .map_err(|_| StorageError(1))
    }

    fn sync(&mut self) -> Result<(), StorageError> {
        self.0.sync_all().map_err(|_| StorageError(1))
    }
}

struct Pattern {
    len: u64,
    read: u64,
    fail_at: u64,
}

impl Pattern {
    fn new(len: u64) -> Self {
        Self {
            len,
            read: 0,
            fail_at: u64::MAX,
        }
    }
}

impl ReadAt for Pattern {
    fn byte_len(&self) -> Result<u64, StorageError> {
        Ok(self.len)
    }

    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), StorageError> {
        assert_eq!(offset, self.read);
        assert!(bytes.len() <= PAGE && offset + bytes.len() as u64 <= self.len);
        if offset >= self.fail_at {
            return Err(StorageError(57));
        }
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = pattern_byte(offset + index as u64);
        }
        self.read += bytes.len() as u64;
        Ok(())
    }
}

struct Fixture {
    path: PathBuf,
    cleanup: bool,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = PathBuf::from(format!(
            ".sqlite-blob-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self {
            path,
            cleanup: true,
        }
    }

    fn files(&self) -> (Image, Image) {
        (
            Image::open(&self.path.join("blob.db"), false),
            Image::open(&self.path.join("blob.db-wal"), true),
        )
    }

    fn cli(&self, sqlite: &OsString, sql: &str) -> String {
        checked(
            Command::new(sqlite)
                .current_dir(&self.path)
                .args([
                    "-batch",
                    "-bail",
                    "-init",
                    "sqlite-init.sql",
                    "blob.db",
                    sql,
                ])
                .output()
                .unwrap(),
        )
    }

    fn seed(&self, sqlite: &OsString, page: usize, schema: &str, data: &str) {
        for name in ["blob.db", "sqlite-init.sql"] {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.path.join(name))
                .unwrap();
        }
        self.cli(sqlite, &format!("PRAGMA page_size={page}; PRAGMA auto_vacuum=NONE; PRAGMA cache_size=-1024; PRAGMA journal_mode=WAL; {schema}; {data};"));
        assert!(!self.path.join("blob.db-shm").exists());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn checked(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .replace("\r\n", "\n")
}

fn sqlite() -> Option<OsString> {
    let configured = std::env::var_os("KRYLITE_SQLITE3");
    let mut sqlite = configured
        .clone()
        .unwrap_or_else(|| OsString::from("sqlite3"));
    let path = Path::new(&sqlite);
    if path.is_relative() && path.is_file() {
        sqlite = std::env::current_dir().unwrap().join(path).into_os_string();
    }
    match Command::new(&sqlite).arg("--version").output() {
        Err(error) if error.kind() == ErrorKind::NotFound && configured.is_none() => {
            eprintln!("sqlite-blob-oracle: skipped (sqlite3 was not found)");
            None
        }
        output => {
            checked(output.unwrap());
            Some(sqlite)
        }
    }
}

fn pattern_byte(offset: u64) -> u8 {
    ((offset * 37) ^ (offset >> 9) ^ (offset >> 17)) as u8
}

fn verify_hex(fixture: &Fixture, sqlite: &OsString, len: u64) {
    let hex = fixture.cli(sqlite, "SELECT hex(body) FROM t WHERE rowid=42;");
    let bytes = hex.strip_suffix('\n').unwrap().as_bytes();
    assert_eq!(bytes.len() as u64, 2 * len);
    const HEX: &[u8] = b"0123456789ABCDEF";
    for (offset, &actual) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let byte = usize::from(pattern_byte(offset as u64));
        assert_eq!(actual, [HEX[byte >> 4], HEX[byte & 15]], "byte {offset}");
    }
}

fn verify_bytes(fixture: &Fixture, len: u64, python: &OsString) {
    let verify = r#"
import sqlite3
import sys

with sqlite3.connect('blob.db') as database:
    database.execute('PRAGMA cache_size=-1024')
    with database.blobopen('t', 'body', 42, readonly=True) as blob:
        assert len(blob) == int(sys.argv[1])
        offset = 0
        while data := blob.read(8192):
            expected = bytes(((i * 37) ^ (i >> 9) ^ (i >> 17)) & 255 for i in range(offset, offset + len(data)))
            assert data == expected, offset
            offset += len(data)
        assert offset == len(blob)
"#;
    checked(
        Command::new(python)
            .current_dir(&fixture.path)
            .arg("-c")
            .arg(verify)
            .arg(len.to_string())
            .output()
            .unwrap(),
    );
}

fn seed_large_fixture(fixture: &Fixture, sqlite: &OsString, len: u64) {
    // SQLite can stream a trailing zeroblob in a single-row INSERT.
    fixture.seed(sqlite, PAGE,
        "CREATE TABLE t (label TEXT, id INTEGER PRIMARY KEY, body BLOB); CREATE TABLE other (body BLOB)",
        &format!("INSERT INTO t VALUES ('replace',42,zeroblob({len})); INSERT INTO t VALUES ('keep',-7,x'010203'); INSERT INTO other VALUES(x'aa'); WITH RECURSIVE n(i) AS (VALUES(100) UNION ALL SELECT i+1 FROM n WHERE i<227) INSERT INTO t SELECT 'unchanged',i,zeroblob(50) FROM n"));
}

fn update_large_fixture(fixture: &Fixture, len: u64) {
    let (mut main, mut wal) = fixture.files();
    let mut source = Pattern::new(len);
    let mut page = [0; PAGE];
    let mut schema = [0; 512];
    overwrite_blob(
        &mut main,
        &mut wal,
        TARGET,
        &mut source,
        &mut page,
        &mut schema,
        SALT,
    )
    .unwrap();
    assert_eq!(source.read, len);
    assert!(wal.byte_len().unwrap() >= len);
}

fn verify_large_fixture(fixture: &Fixture, sqlite: &OsString, len: u64, python: Option<&OsString>) {
    assert_eq!(fixture.cli(sqlite, "PRAGMA cache_size=-1024; PRAGMA integrity_check; SELECT label, id, length(body) FROM t WHERE id=42; SELECT label,id,hex(body) FROM t WHERE id=-7; SELECT count(*),min(id),max(id),sum(length(body)) FROM t WHERE id>=100; SELECT hex(body) FROM other;"),
        format!("ok\nreplace|42|{len}\nkeep|-7|010203\n128|100|227|6400\nAA\n"));
    if let Some(python) = python {
        verify_bytes(fixture, len, python);
    } else {
        verify_hex(fixture, sqlite, len);
    }
    eprintln!("sqlite-blob-oracle: verified ({len} bytes)");
}

#[test]
fn stock_sqlite_blob_overwrite() {
    let Some(sqlite) = sqlite() else { return };
    let fixture = Fixture::new();
    seed_large_fixture(&fixture, &sqlite, DEFAULT_LEN);
    update_large_fixture(&fixture, DEFAULT_LEN);
    verify_large_fixture(&fixture, &sqlite, DEFAULT_LEN, None);
}

#[test]
#[ignore = "requires a shared fixture directory and explicit phase"]
fn sqlite_blob_cap_worker() {
    let fixture = Fixture {
        path: PathBuf::from(
            std::env::var_os("KRYLITE_SQLITE_BLOB_FIXTURE")
                .expect("set KRYLITE_SQLITE_BLOB_FIXTURE"),
        ),
        cleanup: false,
    };
    let len = std::env::var("KRYLITE_SQLITE_BLOB_BYTES")
        .expect("set KRYLITE_SQLITE_BLOB_BYTES")
        .parse::<u64>()
        .unwrap();
    assert!(len >= PAGE as u64 * 4);
    let phase = std::env::var("KRYLITE_SQLITE_BLOB_PHASE").expect("set KRYLITE_SQLITE_BLOB_PHASE");
    match phase.as_str() {
        "seed" => {
            let sqlite = sqlite().expect("seed requires sqlite3");
            fs::create_dir_all(&fixture.path).unwrap();
            seed_large_fixture(&fixture, &sqlite, len);
        }
        "update" => {
            update_large_fixture(&fixture, len);
            eprintln!("sqlite-blob-write: completed ({len} bytes)");
        }
        "verify" => {
            let sqlite = sqlite().expect("verify requires sqlite3");
            let python = std::env::var_os("KRYLITE_SQLITE_BLOB_PYTHON")
                .expect("set KRYLITE_SQLITE_BLOB_PYTHON to Python 3.11+");
            verify_large_fixture(&fixture, &sqlite, len, Some(&python));
        }
        _ => panic!("KRYLITE_SQLITE_BLOB_PHASE must be seed, update, or verify"),
    }
}

#[test]
fn retry_after_partial_source_read_keeps_existing_image_until_commit() {
    let Some(sqlite) = sqlite() else { return };
    const LEN: u64 = 15_003;
    let fixture = Fixture::new();
    fixture.seed(
        &sqlite,
        PAGE,
        "CREATE TABLE t (body BLOB)",
        &format!("INSERT INTO t(rowid,body) VALUES(42,zeroblob({LEN}))"),
    );
    let (mut main, mut wal) = fixture.files();
    let mut page = [0; PAGE];
    let mut schema = [0; 512];
    assert_eq!(
        overwrite_blob(
            &mut main,
            &mut wal,
            TARGET,
            &mut Pattern::new(LEN - 1),
            &mut page,
            &mut schema,
            SALT
        ),
        Err(Error::InvalidValue)
    );
    assert_eq!(wal.byte_len(), Ok(0));
    WalTransaction::begin(&mut main, &mut wal, &mut page, SALT)
        .unwrap()
        .rollback()
        .unwrap();
    assert_eq!(wal.byte_len(), Ok(32));
    let mut failing = Pattern {
        fail_at: PAGE as u64,
        ..Pattern::new(LEN)
    };
    assert_eq!(
        overwrite_blob(
            &mut main,
            &mut wal,
            TARGET,
            &mut failing,
            &mut page,
            &mut schema,
            SALT
        ),
        Err(Error::Storage(StorageError(57)))
    );
    assert!(failing.read >= PAGE as u64);
    assert!(wal.byte_len().unwrap() > 32);
    {
        let (main_copy, wal_copy) = fixture.files();
        // An empty index succeeds only when the scanner finds no committed frames.
        WalSnapshot::open(main_copy, wal_copy, &mut page, &mut []).unwrap();
    }
    overwrite_blob(
        &mut main,
        &mut wal,
        TARGET,
        &mut Pattern::new(LEN),
        &mut page,
        &mut schema,
        SALT,
    )
    .unwrap();
    let committed_wal = wal.byte_len().unwrap();
    assert_eq!(
        overwrite_blob(
            &mut main,
            &mut wal,
            TARGET,
            &mut Pattern::new(LEN),
            &mut page,
            &mut schema,
            SALT
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(wal.byte_len().unwrap(), committed_wal);
    drop((main, wal));
    assert_eq!(
        fixture.cli(
            &sqlite,
            "PRAGMA integrity_check; SELECT length(body) FROM t WHERE rowid=42;"
        ),
        format!("ok\n{LEN}\n")
    );
    verify_hex(&fixture, &sqlite, LEN);
}

#[test]
fn refuses_schema_objects_and_unsupported_columns_before_staging() {
    let Some(sqlite) = sqlite() else { return };
    for (schema, value, expected) in [
        (
            "CREATE TABLE t (body BLOB); CREATE INDEX i ON t (body)",
            "x'0123'",
            Error::Unsupported,
        ),
        (
            "CREATE TABLE t (body BLOB); CREATE TRIGGER tr AFTER UPDATE ON t BEGIN SELECT 1; END",
            "x'0123'",
            Error::Unsupported,
        ),
        (
            "CREATE TABLE t (body CHECK (length(body)=2))",
            "x'0123'",
            Error::Unsupported,
        ),
        ("CREATE TABLE t (body BLOB)", "'ab'", Error::InvalidValue),
    ] {
        let fixture = Fixture::new();
        fixture.seed(
            &sqlite,
            PAGE,
            schema,
            &format!("INSERT INTO t(rowid,body) VALUES(42,{value})"),
        );
        let (mut main, mut wal) = fixture.files();
        let mut source = Pattern::new(2);
        assert_eq!(
            overwrite_blob(
                &mut main,
                &mut wal,
                TARGET,
                &mut source,
                &mut [0; PAGE],
                &mut [0; 512],
                SALT
            ),
            Err(expected)
        );
        assert_eq!(source.read, 0);
        assert_eq!(wal.byte_len(), Ok(0));
    }
}

#[test]
fn validates_streamed_header_and_preserves_bytes_after_the_blob() {
    let Some(sqlite) = sqlite() else { return };
    let fixture = Fixture::new();
    // This 512-byte format places only 39 bytes of this record on its leaf page.
    const LEN: u64 = 508 * 20 - 105;
    let columns = (0..96).map(|i| format!(", c{i}")).collect::<String>();
    fixture.seed(&sqlite, 512, &format!("CREATE TABLE t (body BLOB, label TEXT{columns})"),
        &format!("INSERT INTO t(rowid,body,label) VALUES(42,zeroblob({LEN}),'tail'),(43,x'00000000','next')"));
    let (mut main, mut wal) = fixture.files();
    let mut page = [0; 512];
    let mut schema = [0; 1024];
    overwrite_blob(
        &mut main,
        &mut wal,
        TARGET,
        &mut Pattern::new(LEN),
        &mut page,
        &mut schema,
        SALT,
    )
    .unwrap();
    drop((main, wal));
    assert_eq!(
        fixture.cli(
            &sqlite,
            "PRAGMA integrity_check; SELECT label, length(body) FROM t ORDER BY rowid;"
        ),
        format!("ok\ntail|{LEN}\nnext|4\n")
    );
    verify_hex(&fixture, &sqlite, LEN);

    let (mut main, mut wal) = fixture.files();
    overwrite_blob(
        &mut main,
        &mut wal,
        BlobTarget {
            rowid: 43,
            ..TARGET
        },
        &mut Pattern::new(4),
        &mut page,
        &mut schema,
        SALT,
    )
    .unwrap();
    drop((main, wal));
    assert_eq!(fixture.cli(&sqlite, "PRAGMA integrity_check; SELECT hex(body),label FROM t WHERE rowid=43; SELECT label, length(body) FROM t WHERE rowid=42;"), format!("ok\n00254A6F|next\ntail|{LEN}\n"));
}

#[test]
fn rejects_a_nonterminal_overflow_chain_before_staging() {
    let Some(sqlite) = sqlite() else { return };
    const LEN: u64 = 40_000;
    let fixture = Fixture::new();
    fixture.seed(
        &sqlite,
        PAGE,
        "CREATE TABLE t (body BLOB)",
        &format!("INSERT INTO t(rowid,body) VALUES(42,zeroblob({LEN}))"),
    );
    let (mut main, mut wal) = fixture.files();
    let len = main.byte_len().unwrap();
    let terminal = len - PAGE as u64;
    let mut link = [0xff; 4];
    main.read_exact_at(terminal, &mut link).unwrap();
    assert_eq!(link, [0; 4]);
    main.write_all_at(terminal, &((len / PAGE as u64) as u32).to_be_bytes())
        .unwrap();
    let mut source = Pattern::new(LEN);
    assert_eq!(
        overwrite_blob(
            &mut main,
            &mut wal,
            TARGET,
            &mut source,
            &mut [0; PAGE],
            &mut [0; 512],
            SALT
        ),
        Err(Error::Corrupt)
    );
    assert_eq!(source.read, 0);
    assert_eq!(wal.byte_len(), Ok(0));
}

#[test]
fn rejects_conflicting_target_schema_identity() {
    let Some(sqlite) = sqlite() else { return };
    for (before, after) in [
        (b"tableoo\x03CREATE TABLE o", b"tableoo\x02CREATE TABLE o"),
        (b"tablett\x02CREATE TABLE t", b"tablett\x02CREATE TABLE z"),
        (b"tableoo\x03CREATE TABLE o", b"tableTT\x03CREATE TABLE T"),
    ] {
        let fixture = Fixture::new();
        fixture.seed(
            &sqlite,
            PAGE,
            "CREATE TABLE t (body BLOB); CREATE TABLE o (body BLOB)",
            "INSERT INTO t (rowid,body) VALUES(42,x'0123')",
        );
        let (mut main, mut wal) = fixture.files();
        let mut page = [0; PAGE];
        main.read_exact_at(0, &mut page).unwrap();
        let offset = page
            .windows(before.len())
            .position(|window| window == before)
            .unwrap();
        main.write_all_at(offset as u64, after).unwrap();
        let mut source = Pattern::new(2);
        assert_eq!(
            overwrite_blob(
                &mut main,
                &mut wal,
                TARGET,
                &mut source,
                &mut [0; PAGE],
                &mut [0; 512],
                SALT
            ),
            Err(Error::Corrupt)
        );
        assert_eq!(source.read, 0);
        assert_eq!(wal.byte_len(), Ok(0));
    }
}
