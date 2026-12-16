use alloc::string::String;
use core::{fmt, time::Duration};
use std::path::Path;

use rusqlite::{Connection, OpenFlags, config::DbConfig};

/// Connection settings for a host SQLite file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileConfig {
    /// Suggested main database page-cache size in KiB. Must be positive.
    pub cache_kib: u32,
    /// WAL frame count that triggers an automatic checkpoint. Zero disables it.
    pub wal_autocheckpoint_pages: u32,
    /// SQLite busy handler wait budget in milliseconds. Zero disables waiting.
    pub busy_timeout_ms: u32,
}

impl Default for FileConfig {
    fn default() -> Self {
        Self {
            cache_kib: 8 * 1024,
            wal_autocheckpoint_pages: 1_000,
            busy_timeout_ms: 5_000,
        }
    }
}

/// Failure to open or configure a writable SQLite file.
#[derive(Debug)]
#[non_exhaustive]
pub enum FileError {
    /// A setting is outside SQLite's accepted integer range.
    InvalidConfig(&'static str),
    /// The database opened read-only despite the read/write request.
    ReadOnly,
    /// The active journal mode after requesting WAL.
    JournalMode(String),
    /// An error returned by the SQLite driver.
    Sqlite(rusqlite::Error),
}

impl From<rusqlite::Error> for FileError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(field) => write!(f, "invalid SQLite file setting {field}"),
            Self::ReadOnly => f.write_str("SQLite opened the file read-only"),
            Self::JournalMode(mode) => {
                write!(f, "SQLite returned journal mode {mode} instead of WAL")
            }
            Self::Sqlite(error) => error.fmt(f),
        }
    }
}

impl core::error::Error for FileError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

/// SQLite WAL checkpoint policy for the main database.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckpointMode {
    /// Copy currently available frames without waiting for readers or writers.
    Passive,
    /// Wait as permitted by the busy handler and checkpoint all frames.
    Full,
    /// Also wait for readers to leave the WAL so the next writer can reuse it.
    Restart,
    /// Also truncate the WAL on successful completion.
    Truncate,
}

/// Result of a SQLite WAL checkpoint. An incomplete passive checkpoint can
/// report `busy == false` with `checkpointed_frames < log_frames`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckpointStatus {
    pub busy: bool,
    /// `None` when SQLite reports no WAL frame count.
    pub log_frames: Option<u32>,
    /// `None` when SQLite reports no checkpoint progress count.
    pub checkpointed_frames: Option<u32>,
}

/// A writable host connection using upstream SQLite's pager and SQL engine.
///
/// Opening selects WAL for the file and FULL synchronous commits for this
/// connection. The connection enables foreign keys and defensive mode, disables
/// trusted schema and mmap, and uses file-backed temporary storage. The page
/// cache is a per-connection target. SQL operations and errors use the
/// [`crate::sqlite::driver`] API directly.
///
/// The application controls SQL and may change connection settings. WAL requires
/// a filesystem and VFS with working locking, shared memory, and sync semantics.
/// Use SQLite's backup API to capture a live file and its committed WAL state.
pub struct FileDatabase {
    connection: Connection,
}

impl FileDatabase {
    /// Open an existing SQLite file for in-place transactions.
    pub fn open(path: impl AsRef<Path>, config: FileConfig) -> Result<Self, FileError> {
        Self::connect(path.as_ref(), config, OpenFlags::empty())
    }

    /// Open a SQLite file, allowing SQLite to create it if missing.
    pub fn open_or_create(path: impl AsRef<Path>, config: FileConfig) -> Result<Self, FileError> {
        Self::connect(path.as_ref(), config, OpenFlags::SQLITE_OPEN_CREATE)
    }

    fn connect(path: &Path, config: FileConfig, extra_flags: OpenFlags) -> Result<Self, FileError> {
        let cache_kib = i32::try_from(config.cache_kib)
            .ok()
            .filter(|&value| value > 0)
            .ok_or(FileError::InvalidConfig("cache_kib"))?;
        let autocheckpoint = i32::try_from(config.wal_autocheckpoint_pages)
            .map_err(|_| FileError::InvalidConfig("wal_autocheckpoint_pages"))?;
        let timeout = i32::try_from(config.busy_timeout_ms)
            .map_err(|_| FileError::InvalidConfig("busy_timeout_ms"))?;
        let filename = path.as_os_str().as_encoded_bytes();
        if matches!(filename, b"" | b":memory:") || filename.starts_with(b"file:") {
            return Err(rusqlite::Error::InvalidPath(path.to_path_buf()).into());
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | extra_flags;
        let connection = Connection::open_with_flags(path, flags)?;
        connection.busy_timeout(Duration::from_millis(timeout as u64))?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        if connection.is_readonly("main")? {
            return Err(FileError::ReadOnly);
        }
        connection.pragma_update(None, "temp_store", "FILE")?;
        connection.pragma_update(Some("main"), "mmap_size", 0)?;
        connection.pragma_update(Some("main"), "cache_size", -cache_kib)?;
        connection.pragma_update(Some("main"), "synchronous", "FULL")?;
        connection.pragma_update(None, "wal_autocheckpoint", autocheckpoint)?;
        let journal =
            connection.pragma_update_and_check(Some("main"), "journal_mode", "WAL", |row| {
                row.get::<_, String>(0)
            })?;
        if !journal.eq_ignore_ascii_case("wal") {
            return Err(FileError::JournalMode(journal));
        }
        Ok(Self { connection })
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }

    /// Checkpoint the main database. Inspect the returned counters to distinguish
    /// partial progress from a completed checkpoint.
    pub fn checkpoint(&self, mode: CheckpointMode) -> rusqlite::Result<CheckpointStatus> {
        let sql = match mode {
            CheckpointMode::Passive => "PRAGMA main.wal_checkpoint(PASSIVE)",
            CheckpointMode::Full => "PRAGMA main.wal_checkpoint(FULL)",
            CheckpointMode::Restart => "PRAGMA main.wal_checkpoint(RESTART)",
            CheckpointMode::Truncate => "PRAGMA main.wal_checkpoint(TRUNCATE)",
        };
        self.connection.query_row(sql, [], |row| {
            Ok(CheckpointStatus {
                busy: row.get(0)?,
                log_frames: u32::try_from(row.get::<_, i64>(1)?).ok(),
                checkpointed_frames: u32::try_from(row.get::<_, i64>(2)?).ok(),
            })
        })
    }
}
