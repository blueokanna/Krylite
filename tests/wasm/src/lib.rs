#![no_std]

extern crate alloc;

use alloc::{vec, vec::Vec};
use core::{ops::ControlFlow, panic::PanicInfo};

use krylite::sqlite::{SqliteReader, export_sqlite};
use krylite::{Config, Database, Error, MemoryStorage, Statement, Value};

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

fn run() -> krylite::Result<()> {
    let mut database = Database::open(MemoryStorage::default(), Config::default())?;
    let mut transaction = database.begin();
    Statement::prepare("CREATE TABLE t (id INTEGER PRIMARY KEY, data BLOB)")?
        .execute(&mut transaction, &[])?;
    transaction.insert(
        "t",
        vec![Value::Integer(i64::MIN), Value::Blob(vec![23; 1700])],
    )?;
    transaction.insert("t", vec![Value::Integer(42), Value::Null])?;
    database.commit(transaction)?;
    database.checkpoint()?;
    let reopened = Database::open(database.into_storage(), Config::default())?;
    let snapshot = reopened.snapshot();
    if snapshot.count_range("t", i64::MIN..=0)? != 1 {
        return Err(Error::Corrupt);
    }
    let mut native_rows = 0;
    Statement::prepare("SELECT data FROM t WHERE id < 0")?.query_each(&snapshot, &[], |row| {
        if !matches!(row.get(0), Some(Value::Blob(blob)) if blob.len() == 1700) {
            return Err(Error::Corrupt);
        }
        native_rows += 1;
        Ok(ControlFlow::Continue(()))
    })?;
    if native_rows != 1 {
        return Err(Error::Corrupt);
    }
    let mut image = Vec::new();
    export_sqlite(&reopened.snapshot(), &mut image, 512)?;
    let mut reader = SqliteReader::open(image.as_slice(), [0; 1536])?;
    let mut record = [0; 1800];
    let mut seen = 0;
    Statement::prepare("SELECT id, data FROM t WHERE id < 0")?.query_sqlite(
        &mut reader,
        &[],
        &mut record,
        |row| {
            let [Value::Integer(i64::MIN), Value::Blob(blob)] = row else {
                return Err(Error::Corrupt);
            };
            if blob.len() != 1700 || blob.iter().any(|&byte| byte != 23) {
                return Err(Error::Corrupt);
            }
            seen += 1;
            Ok(ControlFlow::Continue(()))
        },
    )?;
    if seen != 1 {
        return Err(Error::Corrupt);
    }
    Ok(())
}

// A unique integration-test export invoked by run.mjs.
#[unsafe(no_mangle)]
pub extern "C" fn krylite_wasm_test() -> i32 {
    i32::from(run().is_err())
}
