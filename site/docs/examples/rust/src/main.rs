use std::error::Error;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::Path;
use std::{env, iter};

use krylite::sqlite::{ReadAt, SqliteImageWriter, SqliteReader};
use krylite::{Affinity, Column, Schema, Statement, StorageError, Value};

const USAGE: &str = "usage: krylite-connect <init|verify> PATH [CLIENT ...]";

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
            .map_err(storage_error)?;
        self.0.read_exact(buffer).map_err(storage_error)
    }
}

fn storage_error(error: io::Error) -> StorageError {
    StorageError(error.raw_os_error().unwrap_or(1) as u32)
}

fn init(path: &Path) -> Result<(), Box<dyn Error>> {
    let schema = Schema::new(
        vec![
            Column::new("id", Affinity::Integer),
            Column::new("client", Affinity::Text),
            Column::new("value", Affinity::Integer),
        ],
        0,
    )?;
    let mut bytes = Vec::new();
    let mut writer = SqliteImageWriter::begin(&mut bytes, 4096, 4096)?;
    writer.add_table("readings", &schema, |rows| {
        rows.append(
            1,
            &[Value::Null, Value::Text("rust".into()), Value::Integer(42)],
        )
    })?;
    writer.finish()?;

    let mut file = File::create_new(path)?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error.into());
    }
    println!("initialized {}", path.display());
    Ok(())
}

fn verify(path: &Path, clients: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let mut reader = SqliteReader::open(Image(File::open(path)?), vec![0; 65_536])?;
    let mut record = [0; 4096];
    let select = Statement::prepare("SELECT value FROM readings WHERE client = ?")?;
    let mut query = select.prepare_sqlite(&mut reader, &mut record)?;

    for name in iter::once("rust".into()).chain(clients) {
        let name = name.to_str().ok_or("client names must be UTF-8")?;
        let mut value = None;
        query.query(&[Value::Text(name.into())], &mut record, |row| {
            let [Value::Integer(found)] = row else {
                return Err(krylite::Error::InvalidValue);
            };
            if value.replace(*found).is_some() {
                return Err(krylite::Error::InvalidValue);
            }
            Ok(ControlFlow::Continue(()))
        })?;
        match value {
            Some(42) => println!("{name} = 42"),
            Some(found) => return Err(format!("{name}: expected 42, found {found}").into()),
            None => return Err(format!("{name}: no reading found").into()),
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let command = args.next().ok_or(USAGE)?;
    let path = args.next().ok_or(USAGE)?;
    let path = Path::new(&path);
    match command.to_str() {
        Some("init") if args.next().is_none() => init(path),
        Some("verify") => verify(path, args),
        _ => Err(USAGE.into()),
    }
}
