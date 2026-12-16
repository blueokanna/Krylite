#![cfg(all(windows, feature = "windows-wal"))]

use krylite::sqlite::windows::{ExclusiveGuard, ReadGuard, write_online};

const EMPTY_INIT: &str = "NUL";

include!("fixtures/sqlite_online.rs");
