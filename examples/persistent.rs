#[path = "../src/native_file.rs"]
mod support;

use std::path::PathBuf;

use krylite::{Config, Database, Region, Statement, Storage, StorageError, Value};
use support::FileStorage;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args_os().skip(1).map(PathBuf::from);
    let hot = arguments
        .next()
        .unwrap_or_else(|| PathBuf::from("krylite-data"));
    let cold = arguments.next().unwrap_or_else(|| hot.clone());
    let storage = FileStorage::open(&hot, &cold)?;
    let mut db = Database::open(storage, Config::default())?;
    let mut tx = db.begin();
    Statement::prepare(
        "CREATE TABLE IF NOT EXISTS observations (id INTEGER PRIMARY KEY, value TEXT)",
    )?
    .execute(&mut tx, &[])?;
    Statement::prepare("INSERT INTO observations (value) VALUES (?)")?
        .execute(&mut tx, &[Value::Text("online".into())])?;
    let commit = db.commit(tx)?;
    let rows = Statement::prepare("SELECT * FROM observations ORDER BY id DESC LIMIT 5")?
        .query(&db.snapshot(), &[])?;
    println!("commit {}: {rows:?}", commit.sequence);
    db.checkpoint()?;
    Ok(())
}
