use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::process::Command;

use krylite::sqlite::{
    ReadAt, SqliteImageWriter, SqliteWriteBatch, WalFrame, WalSnapshot, WalTransaction, WriteImage,
    checkpoint_sqlite_wal, checkpoint_sqlite_wal_indexed,
};
use krylite::{Affinity, Column, Error, Schema, Statement, StorageError, Value};

const PAGE: usize = 512;
const WAL_HEADER: usize = 32;
const FRAME_HEADER: usize = 24;
const SALT: [u32; 2] = [0x384b_ed71, 0x98a2_1dc4];
const POWER_OFF: StorageError = StorageError(77);

#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Pair {
    main: Vec<u8>,
    wal: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum File {
    Main,
    Wal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Write(u64, usize),
    Resize(u64),
    Sync,
}

#[derive(Clone, Copy, Debug)]
enum Persistence {
    Lost,
    Full,
    OnlyLast,
    Prefix(usize),
    Suffix(usize),
}

impl Op {
    fn outcomes(self) -> Vec<Persistence> {
        use Persistence::*;
        let mut cases = vec![Lost, Full];
        if self != Self::Sync {
            cases.push(OnlyLast);
        }
        if let Self::Write(_, len) = self {
            let cuts = match len {
                4 => &[1, 2, 3][..],
                FRAME_HEADER => &[1, 4, 8, 16, 23],
                WAL_HEADER => &[1, 8, 16, 24, 31],
                PAGE => &[1, 28, 31, 100, 256, PAGE - 1],
                _ => panic!("unexpected write size {len}"),
            };
            for &n in cuts {
                cases.extend([Prefix(n), Suffix(n)]);
            }
        }
        cases
    }
}

// One clock orders both files. Once power fails even best-effort cleanup fails.
struct Clock {
    trace: RefCell<Vec<(File, Op)>>,
    cut: usize,
    outcome: Persistence,
}

struct Device<'a> {
    clock: &'a Clock,
    file: File,
    live: Vec<u8>,
    stable: Vec<u8>,
}

impl<'a> Device<'a> {
    fn new(clock: &'a Clock, file: File, bytes: &[u8]) -> Self {
        Self {
            clock,
            file,
            live: bytes.to_vec(),
            stable: bytes.to_vec(),
        }
    }

    fn apply(&mut self, op: Op, data: &[u8]) -> Result<(), StorageError> {
        let mut trace = self.clock.trace.borrow_mut();
        if trace.len() == self.clock.cut {
            return Err(POWER_OFF);
        }
        trace.push((self.file, op));
        let interrupted = trace.len() == self.clock.cut;
        let mut bytes = data;
        let mut start = 0;
        if interrupted {
            match self.clock.outcome {
                Persistence::Lost => return Err(POWER_OFF),
                Persistence::Full => (),
                // Reorder the last write or atomic length change ahead of dirty data.
                Persistence::OnlyLast => self.live.clone_from(&self.stable),
                Persistence::Prefix(n) => bytes = &data[..n],
                Persistence::Suffix(n) => {
                    start = n as u64;
                    bytes = &data[n..];
                }
            }
        }
        match op {
            Op::Write(offset, _) => self.live.write_all_at(offset + start, bytes)?,
            Op::Resize(len) => WriteImage::set_len(&mut self.live, len)?,
            Op::Sync => (),
        }
        if interrupted || op == Op::Sync {
            self.stable.clone_from(&self.live);
        }
        if interrupted { Err(POWER_OFF) } else { Ok(()) }
    }
}

impl ReadAt for Device<'_> {
    fn byte_len(&self) -> Result<u64, StorageError> {
        self.live.byte_len()
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), StorageError> {
        self.live.read_exact_at(offset, buf)
    }
}

impl WriteImage for Device<'_> {
    fn set_len(&mut self, len: u64) -> Result<(), StorageError> {
        self.apply(Op::Resize(len), &[])
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.apply(Op::Write(offset, bytes.len()), bytes)
    }

    fn sync(&mut self) -> Result<(), StorageError> {
        self.apply(Op::Sync, &[])
    }
}

fn row(id: i64, tag: &str, size: usize) -> Vec<Value> {
    let data = (0..size).map(|n| (n * 17 + size) as u8).collect();
    vec![
        Value::Integer(id),
        Value::Text(tag.into()),
        Value::Blob(data),
    ]
}

fn rows(version: u8) -> Vec<Vec<Value>> {
    let mut rows = vec![match version {
        0 => row(1, "base", 10),
        1 => row(1, "first", 768),
        2 => row(1, "second", 1133),
        _ => unreachable!(),
    }];
    if version < 2 {
        rows.push(row(2, "deleted", 600));
    }
    rows.push(row(3, "unchanged", 32));
    if version >= 1 {
        rows.push(row(4, "prefix", 630));
    }
    if version == 2 {
        rows.push(row(5, "added", 1297));
    }
    rows
}

fn base() -> Pair {
    let mut pair = Pair::default();
    let schema = Schema::new(
        vec![
            Column::new("id", Affinity::Integer),
            Column::new("tag", Affinity::Text),
            Column::new("body", Affinity::Blob),
        ],
        0,
    )
    .unwrap();
    let mut writer = SqliteImageWriter::begin(&mut pair.main, PAGE, 2048).unwrap();
    writer
        .add_table("items", &schema, |out| {
            for (id, mut record) in rows(0).into_iter().enumerate() {
                record[0] = Value::Null;
                out.append(id as i64 + 1, &record)?;
            }
            Ok(())
        })
        .unwrap();
    writer.finish().unwrap();
    pair.main[18..20].fill(2);
    pair
}

fn commit(
    main: &mut impl ReadAt,
    wal: &mut (impl ReadAt + WriteImage),
    version: u8,
) -> krylite::Result<()> {
    let mut index = [WalFrame::default(); 64];
    let mut tx = SqliteWriteBatch::begin(main, wal, &mut index, SALT, 32)?;
    let mut execute = |sql, args: &[Value]| -> krylite::Result<()> {
        assert_eq!(
            tx.execute(&Statement::prepare(sql)?, args, &mut [0; 2048])?,
            1
        );
        Ok(())
    };
    if version == 2 {
        execute("DELETE FROM items WHERE id=2", &[])?;
    }
    let expected = rows(version);
    execute(
        "UPDATE items SET tag=?,body=? WHERE id=1",
        &expected[0][1..],
    )?;
    execute("INSERT INTO items VALUES (?,?,?)", expected.last().unwrap())?;
    assert!(tx.dirty_pages() >= 4);
    tx.commit()
}

fn abandon_tail(pair: &mut Pair) {
    let mut tx =
        WalTransaction::begin(&mut pair.main, &mut pair.wal, &mut [0; PAGE], SALT).unwrap();
    tx.append_page(2, &[0xaa; PAGE]).unwrap();
    pair.wal.extend([0xbb; 85]);
}

// Compare every logical page as well as every SQL value, including overflow bytes.
fn read(pair: &Pair, version: u8) -> Vec<u8> {
    let mut index = [WalFrame::default(); 64];
    let mut snapshot =
        WalSnapshot::open(&pair.main[..], &pair.wal[..], &mut [0; PAGE], &mut index).unwrap();
    let mut bytes = vec![0; snapshot.page_count() as usize * PAGE];
    snapshot.read_exact_at(0, &mut bytes).unwrap();
    let mut reader = snapshot.into_reader([0; PAGE]).unwrap();
    let mut actual = Vec::new();
    Statement::prepare("SELECT id,tag,body FROM items ORDER BY id")
        .unwrap()
        .query_sqlite(&mut reader, &[], &mut [0; 2048], |row| {
            actual.push(row.to_vec());
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(actual, rows(version));
    bytes
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Commit(u8),
    Checkpoint(Option<usize>),
}

impl Action {
    fn run(
        self,
        main: &mut (impl ReadAt + WriteImage),
        wal: &mut (impl ReadAt + WriteImage),
    ) -> krylite::Result<()> {
        match self {
            Self::Commit(version) => commit(main, wal, version),
            Self::Checkpoint(None) => checkpoint_sqlite_wal(main, wal, &mut [0; PAGE]).map(|_| ()),
            Self::Checkpoint(Some(slots)) => checkpoint_sqlite_wal_indexed(
                main,
                wal,
                &mut [0; PAGE],
                &mut [WalFrame::default(); 64][..slots],
            )
            .map(|_| ()),
        }
    }

    fn simulate(
        self,
        input: &Pair,
        cut: usize,
        outcome: Persistence,
    ) -> (krylite::Result<()>, Pair, Vec<(File, Op)>) {
        let clock = Clock {
            trace: RefCell::new(Vec::new()),
            cut,
            outcome,
        };
        let mut main = Device::new(&clock, File::Main, &input.main);
        let mut wal = Device::new(&clock, File::Wal, &input.wal);
        let result = self.run(&mut main, &mut wal);
        if result.is_ok() {
            assert_eq!(main.live, main.stable);
            assert_eq!(wal.live, wal.stable);
        }
        (
            result,
            Pair {
                main: main.stable,
                wal: wal.stable,
            },
            clock.trace.into_inner(),
        )
    }
}

fn exercise(action: Action, input: &Pair, cases: &mut BTreeMap<Pair, u8>) -> Pair {
    let (result, complete, trace) = action.simulate(input, usize::MAX, Persistence::Full);
    result.unwrap();
    let version = match action {
        Action::Commit(v) => v,
        Action::Checkpoint(_) => 2,
    };
    let old = read(
        input,
        if matches!(action, Action::Commit(_)) {
            version - 1
        } else {
            version
        },
    );
    let new = read(&complete, version);
    match action {
        Action::Commit(_) => {
            assert_ne!(old, new);
            assert_eq!(input.main, complete.main);
            assert!(trace.ends_with(&[
                (File::Wal, Op::Sync),
                (
                    File::Wal,
                    Op::Write((complete.wal.len() - PAGE - FRAME_HEADER + 4) as u64, 4)
                ),
                (File::Wal, Op::Sync)
            ]));
            if !input.wal.is_empty() {
                assert!(matches!(
                    &trace[..2],
                    [(File::Wal, Op::Resize(_)), (File::Wal, Op::Sync)]
                ));
            }
        }
        Action::Checkpoint(_) => {
            assert_eq!(old, new);
            assert!(complete.wal.is_empty());
            assert_eq!(trace[0], (File::Wal, Op::Sync));
            assert!(trace.contains(&(File::Main, Op::Resize(new.len() as u64))));
            assert!(trace.ends_with(&[
                (File::Main, Op::Sync),
                (File::Wal, Op::Resize(0)),
                (File::Wal, Op::Sync)
            ]));
        }
    }
    let mut count = 0;
    for (i, &(_, op)) in trace.iter().enumerate() {
        for outcome in op.outcomes() {
            count += 1;
            let context = format!("{action:?} cut {} at {:?} {outcome:?}", i + 1, trace[i]);
            let (result, mut crash, events) = action.simulate(input, i + 1, outcome);
            assert_eq!(events, trace[..=i], "{context}");
            let publishing = matches!(action, Action::Commit(_)) && i >= trace.len() - 2;
            let error = if publishing {
                Error::Indeterminate(POWER_OFF)
            } else {
                Error::Storage(POWER_OFF)
            };
            assert_eq!(result, Err(error), "{context}");
            // The small fixture's big-endian commit marker changes only the last byte.
            let committed = matches!(action, Action::Checkpoint(_))
                || (publishing
                    && matches!(
                        outcome,
                        Persistence::Full | Persistence::OnlyLast | Persistence::Suffix(_)
                    ));
            let visible = if committed { version } else { version - 1 };
            if let Some(previous) = cases.insert(crash.clone(), visible) {
                assert_eq!(previous, visible, "{context}");
            }
            // A torn first header is invalid. Only the known-empty generation can be
            // restored here. SQLite independently opens the untouched crash pair.
            if input.wal.is_empty()
                && !crash.wal.is_empty()
                && !crash.wal.starts_with(&complete.wal[..WAL_HEADER])
            {
                assert!(
                    matches!(
                        WalSnapshot::open(&crash.main[..], &crash.wal[..], &mut [0; PAGE], &mut []),
                        Err(Error::Corrupt)
                    ),
                    "{context}"
                );
                crash.wal.clear();
            }
            assert_eq!(
                &read(&crash, visible),
                if committed { &new } else { &old },
                "{context}"
            );
            if !committed {
                action.run(&mut crash.main, &mut crash.wal).unwrap();
                assert_eq!(crash.wal, complete.wal, "{context}");
            }
            let retry = match action {
                Action::Commit(_) => Action::Checkpoint(Some(2)),
                _ => action,
            };
            retry.run(&mut crash.main, &mut crash.wal).unwrap();
            assert!(crash.wal.is_empty(), "{context}");
            assert_eq!(crash.main, new, "{context}");
        }
    }
    eprintln!(
        "{action:?}: {} operations, {count} crash cases",
        trace.len()
    );
    complete
}

fn matrix(base: Pair) -> BTreeMap<Pair, u8> {
    let mut cases = BTreeMap::new();
    let mut prefix = exercise(Action::Commit(1), &base, &mut cases);
    abandon_tail(&mut prefix);
    let mut full = exercise(Action::Commit(2), &prefix, &mut cases);
    abandon_tail(&mut full);
    let size = read(&full, 2).len();
    assert!(size > full.main.len() && size < 256 * PAGE);
    for slots in [None, Some(0), Some(2), Some(64)] {
        exercise(Action::Checkpoint(slots), &full, &mut cases);
    }
    // An overextended physical base (e.g. abandoned growth) must shrink on replay.
    full.main.resize(size + PAGE * 2, 0xcc);
    exercise(Action::Checkpoint(Some(2)), &full, &mut cases);
    cases
}

#[test]
fn power_loss_during_sql_publication_and_checkpoint_retries() {
    matrix(base());
}

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Directory {
    fn new(label: &str) -> Self {
        let path = PathBuf::from(format!(".sqlite-{label}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let dir = Self(path);
        fs::write(dir.0.join("init.sql"), []).unwrap();
        dir
    }

    fn run(&self, sqlite: &std::ffi::OsStr, db: &str, sql: &str) -> String {
        let output = Command::new(sqlite)
            .current_dir(&self.0)
            .args(["-batch", "-bail", "-init", "init.sql", db, sql])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{db}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n")
    }

    fn indexed_base(&self, sqlite: &std::ffi::OsStr) -> Pair {
        let mut indexed = base();
        fs::write(self.0.join("base.db"), &indexed.main).unwrap();
        self.run(
            sqlite,
            "base.db",
            "CREATE UNIQUE INDEX tags ON items(tag); PRAGMA wal_checkpoint(TRUNCATE);",
        );
        indexed.main = fs::read(self.0.join("base.db")).unwrap();
        indexed
    }
}

const VERIFY: &str = "PRAGMA integrity_check;\nSELECT id,tag,quote(body) FROM items ORDER BY id;";

fn expected_rows(version: u8) -> String {
    let mut expected = String::from("ok\n");
    for row in rows(version) {
        let [Value::Integer(id), Value::Text(tag), Value::Blob(data)] = row.as_slice() else {
            unreachable!()
        };
        write!(expected, "{id}|{tag}|X'").unwrap();
        for byte in data {
            write!(expected, "{byte:02X}").unwrap();
        }
        expected.push_str("'\n");
    }
    expected
}

#[test]
fn sqlite_recovers_every_distinct_indexed_crash_image() {
    let Some(sqlite) = std::env::var_os("KRYLITE_SQLITE3") else {
        eprintln!("set KRYLITE_SQLITE3 for the stock SQLite recovery oracle");
        return;
    };
    let dir = Directory::new("power-loss");
    let mut cases = matrix(dir.indexed_base(&sqlite));

    // Cross 255 pages so either half of a torn marker can be nonzero. Both
    // partial counts must fail the checksum, even with the full payload synced.
    dir.run(
        &sqlite,
        "base.db",
        "CREATE TABLE pad(id INTEGER PRIMARY KEY, data BLOB);
        INSERT INTO pad VALUES(1,zeroblob(131072)); PRAGMA wal_checkpoint(TRUNCATE);",
    );
    let large = Pair {
        main: fs::read(dir.0.join("base.db")).unwrap(),
        wal: Vec::new(),
    };
    let action = Action::Commit(1);
    let (result, complete, trace) = action.simulate(&large, usize::MAX, Persistence::Full);
    result.unwrap();
    let marker = complete.wal.len() - PAGE - FRAME_HEADER + 4;
    let pages = read(&complete, 1).len() / PAGE;
    for outcome in [Persistence::Prefix(3), Persistence::Suffix(3)] {
        let (result, mut crash, _) = action.simulate(&large, trace.len() - 1, outcome);
        assert_eq!(result, Err(Error::Indeterminate(POWER_OFF)));
        let torn = u32::from_be_bytes(crash.wal[marker..marker + 4].try_into().unwrap());
        assert!((1..pages).contains(&(torn as usize)));
        assert_eq!(read(&crash, 0), large.main);
        cases.insert(crash.clone(), 0);
        action.run(&mut crash.main, &mut crash.wal).unwrap();
        assert_eq!(crash.wal, complete.wal);
    }
    let mut script = String::new();
    let mut expected = String::new();
    // Separate paths prevent SHM or SQLite's last-close checkpoint contaminating
    // another case. One batch keeps process creation bounded on Windows.
    for (i, (pair, &version)) in cases.iter().enumerate() {
        fs::write(dir.0.join(format!("{i}.db")), &pair.main).unwrap();
        fs::write(dir.0.join(format!("{i}.db-wal")), &pair.wal).unwrap();
        writeln!(script, ".open {i}.db\n{VERIFY}").unwrap();
        expected.push_str(&expected_rows(version));
    }
    fs::write(dir.0.join("verify.sql"), script).unwrap();
    let actual = dir.run(&sqlite, ":memory:", ".read verify.sql");
    for (i, (got, want)) in actual.lines().zip(expected.lines()).enumerate() {
        assert_eq!(got, want, "SQLite output line {}", i + 1);
    }
    assert_eq!(actual.len(), expected.len());
    eprintln!(
        "SQLite integrity and exact rows verified on {} distinct crash pairs",
        cases.len()
    );
}

// These cuts interrupt a writer with the OS and its file cache still running.
mod process_crash {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write as _};
    use std::process::{self, Child, Stdio};
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Stage {
        Header,
        FrameHeader,
        Frame,
        TailTrim,
        TailSync,
        BeforeFramesSync,
        FramesSync,
        Marker,
        CommitSync,
        CheckpointSync,
        MainResize,
        MainPage,
        BeforeMainSync,
        MainSync,
        Reset,
        ResetSync,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Stop {
        Exit,
        Kill,
    }

    use Action::{Checkpoint, Commit};
    use Stage::*;
    use Stop::*;

    const EXIT_CODE: i32 = 86;
    const CASE_ENV: &str = "KRYLITE_SQLITE_CRASH_CASE";
    // A completed marker write is visible through the OS cache even before CommitSync.
    const CASES: &[(Action, Stage, Stop, u8)] = &[
        (Commit(1), Header, Exit, 0),
        (Commit(1), FrameHeader, Kill, 0),
        (Commit(1), Frame, Exit, 0),
        (Commit(1), FramesSync, Exit, 0),
        (Commit(1), Marker, Exit, 1),
        (Commit(1), CommitSync, Exit, 1),
        (Commit(2), TailTrim, Kill, 1),
        (Commit(2), TailSync, Exit, 1),
        (Commit(2), Frame, Kill, 1),
        (Commit(2), BeforeFramesSync, Exit, 1),
        (Commit(2), FramesSync, Kill, 1),
        (Commit(2), Marker, Kill, 2),
        (Commit(2), CommitSync, Kill, 2),
        (Checkpoint(None), CheckpointSync, Exit, 2),
        (Checkpoint(None), MainResize, Kill, 2),
        (Checkpoint(None), MainPage, Exit, 2),
        (Checkpoint(Some(2)), MainPage, Kill, 2),
        (Checkpoint(Some(2)), BeforeMainSync, Exit, 2),
        (Checkpoint(Some(2)), MainSync, Kill, 2),
        (Checkpoint(Some(2)), Reset, Exit, 2),
        (Checkpoint(Some(2)), ResetSync, Kill, 2),
    ];

    struct Disk {
        file: fs::File,
        kind: File,
        last: Option<Stage>,
        cut: Option<(Stage, Stop)>,
    }

    impl Disk {
        fn new(name: &str, kind: File) -> Self {
            Self {
                file: fs::File::create_new(name).unwrap(),
                kind,
                last: None,
                cut: None,
            }
        }

        fn reached(&mut self, stage: Stage) {
            self.last = Some(stage);
            let Some((target, stop)) = self.cut else {
                return;
            };
            if stage != target {
                return;
            }
            fs::File::create_new(format!("ready-{}-{stage:?}", process::id())).unwrap();
            if stop == Exit {
                process::exit(EXIT_CODE);
            }
            // The parent owns the only pipe writer. EOF also releases an orphan.
            let _ = std::io::stdin().read(&mut [0]);
            panic!("parent disconnected before killing the writer");
        }
    }

    impl ReadAt for Disk {
        fn byte_len(&self) -> Result<u64, StorageError> {
            Ok(self.file.metadata().unwrap().len())
        }

        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), StorageError> {
            self.file.seek(SeekFrom::Start(offset)).unwrap();
            self.file.read_exact(buf).unwrap();
            Ok(())
        }
    }

    impl WriteImage for Disk {
        fn set_len(&mut self, len: u64) -> Result<(), StorageError> {
            self.file.set_len(len).unwrap();
            self.reached(match (self.kind, len) {
                (File::Main, _) => MainResize,
                (File::Wal, 0) => Reset,
                (File::Wal, _) => TailTrim,
            });
            Ok(())
        }

        fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
            self.file.seek(SeekFrom::Start(offset)).unwrap();
            self.file.write_all(bytes).unwrap();
            self.reached(match (self.kind, bytes.len()) {
                (File::Main, PAGE) => MainPage,
                (File::Wal, WAL_HEADER) => Header,
                (File::Wal, FRAME_HEADER) => FrameHeader,
                (File::Wal, PAGE) => Frame,
                (File::Wal, 4) => Marker,
                other => panic!("unexpected write {other:?}"),
            });
            Ok(())
        }

        fn sync(&mut self) -> Result<(), StorageError> {
            let stage = match (self.kind, self.last) {
                (File::Main, _) => {
                    self.reached(BeforeMainSync);
                    MainSync
                }
                (File::Wal, Some(Frame)) => {
                    self.reached(BeforeFramesSync);
                    FramesSync
                }
                (File::Wal, Some(TailTrim)) => TailSync,
                (File::Wal, Some(Marker)) => CommitSync,
                (File::Wal, Some(Reset)) => ResetSync,
                (File::Wal, Some(CommitSync)) => CheckpointSync,
                other => panic!("unexpected sync {other:?}"),
            };
            self.file.sync_all().unwrap();
            self.reached(stage);
            Ok(())
        }
    }

    fn writer(index: usize) -> ! {
        let (action, stage, stop, _) = CASES[index];
        let mut main = Disk::new(&format!("{index}.db"), File::Main);
        let mut wal = Disk::new(&format!("{index}.db-wal"), File::Wal);
        main.file.write_all(&fs::read("base.db").unwrap()).unwrap();
        main.file.sync_all().unwrap();
        if !matches!(action, Commit(1)) {
            commit(&mut main, &mut wal, 1).unwrap();
            if matches!(action, Commit(2)) {
                let mut tx =
                    WalTransaction::begin(&mut main, &mut wal, &mut [0; PAGE], SALT).unwrap();
                tx.append_page(2, &[0xaa; PAGE]).unwrap();
            } else {
                commit(&mut main, &mut wal, 2).unwrap();
            }
        }
        main.cut = Some((stage, stop));
        wal.cut = main.cut;
        action.run(&mut main, &mut wal).unwrap();
        panic!("missed {action:?} interruption at {stage:?}");
    }

    struct Writer(Child);

    impl Drop for Writer {
        fn drop(&mut self) {
            if let Ok(None) = self.0.try_wait() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    fn interrupt(dir: &Directory, index: usize) {
        let (_, stage, stop, _) = CASES[index];
        let mut writer = Writer(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process_crash::sqlite_recovers_after_process_crash",
                    "--nocapture",
                ])
                .current_dir(&dir.0)
                .env(CASE_ENV, format!("{}:{index}", process::id()))
                .env_remove("KRYLITE_SQLITE3")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let child = &mut writer.0;
        let ready = dir.0.join(format!("ready-{}-{stage:?}", child.id()));
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert_eq!(stop, Exit, "premature writer exit {status}");
                assert_eq!(status.code(), Some(EXIT_CODE));
                break;
            }
            if stop == Kill && ready.is_file() {
                child.kill().unwrap();
                let status = child.wait().unwrap();
                #[cfg(unix)]
                assert_eq!(
                    std::os::unix::process::ExitStatusExt::signal(&status),
                    Some(9)
                );
                #[cfg(windows)]
                assert_eq!(status.code(), Some(1));
                break;
            }
            assert!(Instant::now() < deadline, "writer timed out at {stage:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
        fs::remove_file(ready).expect("missing writer stage signal");
    }

    #[test]
    fn sqlite_recovers_after_process_crash() {
        if let Ok(case) = std::env::var(CASE_ENV) {
            let (parent, index) = case.split_once(':').unwrap();
            let parent: u32 = parent.parse().unwrap();
            assert!(
                std::env::current_dir()
                    .unwrap()
                    .ends_with(format!(".sqlite-process-crash-{parent}"))
            );
            writer(index.parse().unwrap());
        }
        let Some(sqlite) = std::env::var_os("KRYLITE_SQLITE3") else {
            eprintln!("set KRYLITE_SQLITE3 for process crash recovery tests");
            return;
        };
        let dir = Directory::new("process-crash");
        let base = dir.indexed_base(&sqlite);
        for (index, &(action, stage, stop, version)) in CASES.iter().enumerate() {
            eprintln!("{action:?} {stage:?} {stop:?} -> version {version}");
            interrupt(&dir, index);
            let db = format!("{index}.db");
            assert!(!dir.0.join(format!("{db}-shm")).exists());
            // Save the same bytes for Krylite before SQLite's last-close checkpoint.
            let crash = Pair {
                main: fs::read(dir.0.join(&db)).unwrap(),
                wal: fs::read(dir.0.join(format!("{db}-wal"))).unwrap(),
            };
            assert_eq!(crash.wal.is_empty(), matches!(stage, Reset | ResetSync));
            assert_eq!(dir.run(&sqlite, &db, VERIFY), expected_rows(version));
            let logical = read(&crash, version);
            match stage {
                MainResize | MainPage => {
                    assert_ne!(crash.main, base.main);
                    assert_ne!(crash.main, logical);
                }
                BeforeMainSync | MainSync | Reset | ResetSync => assert_eq!(crash.main, logical),
                _ => assert_eq!(crash.main, base.main),
            }
        }
        eprintln!("SQLite recovered {} interrupted writers", CASES.len());
    }
}
