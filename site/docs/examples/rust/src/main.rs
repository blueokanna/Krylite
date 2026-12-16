use std::{env, error::Error, path::Path};

use krylite::sqlite::{FileConfig, FileDatabase, driver::TransactionBehavior};

const PUT: &str = "INSERT INTO readings(client, value) VALUES (?1, ?2) \
                  ON CONFLICT(client) DO UPDATE SET value = excluded.value";

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let command = args
        .next()
        .ok_or("usage: krylite-connect <init|verify> PATH [CLIENT ...]")?;
    let path = args.next().ok_or("missing database path")?;
    let path = Path::new(&path);
    match command.to_str() {
        Some("init") if args.next().is_none() => {
            let mut db = FileDatabase::open_or_create(path, FileConfig::default())?;
            let tx = db
                .connection_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS readings (
                    client TEXT PRIMARY KEY NOT NULL,
                    value INTEGER NOT NULL CHECK (value >= 0)
                ) STRICT;",
            )?;
            tx.execute(PUT, ("rust", 42))?;
            tx.commit()?;
            let tx = db
                .connection_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(PUT, ("rust", 99))?;
            tx.rollback()?;
            println!("initialized {}", path.display());
        }
        Some("verify") => {
            let db = FileDatabase::open(path, FileConfig::default())?;
            let conn = db.connection();
            let integrity: String =
                conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
            if integrity != "ok" {
                return Err(integrity.into());
            }
            let mut read = conn.prepare("SELECT value FROM readings WHERE client = ?1")?;
            for client in std::iter::once("rust".into()).chain(args) {
                let client = client.to_str().ok_or("client names must be UTF-8")?;
                let value: i64 = read.query_row([client], |row| row.get(0))?;
                if value != 42 {
                    return Err(format!("{client}: expected 42, found {value}").into());
                }
                println!("{client} = {value}");
            }
        }
        _ => return Err("usage: krylite-connect <init|verify> PATH [CLIENT ...]".into()),
    }
    Ok(())
}
