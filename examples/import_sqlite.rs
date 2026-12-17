#[path = "../src/native_file.rs"]
mod support;

use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;

use krylite::sqlite::{ReadAt, SqliteReader, import_sqlite_tables};
use krylite::{Config, Database, Region, Storage, StorageError};
use support::{FileStorage, storage_error};

struct Image(File);

impl ReadAt for Image {
    fn byte_len(&self) -> Result<u64, StorageError> {
        self.0
            .metadata()
            .map(|metadata| metadata.len())
            .map_err(storage_error)
    }

    fn read_exact_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), StorageError> {
        self.0
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.0.read_exact(buffer))
            .map_err(storage_error)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [source, table, destination, options @ ..] = args.as_slice() else {
        return Err(usage().into());
    };
    let (max_transaction_bytes, options) = match options {
        [bytes, rest @ ..] if bytes != "--table" => (
            bytes
                .to_str()
                .and_then(|bytes| bytes.parse::<usize>().ok())
                .filter(|bytes| (1..=64 * 1024 * 1024).contains(bytes))
                .ok_or_else(usage)?,
            rest,
        ),
        _ => (Config::default().max_transaction_bytes, options),
    };
    let table = table.to_str().ok_or_else(usage)?;
    let mut tables = vec![(table, table)];
    for option in options.chunks(2) {
        let [flag, table] = option else {
            return Err(usage().into());
        };
        if flag != "--table" {
            return Err(usage().into());
        }
        let table = table.to_str().ok_or_else(usage)?;
        tables.push((table, table));
    }
    let destination = PathBuf::from(destination);
    let config = Config {
        max_transaction_bytes,
        max_group_transactions: 1,
        ..Config::default()
    };

    let image = Image(File::open(source)?);
    let mut reader = SqliteReader::open(image, vec![0; 65_536])?;
    let mut record = vec![0; 1024 * 1024];
    fs::create_dir(&destination)?;
    let open = || {
        Database::open(FileStorage::open(&destination, &destination)?, config)
            .map_err(Box::<dyn std::error::Error>::from)
    };
    let mut database = open()?;
    let commit = import_sqlite_tables(&mut reader, &tables, &mut database, &mut record)?;
    let snapshot = database.snapshot();
    let counts = |snapshot: &krylite::Snapshot| {
        tables
            .iter()
            .map(|(_, table)| snapshot.count(table))
            .collect::<krylite::Result<Vec<_>>>()
    };
    let rows = counts(&snapshot)?;
    let root = snapshot.integrity_root();
    drop(snapshot);
    database.checkpoint()?;
    drop(database);

    let reopened = open()?.snapshot();
    if reopened.sequence() != commit.sequence
        || reopened.integrity_root() != root
        || counts(&reopened)? != rows
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "import verification failed after reopening",
        )
        .into());
    }
    for ((_, table), rows) in tables.iter().zip(rows) {
        println!(
            "Imported {rows} rows into {table} at commit {}",
            commit.sequence
        );
    }
    Ok(())
}

fn usage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: import_sqlite <image> <table> <new-directory> [max-transaction-bytes (1–67108864)] [--table <additional-table>]...",
    )
}
