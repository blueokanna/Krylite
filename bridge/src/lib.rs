#![allow(
    clippy::missing_safety_doc,
    reason = "The foreign memory contract is in include/krylite.h"
)]

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::{slice, str};

use krylite::native_file::FileStorage;
use krylite::{Error, MemoryStorage, Output, Value};

mod state;
use state::{Connection, PendingResult};

type Status = u64;
type Result<T> = std::result::Result<T, Status>;

const INVALID_ARGUMENT: Status = 1;
const INVALID_HANDLE: Status = 2;
const TRANSACTION_STATE: Status = 3;
const STORAGE: Status = 4;
const INDETERMINATE: Status = 5;
const POISONED: Status = 6;
const CORRUPT: Status = 7;
const CONFLICT: Status = 8;
const BUSY: Status = 9;
const BUFFER_TOO_SMALL: Status = 10;
const OUT_OF_MEMORY: Status = 11;
const LIMIT: Status = 12;
const INVALID_CONFIG: Status = 13;
const INVALID_SCHEMA: Status = 14;
const INVALID_VALUE: Status = 15;
const ALREADY_EXISTS: Status = 16;
const NO_SUCH_TABLE: Status = 17;
const NO_SUCH_COLUMN: Status = 18;
const CONSTRAINT: Status = 19;
const BINDINGS: Status = 20;
const UNSUPPORTED: Status = 21;
const SYNTAX: Status = 22;
const INTERNAL: Status = 23;

const NULL: u32 = 0;
const INTEGER: u32 = 1;
const REAL: u32 = 2;
const TEXT: u32 = 3;
const BLOB: u32 = 4;
const ROWS: u32 = 1;

#[repr(C)]
#[derive(Default)]
pub struct Bytes {
    data: *const u8,
    len: usize,
}

impl From<&[u8]> for Bytes {
    fn from(bytes: &[u8]) -> Self {
        Self {
            data: if bytes.is_empty() {
                std::ptr::null()
            } else {
                bytes.as_ptr()
            },
            len: bytes.len(),
        }
    }
}

#[repr(C)]
#[derive(Default)]
pub struct AbiValue {
    kind: u32,
    reserved: u32,
    integer: i64,
    real: f64,
    data: *const u8,
    len: usize,
}

impl AbiValue {
    unsafe fn to_value(&self) -> Result<Value> {
        if self.reserved != 0 {
            return Err(INVALID_ARGUMENT);
        }
        Ok(match self.kind {
            NULL => Value::Null,
            INTEGER => Value::Integer(self.integer),
            REAL => Value::Real(self.real),
            TEXT | BLOB => {
                // The caller owns these byte spans throughout execution.
                let bytes = unsafe { input(self.data, self.len)? };
                if self.kind == TEXT {
                    let text = str::from_utf8(bytes).map_err(|_| INVALID_VALUE)?;
                    let mut owned = String::new();
                    owned
                        .try_reserve_exact(text.len())
                        .map_err(|_| OUT_OF_MEMORY)?;
                    owned.push_str(text);
                    Value::Text(owned)
                } else {
                    let mut owned = Vec::new();
                    owned
                        .try_reserve_exact(bytes.len())
                        .map_err(|_| OUT_OF_MEMORY)?;
                    owned.extend_from_slice(bytes);
                    Value::Blob(owned)
                }
            }
            _ => return Err(INVALID_ARGUMENT),
        })
    }
}

impl From<&Value> for AbiValue {
    fn from(value: &Value) -> Self {
        let mut result = Self::default();
        match value {
            Value::Null => {}
            Value::Integer(integer) => {
                result.kind = INTEGER;
                result.integer = *integer;
            }
            Value::Real(real) => {
                result.kind = REAL;
                result.real = *real;
            }
            Value::Text(text) => {
                result.kind = TEXT;
                let bytes = Bytes::from(text.as_bytes());
                result.data = bytes.data;
                result.len = bytes.len;
            }
            Value::Blob(blob) => {
                result.kind = BLOB;
                let bytes = Bytes::from(blob.as_slice());
                result.data = bytes.data;
                result.len = bytes.len;
            }
        }
        result
    }
}

#[repr(C)]
#[derive(Default)]
pub struct ResultInfo {
    kind: u32,
    reserved: u32,
    changes: u64,
    rows: usize,
    columns: usize,
}

fn detail(code: Status, detail: u32) -> Status {
    code | (u64::from(detail) << 32)
}

fn engine_error(error: Error) -> Status {
    match error {
        Error::Storage(error) => detail(STORAGE, error.0),
        Error::Indeterminate(error) => detail(INDETERMINATE, error.0),
        Error::Poisoned => POISONED,
        Error::Corrupt => CORRUPT,
        Error::Conflict | Error::ForeignTransaction => CONFLICT,
        Error::Busy => BUSY,
        Error::Closed => INVALID_HANDLE,
        Error::BufferTooSmall { .. } => BUFFER_TOO_SMALL,
        Error::OutOfMemory => OUT_OF_MEMORY,
        Error::Limit => LIMIT,
        Error::InvalidConfig => INVALID_CONFIG,
        Error::InvalidSchema => INVALID_SCHEMA,
        Error::InvalidValue => INVALID_VALUE,
        Error::AlreadyExists => ALREADY_EXISTS,
        Error::NoSuchTable => NO_SUCH_TABLE,
        Error::NoSuchColumn => NO_SUCH_COLUMN,
        Error::Constraint => CONSTRAINT,
        Error::Bindings => BINDINGS,
        Error::Unsupported => UNSUPPORTED,
        Error::Syntax { offset } => detail(SYNTAX, offset as u32),
        _ => INTERNAL,
    }
}

fn open_error(error: io::Error) -> Status {
    match error.kind() {
        io::ErrorKind::WouldBlock => BUSY,
        io::ErrorKind::InvalidData => CORRUPT,
        _ => detail(STORAGE, error.raw_os_error().map_or(0, |code| code as u32)),
    }
}

fn boundary(run: impl FnOnce() -> Result<()>) -> Status {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(())) => 0,
        Ok(Err(status)) => status,
        Err(_) => INTERNAL,
    }
}

fn check_span<T>(ptr: *const T, len: usize) -> Result<()> {
    let extent = len.checked_mul(size_of::<T>()).ok_or(INVALID_ARGUMENT)?;
    if ptr.is_null()
        || !ptr.is_aligned()
        || extent > isize::MAX as usize
        || ptr.addr().checked_add(extent).is_none()
    {
        return Err(INVALID_ARGUMENT);
    }
    Ok(())
}

unsafe fn input<'a, T>(ptr: *const T, len: usize) -> Result<&'a [T]> {
    if len == 0 {
        return Ok(&[]);
    }
    check_span(ptr, len)?;
    // The ABI contract requires a readable array of initialized inputs.
    Ok(unsafe { slice::from_raw_parts(ptr, len) })
}

unsafe fn output<T: Default>(ptr: *mut T, run: impl FnOnce() -> Result<T>) -> Status {
    boundary(|| {
        check_span(ptr, 1)?;
        // The ABI contract requires writable, exclusive output storage.
        unsafe { ptr.write(T::default()) };
        let value = run()?;
        unsafe { ptr.write(value) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn krylite_abi_version() -> u32 {
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_open(path: *const u8, len: usize, out: *mut u64) -> Status {
    unsafe {
        output(out, || {
            let bytes = input(path, len)?;
            let path = str::from_utf8(bytes).map_err(|_| INVALID_ARGUMENT)?;
            if path.is_empty() || bytes.contains(&0) {
                return Err(INVALID_ARGUMENT);
            }
            let path = Path::new(path);
            Connection::open(FileStorage::open(path, path).map_err(open_error)?)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_open_memory(out: *mut u64) -> Status {
    unsafe { output(out, || Connection::open(MemoryStorage::default())) }
}

#[unsafe(no_mangle)]
pub extern "C" fn krylite_close(conn: u64) -> Status {
    boundary(|| Connection::close(conn))
}

#[unsafe(no_mangle)]
pub extern "C" fn krylite_begin(conn: u64) -> Status {
    boundary(|| Connection::with(conn, Connection::begin))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_commit(conn: u64, out: *mut u64) -> Status {
    unsafe { output(out, || Connection::with(conn, Connection::commit)) }
}

#[unsafe(no_mangle)]
pub extern "C" fn krylite_rollback(conn: u64) -> Status {
    boundary(|| Connection::with(conn, Connection::rollback))
}

#[unsafe(no_mangle)]
pub extern "C" fn krylite_checkpoint(conn: u64) -> Status {
    boundary(|| Connection::with(conn, Connection::checkpoint))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_prepare(sql: *const u8, len: usize, out: *mut u64) -> Status {
    unsafe {
        output(out, || {
            let sql = str::from_utf8(input(sql, len)?).map_err(|_| INVALID_ARGUMENT)?;
            state::prepare(sql)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_parameter_count(stmt: u64, out: *mut usize) -> Status {
    unsafe { output(out, || Ok(state::statement(stmt)?.parameter_count())) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_execute(
    conn: u64,
    stmt: u64,
    values: *const AbiValue,
    count: usize,
    out: *mut u64,
) -> Status {
    unsafe {
        output(out, || {
            let statement = state::statement(stmt)?;
            if count != statement.parameter_count() {
                return Err(BINDINGS);
            }
            let mut parameters = Vec::new();
            parameters
                .try_reserve_exact(count)
                .map_err(|_| OUT_OF_MEMORY)?;
            for value in input(values, count)? {
                parameters.push(value.to_value()?);
            }
            let pending = PendingResult::reserve()?;
            let result = Connection::with(conn, |connection| {
                connection.execute(&statement, &parameters)
            })?;
            Ok(pending.publish(result))
        })
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn krylite_statement_release(stmt: u64) -> Status {
    boundary(|| state::release_statement(stmt))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_result_get_info(result: u64, out: *mut ResultInfo) -> Status {
    unsafe {
        output(out, || {
            state::result(result, |result| {
                Ok(match result {
                    Output::Changed(changes) => ResultInfo {
                        changes: *changes,
                        ..ResultInfo::default()
                    },
                    Output::Rows { columns, rows } => ResultInfo {
                        kind: ROWS,
                        rows: rows.len(),
                        columns: columns.len(),
                        ..ResultInfo::default()
                    },
                })
            })
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_result_column(result: u64, col: usize, out: *mut Bytes) -> Status {
    unsafe {
        output(out, || {
            state::result(result, |result| {
                let Output::Rows { columns, .. } = result else {
                    return Err(INVALID_ARGUMENT);
                };
                Ok(columns.get(col).ok_or(INVALID_ARGUMENT)?.as_bytes().into())
            })
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_result_value(
    result: u64,
    row: usize,
    col: usize,
    out: *mut AbiValue,
) -> Status {
    unsafe {
        output(out, || {
            state::result(result, |result| {
                let Output::Rows { rows, .. } = result else {
                    return Err(INVALID_ARGUMENT);
                };
                rows.get(row)
                    .and_then(|row| row.get(col))
                    .map(AbiValue::from)
                    .ok_or(INVALID_ARGUMENT)
            })
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn krylite_result_row(
    result: u64,
    row: usize,
    out: *mut AbiValue,
    count: usize,
) -> Status {
    boundary(|| {
        state::result(result, |result| {
            let Output::Rows { rows, .. } = result else {
                return Err(INVALID_ARGUMENT);
            };
            let cells = rows.get(row).ok_or(INVALID_ARGUMENT)?;
            if cells.len() != count {
                return Err(INVALID_ARGUMENT);
            }
            if count != 0 {
                check_span(out, count)?;
            }
            for (index, value) in cells.iter().enumerate() {
                // The caller supplies a writable array for all cells.
                unsafe { out.add(index).write(AbiValue::from(value)) };
            }
            Ok(())
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn krylite_result_release(result: u64) -> Status {
    boundary(|| state::release_result(result))
}
