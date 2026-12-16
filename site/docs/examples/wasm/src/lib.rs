#![no_std]

use core::panic::PanicInfo;
use krylite::{Config, Database, Error, MemoryStorage, Statement, Value};

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

fn read_committed_value() -> krylite::Result<i32> {
    let mut db = Database::open(MemoryStorage::default(), Config::default())?;
    let mut tx = db.begin();
    Statement::prepare("CREATE TABLE readings (id INTEGER PRIMARY KEY, value INTEGER)")?
        .execute(&mut tx, &[])?;
    Statement::prepare("INSERT INTO readings VALUES (?, ?)")?
        .execute(&mut tx, &[Value::Integer(1), Value::Integer(42)])?;
    db.commit(tx)?;

    let mut abandoned = db.begin();
    Statement::prepare("UPDATE readings SET value = ? WHERE id = ?")?
        .execute(&mut abandoned, &[Value::Integer(99), Value::Integer(1)])?;
    drop(abandoned);
    db.checkpoint()?;
    let reopened = Database::open(db.into_storage(), Config::default())?;
    let snapshot = reopened.snapshot();
    match snapshot.get("readings", 1)? {
        Some([Value::Integer(1), Value::Integer(value)]) => {
            i32::try_from(*value).map_err(|_| Error::Corrupt)
        }
        _ => Err(Error::Corrupt),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn run_transaction() -> i32 {
    read_committed_value().unwrap_or(-1)
}
