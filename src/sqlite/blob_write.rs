use core::ops::{ControlFlow, Range};

use super::reader::RowPayload;
use super::record::{blob_range, record_header, text};
use super::wal::{read_main_header, scan_wal};
use super::wal_write::WalTransaction;
use super::{ReadAt, SqliteReader, SqliteValue, WriteImage, be32};
use crate::model::{MAX_COLUMNS, MAX_NAME, table_name, valid_name};
use crate::sql::{MAX_SQL_BYTES, sqlite_rowid_columns};
use crate::{Error, Result};

const MAX_SCHEMA_RECORD: usize = 2 * MAX_SQL_BYTES + 4 * MAX_NAME + 64;
const MAX_RECORD_HEADER: usize = 9 * (MAX_COLUMNS + 1);

/// A stored column of an existing SQLite rowid record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlobTarget<'a> {
    pub table: &'a str,
    pub rowid: i64,
    pub column: &'a str,
}

pub(crate) struct BlobColumn {
    pub(crate) root: u32,
    pub(crate) columns: usize,
    pub(crate) index: usize,
    pub(crate) rowid_alias: Option<usize>,
}

/// Replaces one stored BLOB with an equally long stream, committing full SQLite
/// WAL pages without rewriting the main image. An empty BLOB is a no-op.
///
/// The caller must supply a valid, stable, offline SQLite WAL-mode main image,
/// its WAL with no committed frames, and a stable replacement source independent
/// of both images. Close all connections and remove stale `-shm` state before
/// handing the files back to SQLite. Supply fresh salts when initializing an
/// empty WAL. An existing valid header supplies its own salts.
///
/// Provide one database page of `page_buffer` and enough `schema_buffer` for
/// the largest individual `sqlite_schema` record. Record headers use fixed
/// scratch and BLOB reads never exceed one page. Table declarations use bounded
/// parser allocations. The supported catalog consists of ordinary rowid tables
/// with simple column declarations and optional `INTEGER PRIMARY KEY`. Reserved
/// page bytes, auto-vacuum, indexes, triggers, views, and virtual tables are
/// unsupported. Table and column names are matched case-insensitively for ASCII.
///
/// A missing row or non-BLOB value is `Error::InvalidValue`. A source length
/// mismatch is `Error::InvalidValue`. A failure before marker publication may
/// leave uncommitted frames, which a retry discards before staging new ones.
/// After `Error::Indeterminate`, recover and inspect the WAL before retrying.
pub fn overwrite_blob(
    main: &mut impl ReadAt,
    wal: &mut (impl ReadAt + WriteImage),
    target: BlobTarget<'_>,
    source: &mut impl ReadAt,
    page_buffer: &mut [u8],
    schema_buffer: &mut [u8],
    initial_salt: [u32; 2],
) -> Result<()> {
    let header = read_main_header(main)?;
    if header.bytes[18..20] != [2, 2]
        || header.bytes[20] != 0
        || be32(&header.bytes, 52)? != 0
        || be32(&header.bytes, 64)? != 0
    {
        return Err(Error::Unsupported);
    }
    let page_size = header.page_size;
    let page_buffer = page_buffer
        .get_mut(..page_size)
        .ok_or(Error::BufferTooSmall {
            required: page_size,
        })?;
    let scan = scan_wal(wal, page_size, page_buffer, &mut [])?;
    if scan.commit.is_some() {
        return Err(Error::Unsupported);
    }
    let mut reader = SqliteReader::open_wal_main(main, page_buffer)?;
    if reader.page_size() != page_size || reader.page_count() != header.pages {
        return Err(Error::Corrupt);
    }
    let column = locate_column(&mut reader, target, schema_buffer)?;
    let row = reader
        .locate_row(column.root, target.rowid)?
        .ok_or(Error::InvalidValue)?;
    let range = validate_payload(&mut reader, &row, &column)?;
    if source.byte_len()? != range.len() as u64 {
        return Err(Error::InvalidValue);
    }
    if range.is_empty() {
        return Ok(());
    }

    let transaction = WalTransaction::begin_scanned(header, wal, scan, initial_salt)?;
    write_payload(&mut reader, &row, range, source, transaction)
}

fn locate_column(
    reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
    target: BlobTarget<'_>,
    scratch: &mut [u8],
) -> Result<BlobColumn> {
    table_name(target.table)?;
    let max_root = reader.page_count();
    let page_size = reader.page_size();
    let scratch_len = scratch.len().min(MAX_SCHEMA_RECORD);
    let scratch = &mut scratch[..scratch_len];
    let table = reader
        .find_table(target.table, scratch)?
        .ok_or(Error::NoSuchTable)?;
    let (columns, rowid_alias) = sqlite_rowid_columns(&table.create_sql, target.table)?;
    let index = columns
        .iter()
        .position(|column| column.name.eq_ignore_ascii_case(target.column))
        .ok_or(Error::NoSuchColumn)?;
    if Some(index) == rowid_alias {
        return Err(Error::InvalidValue);
    }
    let mut seen = false;
    let _ = reader.scan(1, i64::MIN..=i64::MAX, false, scratch, |_, record| {
        let mut fields = record.values();
        let [kind, name, owner, root, sql] = [
            fields.next().ok_or(Error::Corrupt)??,
            fields.next().ok_or(Error::Corrupt)??,
            fields.next().ok_or(Error::Corrupt)??,
            fields.next().ok_or(Error::Corrupt)??,
            fields.next().ok_or(Error::Corrupt)??,
        ];
        if fields.next().is_some() {
            return Err(Error::Corrupt);
        }
        let (
            SqliteValue::Text(kind, encoding),
            SqliteValue::Text(name, name_encoding),
            SqliteValue::Text(owner, owner_encoding),
            SqliteValue::Integer(root),
        ) = (kind, name, owner, root)
        else {
            return Err(Error::Corrupt);
        };
        if !text(kind, encoding)?.eq_ignore_ascii_case("table") {
            return Err(Error::Unsupported);
        }
        let name = text(name, name_encoding)?;
        let owner = text(owner, owner_encoding)?;
        let root = u32::try_from(root).map_err(|_| Error::Corrupt)?;
        if !valid_name(&name)
            || !name.eq_ignore_ascii_case(&owner)
            || root == 1
            || root > max_root
            || (root != 0 && super::page_offset(page_size, root) == super::LOCK_OFFSET)
        {
            return Err(Error::Corrupt);
        }
        if root == 0 {
            return Err(Error::Unsupported);
        }
        let SqliteValue::Text(sql, encoding) = sql else {
            return Err(Error::Corrupt);
        };
        if name.eq_ignore_ascii_case(target.table) {
            if seen || root != table.root_page {
                return Err(Error::Corrupt);
            }
            seen = true;
        } else {
            if root == table.root_page {
                return Err(Error::Corrupt);
            }
            let sql = text(sql, encoding)?;
            sqlite_rowid_columns(&sql, &name)?;
        }
        Ok(ControlFlow::<()>::Continue(()))
    })?;
    if !seen {
        return Err(Error::Corrupt);
    }
    Ok(BlobColumn {
        root: table.root_page,
        columns: columns.len(),
        index,
        rowid_alias,
    })
}

pub(super) fn validate_payload(
    reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
    row: &RowPayload,
    column: &BlobColumn,
) -> Result<Range<usize>> {
    let mut parts = row.parts();
    let first = parts.next(reader)?.ok_or(Error::Corrupt)?;
    let bytes = &reader.page(first.page)?[first.start..first.start + first.len];
    let header = record_header(bytes)?.end;
    if header > row.len() || header > 9 * (column.columns + 1) {
        return Err(Error::Corrupt);
    }
    let mut scratch = [0; MAX_RECORD_HEADER];
    let prefix = header.min(bytes.len());
    scratch[..prefix].copy_from_slice(&bytes[..prefix]);
    while let Some(part) = parts.next(reader)? {
        if part.offset < header {
            let count = part.len.min(header - part.offset);
            let bytes = reader.page(part.page)?;
            scratch[part.offset..part.offset + count]
                .copy_from_slice(&bytes[part.start..part.start + count]);
        }
    }
    blob_range(
        &scratch[..header],
        row.len(),
        column.index,
        column.columns,
        column.rowid_alias,
    )
}

fn write_payload<W: ReadAt + WriteImage>(
    reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
    row: &RowPayload,
    blob: Range<usize>,
    source: &mut impl ReadAt,
    mut transaction: WalTransaction<'_, W>,
) -> Result<()> {
    let mut copied = 0;
    let mut parts = row.parts();
    while let Some(part) = parts.next(reader)? {
        let first = blob.start.max(part.offset);
        let end = blob.end.min(part.offset + part.len);
        if first < end {
            if first - blob.start != copied {
                return Err(Error::Corrupt);
            }
            let start = part.start + first - part.offset;
            let count = end - first;
            let page = reader.page_for_write(part.page)?;
            source.read_exact_at(copied as u64, &mut page[start..start + count])?;
            copied += count;
            if copied == blob.len() {
                let database_pages = transaction.page_count();
                return transaction.commit(part.page, page, database_pages);
            }
            transaction.append_page(part.page, page)?;
        }
    }
    Err(Error::Corrupt)
}
