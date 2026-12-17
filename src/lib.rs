#![no_std]

//! Krylite is an in-process database for Rust with a `no_std + alloc` core.
//!
//! Open a [`Database`] over [`MemoryStorage`] for volatile state or implement
//! [`Storage`] for a persistent write-ahead log and checkpoints. Use a
//! [`Transaction`] to stage writes and a [`Snapshot`] to read committed data.
//! [`Statement`] executes a SQL subset and can stream borrowed native result
//! rows. On platforms with pointer atomics, `SharedDatabase` coordinates a
//! bounded write queue and publishes immutable snapshots to concurrent readers.
//!
//! Native writable tables keep their rows in memory. The [`sqlite`] module
//! reads stable format 3 images and builds new SQLite files with caller-controlled
//! I/O and bounded workspace. [`sqlite::SqliteWriteBatch`] edits rowid and
//! `WITHOUT ROWID` tables, supported indexes and schema objects in WAL mode.
//! [`sqlite::WalIndex`] lets a host supply locked shared memory in `no_std`.
//! The optional `windows-wal` and `unix-wal` adapters use `std` for file access,
//! live snapshots, single-writer transactions and exclusive maintenance.
//!
//! # Transactions
//!
//! ```rust
//! use krylite::{Config, Database, MemoryStorage, Statement, Value};
//!
//! # fn main() -> krylite::Result<()> {
//! let mut db = Database::open(MemoryStorage::default(), Config::default())?;
//! let mut tx = db.begin();
//! Statement::prepare("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")?
//!     .execute(&mut tx, &[])?;
//! Statement::prepare("INSERT INTO notes VALUES (?, ?)")?
//!     .execute(&mut tx, &[Value::Integer(1), Value::Text("First note".into())])?;
//! db.commit(tx)?;
//!
//! let snapshot = db.snapshot();
//! assert_eq!(snapshot.count("notes")?, 1);
//! # Ok(())
//! # }
//! ```

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_examples {}

#[cfg(doctest)]
#[doc = include_str!("../docs/sqlite.md")]
mod sqlite_examples {}

extern crate alloc;
#[cfg(any(
    test,
    feature = "native-file",
    all(windows, feature = "windows-wal"),
    all(any(target_os = "linux", target_os = "macos"), feature = "unix-wal")
))]
extern crate std;

#[cfg(not(target_has_atomic = "ptr"))]
use alloc::rc::{Rc as Shared, Weak};
#[cfg(target_has_atomic = "ptr")]
use alloc::sync::{Arc as Shared, Weak};

mod blake3;
mod codec;
mod database;
#[cfg(target_has_atomic = "ptr")]
#[allow(unsafe_code)]
mod lock;
mod model;
#[cfg(feature = "native-file")]
pub mod native_file;
#[cfg(target_has_atomic = "ptr")]
mod shared;
mod sql;
pub mod sqlite;
mod storage;
mod transaction;
mod tree;

pub use database::{Commit, Config, Database};
pub use model::{Affinity, Column, Schema, Snapshot, Value, WeakSnapshot};
#[cfg(target_has_atomic = "ptr")]
pub use shared::{PendingCommit, SharedDatabase};
pub use sql::{Output, QueryRow, SqliteQuery, Statement};
pub use storage::{MemoryStorage, Region, Storage, StorageError};
pub use transaction::Transaction;

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Error {
    Storage(StorageError),
    Indeterminate(StorageError),
    Poisoned,
    Corrupt,
    Conflict,
    ForeignTransaction,
    Busy,
    Closed,
    BufferTooSmall { required: usize },
    OutOfMemory,
    Limit,
    InvalidConfig,
    InvalidSchema,
    InvalidValue,
    AlreadyExists,
    NoSuchTable,
    NoSuchColumn,
    Constraint,
    Bindings,
    Unsupported,
    Syntax { offset: usize },
}

impl From<StorageError> for Error {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, fmt: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Syntax { offset } => write!(fmt, "SQL syntax error at byte {offset}"),
            Self::Storage(error) => write!(fmt, "storage error ({})", error.0),
            Self::Indeterminate(error) => write!(fmt, "commit outcome unknown ({})", error.0),
            other => write!(fmt, "{other:?}"),
        }
    }
}

impl core::error::Error for Error {}
