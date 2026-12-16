//! Benchmarks use the official SQLite C API directly for the independent reference engine.

use std::ffi::{CStr, CString, NulError};
use std::fmt;
use std::io;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::time::Duration;

use libsqlite3_sys as ffi;

#[derive(Debug)]
pub(crate) struct SqlError {
    code: i32,
    message: String,
}

impl SqlError {
    pub(crate) fn retryable(&self) -> bool {
        matches!(self.code & 0xff, ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED)
    }
}

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SQLite error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for SqlError {}

impl From<NulError> for SqlError {
    fn from(error: NulError) -> Self {
        Self {
            code: ffi::SQLITE_MISUSE,
            message: error.to_string(),
        }
    }
}

type Result<T> = std::result::Result<T, SqlError>;

pub(crate) fn version() -> &'static str {
    // SQLite returns a static, NUL-terminated version string.
    unsafe { CStr::from_ptr(ffi::sqlite3_libversion()) }
        .to_str()
        .unwrap()
}

pub(crate) struct Connection {
    raw: NonNull<ffi::sqlite3>,
    cached: Vec<(&'static str, NonNull<ffi::sqlite3_stmt>)>,
}

// Each connection and its statements move together; a worker owns them exclusively.
unsafe impl Send for Connection {}

impl Connection {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::open_flags(path, ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE)
    }

    pub(crate) fn open_existing(path: &Path) -> Result<Self> {
        Self::open_flags(path, ffi::SQLITE_OPEN_READWRITE)
    }

    pub(crate) fn open_read_only(path: &Path) -> Result<Self> {
        Self::open_flags(path, ffi::SQLITE_OPEN_READONLY)
    }

    fn open_flags(path: &Path, flags: i32) -> Result<Self> {
        #[cfg(unix)]
        let path = CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))?;
        #[cfg(not(unix))]
        let path = CString::new(path.to_str().ok_or_else(|| SqlError {
            code: ffi::SQLITE_CANTOPEN,
            message: "SQLite requires a UTF-8 path on this platform".into(),
        })?)?;
        let mut raw = ptr::null_mut();
        let flags = flags | ffi::SQLITE_OPEN_PRIVATECACHE | ffi::SQLITE_OPEN_NOMUTEX;
        // The filename is used only during open and SQLite initializes the output pointer.
        let code = unsafe { ffi::sqlite3_open_v2(path.as_ptr(), &mut raw, flags, ptr::null()) };
        let Some(raw) = NonNull::new(raw) else {
            return Err(SqlError {
                code,
                message: "could not allocate a SQLite connection".into(),
            });
        };
        let conn = Self {
            raw,
            cached: Vec::new(),
        };
        conn.check(code)?;
        Ok(conn)
    }

    fn error(&self, code: i32) -> SqlError {
        // The error text is owned by this live connection and copied before the next call.
        let message = unsafe { CStr::from_ptr(ffi::sqlite3_errmsg(self.raw.as_ptr())) };
        SqlError {
            code,
            message: message.to_string_lossy().into_owned(),
        }
    }

    fn check(&self, code: i32) -> Result<()> {
        if code == ffi::SQLITE_OK {
            Ok(())
        } else {
            Err(self.error(code))
        }
    }

    pub(crate) fn busy_timeout(&self, timeout: Duration) -> Result<()> {
        self.check(unsafe {
            ffi::sqlite3_busy_timeout(self.raw.as_ptr(), timeout.as_millis().try_into().unwrap())
        })
    }

    pub(crate) fn configure_defensive(&self) -> Result<()> {
        for (option, enabled) in [
            (ffi::SQLITE_DBCONFIG_DEFENSIVE, 1),
            (ffi::SQLITE_DBCONFIG_TRUSTED_SCHEMA, 0),
        ] {
            self.check(unsafe {
                ffi::sqlite3_db_config(self.raw.as_ptr(), option, enabled, ptr::null_mut::<i32>())
            })?;
        }
        Ok(())
    }

    pub(crate) fn is_autocommit(&self) -> bool {
        unsafe { ffi::sqlite3_get_autocommit(self.raw.as_ptr()) != 0 }
    }

    pub(crate) fn execute_batch(&self, sql: &str) -> Result<()> {
        let sql = CString::new(sql)?;
        self.check(unsafe {
            ffi::sqlite3_exec(
                self.raw.as_ptr(),
                sql.as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })
    }

    fn prepare_raw(&self, sql: &str, flags: u32) -> Result<NonNull<ffi::sqlite3_stmt>> {
        let sql = CString::new(sql)?;
        let mut statement = ptr::null_mut();
        self.check(unsafe {
            ffi::sqlite3_prepare_v3(
                self.raw.as_ptr(),
                sql.as_ptr(),
                -1,
                flags,
                &mut statement,
                ptr::null_mut(),
            )
        })?;
        NonNull::new(statement).ok_or_else(|| SqlError {
            code: ffi::SQLITE_MISUSE,
            message: "expected a SQLite statement".into(),
        })
    }

    pub(crate) fn prepare(&self, sql: &str) -> Result<Statement<'_>> {
        let raw = self.prepare_raw(sql, 0)?;
        Ok(Statement {
            conn: self,
            raw,
            cached: false,
        })
    }

    pub(crate) fn prepare_cached(&mut self, sql: &'static str) -> Result<Statement<'_>> {
        let raw = match self.cached.iter().find(|(text, _)| *text == sql) {
            Some((_, raw)) => *raw,
            None => {
                let raw = self.prepare_raw(sql, ffi::SQLITE_PREPARE_PERSISTENT)?;
                self.cached.push((sql, raw));
                raw
            }
        };
        // The mutable borrow keeps a worker from using the cached statement twice at once.
        Ok(Statement {
            conn: self,
            raw,
            cached: true,
        })
    }

    pub(crate) fn integer(&self, sql: &str, args: &[i64]) -> Result<i64> {
        self.prepare(sql)?.one(args, |row| Ok(row.integer(0)))
    }

    pub(crate) fn text(&self, sql: &str) -> Result<String> {
        self.prepare(sql)?.one(&[], |row| row.text(0))
    }

    pub(crate) fn blob(&self, table: &CStr, column: &CStr, row: i64) -> Result<Blob<'_>> {
        let mut raw = ptr::null_mut();
        self.check(unsafe {
            ffi::sqlite3_blob_open(
                self.raw.as_ptr(),
                c"main".as_ptr(),
                table.as_ptr(),
                column.as_ptr(),
                row,
                0,
                &mut raw,
            )
        })?;
        Ok(Blob {
            conn: self,
            raw: NonNull::new(raw).unwrap(),
        })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        for (_, raw) in self.cached.drain(..) {
            unsafe { ffi::sqlite3_finalize(raw.as_ptr()) };
        }
        unsafe { ffi::sqlite3_close(self.raw.as_ptr()) };
    }
}

pub(crate) struct Statement<'a> {
    conn: &'a Connection,
    raw: NonNull<ffi::sqlite3_stmt>,
    cached: bool,
}

impl Statement<'_> {
    pub(crate) fn bind(&mut self, args: &[i64]) -> Result<()> {
        assert_eq!(
            unsafe { ffi::sqlite3_bind_parameter_count(self.raw.as_ptr()) },
            args.len().try_into().unwrap()
        );
        for (index, &value) in (1..).zip(args) {
            self.conn
                .check(unsafe { ffi::sqlite3_bind_int64(self.raw.as_ptr(), index, value) })?;
        }
        Ok(())
    }

    #[cfg(all(test, any(feature = "turso", feature = "turso-preview")))]
    pub(crate) fn bind_path(&mut self, path: &Path) -> Result<()> {
        let path = CString::new(path.to_str().unwrap())?;
        self.conn.check(unsafe {
            ffi::sqlite3_bind_text(
                self.raw.as_ptr(),
                1,
                path.as_ptr(),
                -1,
                ffi::SQLITE_TRANSIENT(),
            )
        })
    }

    pub(crate) fn next(&mut self) -> Result<bool> {
        match unsafe { ffi::sqlite3_step(self.raw.as_ptr()) } {
            ffi::SQLITE_ROW => Ok(true),
            ffi::SQLITE_DONE => Ok(false),
            code => Err(self.conn.error(code)),
        }
    }

    pub(crate) fn integer(&self, index: i32) -> i64 {
        assert_eq!(
            unsafe { ffi::sqlite3_column_type(self.raw.as_ptr(), index) },
            ffi::SQLITE_INTEGER
        );
        unsafe { ffi::sqlite3_column_int64(self.raw.as_ptr(), index) }
    }

    #[cfg(all(windows, feature = "page-wal"))]
    pub(crate) fn optional_integer(&self, index: i32) -> Option<i64> {
        let kind = unsafe { ffi::sqlite3_column_type(self.raw.as_ptr(), index) };
        (kind != ffi::SQLITE_NULL).then(|| self.integer(index))
    }

    pub(crate) fn text(&self, index: i32) -> Result<String> {
        assert_eq!(
            unsafe { ffi::sqlite3_column_type(self.raw.as_ptr(), index) },
            ffi::SQLITE_TEXT
        );
        let ptr = unsafe { ffi::sqlite3_column_text(self.raw.as_ptr(), index) };
        if ptr.is_null() {
            return Err(self.conn.error(ffi::SQLITE_NOMEM));
        }
        let len = unsafe { ffi::sqlite3_column_bytes(self.raw.as_ptr(), index) };
        // SQLite keeps column bytes alive until the statement is stepped or reset.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len.try_into().unwrap()) };
        String::from_utf8(bytes.to_vec()).map_err(|error| SqlError {
            code: ffi::SQLITE_MISMATCH,
            message: error.to_string(),
        })
    }

    pub(crate) fn one<T>(
        &mut self,
        args: &[i64],
        value: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        self.bind(args)?;
        assert!(self.next()?, "SQLite returned no row");
        let value = value(self)?;
        assert!(!self.next()?, "SQLite returned extra rows");
        Ok(value)
    }

    pub(crate) fn execute(&mut self, args: &[i64]) -> Result<i64> {
        self.bind(args)?;
        assert!(
            !self.next()?,
            "SQLite statement unexpectedly returned a row"
        );
        let changes = unsafe { ffi::sqlite3_changes64(self.conn.raw.as_ptr()) };
        self.reset()?;
        Ok(changes)
    }

    pub(crate) fn reset(&mut self) -> Result<()> {
        self.conn
            .check(unsafe { ffi::sqlite3_reset(self.raw.as_ptr()) })
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe {
            if self.cached {
                ffi::sqlite3_reset(self.raw.as_ptr());
                ffi::sqlite3_clear_bindings(self.raw.as_ptr());
            } else {
                ffi::sqlite3_finalize(self.raw.as_ptr());
            }
        }
    }
}

pub(crate) struct Blob<'a> {
    conn: &'a Connection,
    raw: NonNull<ffi::sqlite3_blob>,
}

impl Blob<'_> {
    pub(crate) fn len(&self) -> usize {
        unsafe { ffi::sqlite3_blob_bytes(self.raw.as_ptr()) }
            .try_into()
            .unwrap()
    }

    pub(crate) fn read(
        &self,
        bytes: &mut [u8],
        offset: usize,
    ) -> std::result::Result<(), io::Error> {
        let offset = i32::try_from(offset).map_err(io::Error::other)?;
        let len = i32::try_from(bytes.len()).map_err(io::Error::other)?;
        self.conn
            .check(unsafe {
                ffi::sqlite3_blob_read(self.raw.as_ptr(), bytes.as_mut_ptr().cast(), len, offset)
            })
            .map_err(io::Error::other)
    }
}

impl Drop for Blob<'_> {
    fn drop(&mut self) {
        unsafe { ffi::sqlite3_blob_close(self.raw.as_ptr()) };
    }
}
