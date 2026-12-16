mod support;

use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;

use krylite::sqlite::{ReadAt, SqliteReader, import_sqlite_table};
use krylite::{Config, Database, StorageError};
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
    let [source, table, destination, budget @ ..] = args.as_slice() else {
        return Err(usage().into());
    };
    let max_transaction_bytes = match budget {
        [] => Config::default().max_transaction_bytes,
        [bytes] => bytes
            .to_str()
            .and_then(|bytes| bytes.parse::<usize>().ok())
            .filter(|bytes| (1..=64 * 1024 * 1024).contains(bytes))
            .ok_or_else(usage)?,
        _ => return Err(usage().into()),
    };
    let table = table.to_str().ok_or_else(usage)?;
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
    let commit = import_sqlite_table(&mut reader, table, &mut database, table, &mut record)?;
    let snapshot = database.snapshot();
    let rows = snapshot.count(table)?;
    let root = snapshot.integrity_root();
    drop(snapshot);
    database.checkpoint()?;
    drop(database);

    let reopened = open()?.snapshot();
    if reopened.sequence() != commit.sequence
        || reopened.integrity_root() != root
        || reopened.count(table)? != rows
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "import verification failed after reopening",
        )
        .into());
    }
    println!(
        "Imported {rows} rows into {table} at commit {}",
        commit.sequence
    );
    Ok(())
}

fn usage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: import_sqlite <image> <table> <new-directory> [max-transaction-bytes (1–67108864)]",
    )
}
