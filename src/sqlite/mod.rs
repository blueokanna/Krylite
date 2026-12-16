//! SQLite format 3 interoperability. Read committed images and build new images
//! through host-supplied I/O using bounded workspace. Enable `sqlite-file` for
//! host SQLite connections with in-place transactional writes.

#[cfg(feature = "sqlite-file")]
mod file;
mod reader;
mod record;
mod writer;

#[cfg(feature = "sqlite-file")]
pub use file::{CheckpointMode, CheckpointStatus, FileConfig, FileDatabase, FileError};
#[cfg(feature = "sqlite-file")]
pub use rusqlite as driver;

pub use reader::{ReadAt, SqliteReader, SqliteTable};
pub use record::{Record, RecordValues, SqliteValue, TextEncoding};
pub use writer::{SqliteImageWriter, SqliteRows, WriteImage, export_sqlite};

pub use crate::sql::{import_sqlite_table, import_sqlite_tables};

use crate::{Error, Result};

const MAGIC: &[u8; 16] = b"SQLite format 3\0";
const DATABASE_HEADER: usize = 100;
const MAX_PAGE: u32 = u32::MAX - 1;
const MAX_PAYLOAD: usize = i32::MAX as usize;
const LOCK_OFFSET: u64 = 0x4000_0000;

fn be16(bytes: &[u8], offset: usize) -> Result<u16> {
    let bytes = bytes.get(offset..offset + 2).ok_or(Error::Corrupt)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn be32(bytes: &[u8], offset: usize) -> Result<u32> {
    let bytes = bytes.get(offset..offset + 4).ok_or(Error::Corrupt)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn take_varint(bytes: &[u8]) -> Result<(u64, usize)> {
    let mut value = 0;
    for (index, &byte) in bytes.iter().take(9).enumerate() {
        if index == 8 {
            return Ok(((value << 8) | u64::from(byte), 9));
        }
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte < 0x80 {
            return Ok((value, index + 1));
        }
    }
    Err(Error::Corrupt)
}

fn put_varint(mut value: u64, bytes: &mut [u8; 9]) -> &[u8] {
    let mut index = 8;
    if value > 0x00ff_ffff_ffff_ffff {
        bytes[index] = value as u8;
        value >>= 8;
        index -= 1;
        while index > 0 {
            bytes[index] = value as u8 | 0x80;
            value >>= 7;
            index -= 1;
        }
        bytes[0] = value as u8 | 0x80;
    } else {
        bytes[index] = (value & 0x7f) as u8;
        value >>= 7;
        while value != 0 {
            index -= 1;
            bytes[index] = (value & 0x7f) as u8 | 0x80;
            value >>= 7;
        }
    }
    &bytes[index..]
}

fn local_payload(usable: usize, len: usize) -> usize {
    let max = usable - 35;
    if len <= max {
        return len;
    }
    let min = (usable - 12) * 32 / 255 - 23;
    let local = min + (len - min) % (usable - 4);
    if local <= max { local } else { min }
}

fn page_offset(size: usize, number: u32) -> u64 {
    u64::from(number - 1) * size as u64
}

fn valid_page_size(size: usize) -> bool {
    (512..=65536).contains(&size) && size.is_power_of_two()
}
