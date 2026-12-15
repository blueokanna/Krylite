use alloc::{string::String, vec::Vec};
use core::ops::ControlFlow;

use super::{
    DATABASE_HEADER, LOCK_OFFSET, MAGIC, MAX_PAGE, MAX_PAYLOAD, SqliteValue, TextEncoding,
    local_payload, page_offset, put_varint, valid_page_size,
};
use crate::model::{Bounds, Schema, table_name};
use crate::tree;
use crate::{Affinity, Error, Result, Snapshot, StorageError, Value};

/// A private output image. Publish the image only after `export_sqlite` succeeds.
pub trait WriteImage {
    fn set_len(&mut self, size: u64) -> core::result::Result<(), StorageError>;
    fn write_all_at(&mut self, offset: u64, bytes: &[u8])
    -> core::result::Result<(), StorageError>;
    fn sync(&mut self) -> core::result::Result<(), StorageError>;
}

impl WriteImage for Vec<u8> {
    fn set_len(&mut self, size: u64) -> core::result::Result<(), StorageError> {
        let size = usize::try_from(size).map_err(|_| StorageError(1))?;
        self.try_reserve_exact(size.saturating_sub(self.len()))
            .map_err(|_| StorageError(1))?;
        self.resize(size, 0);
        Ok(())
    }

    fn write_all_at(
        &mut self,
        offset: u64,
        bytes: &[u8],
    ) -> core::result::Result<(), StorageError> {
        let offset = usize::try_from(offset).map_err(|_| StorageError(1))?;
        let end = offset.checked_add(bytes.len()).ok_or(StorageError(1))?;
        if end > self.len() {
            WriteImage::set_len(self, end as u64)?;
        }
        self[offset..end].copy_from_slice(bytes);
        Ok(())
    }

    fn sync(&mut self) -> core::result::Result<(), StorageError> {
        Ok(())
    }
}

fn zeros(size: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Error::OutOfMemory)?;
    bytes.resize(size, 0);
    Ok(bytes)
}

fn push<T>(values: &mut Vec<T>, value: T) -> Result<()> {
    values.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
    values.push(value);
    Ok(())
}

fn varint_width(value: u64) -> usize {
    put_varint(value, &mut [0; 9]).len()
}

fn serial(value: SqliteValue<'_>) -> Result<(u64, usize)> {
    let (code, width) = match value {
        SqliteValue::Null => (0, 0),
        SqliteValue::Integer(0) => (8, 0),
        SqliteValue::Integer(1) => (9, 0),
        SqliteValue::Integer(value) => {
            if i8::try_from(value).is_ok() {
                (1, 1)
            } else if i16::try_from(value).is_ok() {
                (2, 2)
            } else if (-(1 << 23)..(1 << 23)).contains(&value) {
                (3, 3)
            } else if i32::try_from(value).is_ok() {
                (4, 4)
            } else if (-(1 << 47)..(1 << 47)).contains(&value) {
                (5, 6)
            } else {
                (6, 8)
            }
        }
        SqliteValue::Real(_) => (7, 8),
        SqliteValue::Text(bytes, TextEncoding::Utf8) | SqliteValue::Blob(bytes) => {
            if bytes.len() > MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            let text = u64::from(matches!(value, SqliteValue::Text(..)));
            (12 + 2 * bytes.len() as u64 + text, bytes.len())
        }
        SqliteValue::Text(..) => return Err(Error::Unsupported),
    };
    Ok((code, width))
}

fn encode_record<'a>(
    record: &mut Vec<u8>,
    values: impl Iterator<Item = SqliteValue<'a>> + Clone,
    max_record_bytes: usize,
) -> Result<()> {
    let mut serial_bytes = 0usize;
    let mut body = 0usize;
    for value in values.clone() {
        let (code, width) = serial(value)?;
        serial_bytes = serial_bytes
            .checked_add(varint_width(code))
            .ok_or(Error::Limit)?;
        body = body.checked_add(width).ok_or(Error::Limit)?;
    }
    let mut header = serial_bytes.checked_add(1).ok_or(Error::Limit)?;
    loop {
        let sized = serial_bytes + varint_width(header as u64);
        if sized == header {
            break;
        }
        header = sized;
    }
    let len = header
        .checked_add(body)
        .filter(|&size| size <= max_record_bytes)
        .ok_or(Error::Limit)?;
    record.clear();
    record
        .try_reserve_exact(len)
        .map_err(|_| Error::OutOfMemory)?;
    record.extend_from_slice(put_varint(header as u64, &mut [0; 9]));
    for value in values.clone() {
        record.extend_from_slice(put_varint(serial(value)?.0, &mut [0; 9]));
    }
    for value in values {
        match value {
            SqliteValue::Null => {}
            SqliteValue::Integer(value) => {
                let width = serial(SqliteValue::Integer(value))?.1;
                record.extend_from_slice(&value.to_be_bytes()[8 - width..]);
            }
            SqliteValue::Real(value) => record.extend_from_slice(&value.to_be_bytes()),
            SqliteValue::Text(bytes, _) | SqliteValue::Blob(bytes) => {
                record.extend_from_slice(bytes)
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Child {
    page: u32,
    max: i64,
}

struct Page {
    bytes: Vec<u8>,
    header: usize,
    pointers: usize,
    top: usize,
    count: usize,
}

impl Page {
    fn new(size: usize) -> Result<Self> {
        Ok(Self {
            bytes: zeros(size)?,
            header: 0,
            pointers: 0,
            top: size,
            count: 0,
        })
    }

    fn reset(&mut self, header: usize, kind: u8) {
        self.bytes.fill(0);
        self.bytes[header] = kind;
        self.header = header;
        self.pointers = header + if kind == 5 { 12 } else { 8 };
        self.top = self.bytes.len();
        self.count = 0;
    }

    fn fits(&self, length: usize) -> bool {
        self.pointers + (self.count + 1) * 2 + length <= self.top
    }

    fn append(&mut self, pieces: &[&[u8]]) -> Result<()> {
        let length: usize = pieces.iter().map(|bytes| bytes.len()).sum();
        if !self.fits(length) {
            return Err(Error::Limit);
        }
        self.top -= length;
        let mut offset = self.top;
        for bytes in pieces {
            self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
            offset += bytes.len();
        }
        let pointer = self.pointers + self.count * 2;
        self.bytes[pointer..pointer + 2].copy_from_slice(&(self.top as u16).to_be_bytes());
        self.count += 1;
        Ok(())
    }

    fn release_header(&mut self) {
        let end = self.pointers + self.count * 2;
        self.bytes.copy_within(self.header..end, 0);
        self.bytes[end - self.header..end].fill(0);
        self.pointers -= self.header;
        self.header = 0;
    }

    fn finish(&mut self) {
        let header = self.header;
        self.bytes[header + 3..header + 5].copy_from_slice(&(self.count as u16).to_be_bytes());
        self.bytes[header + 5..header + 7].copy_from_slice(&(self.top as u16).to_be_bytes());
    }
}

struct Writer<'a, S> {
    sink: &'a mut S,
    pages: u32,
    scratch: Page,
}

impl<S: WriteImage> Writer<'_, S> {
    fn size(&self) -> usize {
        self.scratch.bytes.len()
    }

    fn allocate(&mut self) -> Result<u32> {
        let mut page = self.pages.checked_add(1).ok_or(Error::Limit)?;
        if page_offset(self.size(), page) == LOCK_OFFSET {
            page += 1;
        }
        if page > MAX_PAGE {
            return Err(Error::Limit);
        }
        self.pages = page;
        Ok(page)
    }

    fn overflow(&mut self, mut bytes: &[u8]) -> Result<u32> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let size = self.size();
        let mut page = self.allocate()?;
        let first = page;
        while !bytes.is_empty() {
            let count = bytes.len().min(size - 4);
            let next = if count == bytes.len() {
                0
            } else {
                self.allocate()?
            };
            self.scratch.bytes[..4].copy_from_slice(&next.to_be_bytes());
            self.scratch.bytes[4..4 + count].copy_from_slice(&bytes[..count]);
            self.scratch.bytes[4 + count..].fill(0);
            self.sink
                .write_all_at(page_offset(size, page), &self.scratch.bytes)?;
            page = next;
            bytes = &bytes[count..];
        }
        Ok(first)
    }

    fn interior_capacity(&self, header: usize) -> usize {
        // Each cell can require four child bytes, nine key bytes and a two-byte slot.
        (self.size() - header - 12) / 15 + 1
    }

    fn interior(&mut self, children: &[Child], root: Option<u32>) -> Result<Child> {
        let (right, left) = children.split_last().ok_or(Error::Corrupt)?;
        let page = match root {
            Some(root) => root,
            None => self.allocate()?,
        };
        let header = if page == 1 { DATABASE_HEADER } else { 0 };
        self.scratch.reset(header, 5);
        for child in left {
            let mut key = [0; 9];
            self.scratch.append(&[
                &child.page.to_be_bytes(),
                put_varint(child.max as u64, &mut key),
            ])?;
        }
        self.scratch.bytes[header + 8..header + 12].copy_from_slice(&right.page.to_be_bytes());
        self.scratch.finish();
        self.sink
            .write_all_at(page_offset(self.size(), page), &self.scratch.bytes)?;
        Ok(Child {
            page,
            max: right.max,
        })
    }

    fn add_child(
        &mut self,
        levels: &mut Vec<Vec<Child>>,
        level: usize,
        child: Child,
    ) -> Result<()> {
        if level == levels.len() {
            push(levels, Vec::new())?;
        }
        let children = &mut levels[level];
        push(children, child)?;
        let capacity = self.interior_capacity(0);
        if children.len() == capacity + 2 {
            let parent = self.interior(&children[..capacity], None)?;
            children.copy_within(capacity.., 0);
            children.truncate(2);
            self.add_child(levels, level + 1, parent)?;
        }
        Ok(())
    }

    fn finish_levels(&mut self, levels: &mut Vec<Vec<Child>>, schema: bool) -> Result<u32> {
        let capacity = self.interior_capacity(0);
        let top_capacity = self.interior_capacity(if schema { DATABASE_HEADER } else { 0 });
        let mut level = 0;
        loop {
            let is_top = level + 1 == levels.len();
            let children = core::mem::take(&mut levels[level]);
            if is_top && children.len() <= top_capacity {
                if children.len() == 1 && !schema {
                    return Ok(children[0].page);
                }
                return self
                    .interior(&children, schema.then_some(1))
                    .map(|root| root.page);
            }
            if children.len() <= capacity && !is_top {
                let parent = self.interior(&children, None)?;
                self.add_child(levels, level + 1, parent)?;
            } else {
                let (left, right) = children.split_at(children.len() / 2);
                let left = self.interior(left, None)?;
                let right = self.interior(right, None)?;
                self.add_child(levels, level + 1, left)?;
                self.add_child(levels, level + 1, right)?;
            }
            level += 1;
        }
    }
}

struct TableWriter {
    leaf: Page,
    levels: Vec<Vec<Child>>,
    max: Option<i64>,
    schema: bool,
}

impl TableWriter {
    fn new(size: usize, schema: bool) -> Result<Self> {
        let mut leaf = Page::new(size)?;
        leaf.reset(if schema { DATABASE_HEADER } else { 0 }, 13);
        Ok(Self {
            leaf,
            levels: Vec::new(),
            max: None,
            schema,
        })
    }

    fn flush(&mut self, writer: &mut Writer<'_, impl WriteImage>) -> Result<()> {
        let max = self.max.ok_or(Error::Corrupt)?;
        let page = writer.allocate()?;
        self.leaf.finish();
        writer
            .sink
            .write_all_at(page_offset(writer.size(), page), &self.leaf.bytes)?;
        writer.add_child(&mut self.levels, 0, Child { page, max })?;
        self.leaf.reset(0, 13);
        Ok(())
    }

    fn add(
        &mut self,
        writer: &mut Writer<'_, impl WriteImage>,
        key: i64,
        record: &[u8],
    ) -> Result<()> {
        let mut len = [0; 9];
        let mut rowid = [0; 9];
        let len = put_varint(record.len() as u64, &mut len);
        let rowid = put_varint(key as u64, &mut rowid);
        let local = local_payload(writer.size(), record.len());
        let length = len.len() + rowid.len() + local + if local < record.len() { 4 } else { 0 };
        if !self.leaf.fits(length) {
            if self.leaf.header != 0 {
                self.leaf.release_header();
            }
            if !self.leaf.fits(length) {
                self.flush(writer)?;
            }
        }
        let overflow = writer.overflow(&record[local..])?;
        let page = overflow.to_be_bytes();
        let pointer = if overflow == 0 { &[] } else { &page[..] };
        self.leaf.append(&[len, rowid, &record[..local], pointer])?;
        self.max = Some(key);
        Ok(())
    }

    fn finish(mut self, writer: &mut Writer<'_, impl WriteImage>) -> Result<u32> {
        if self.levels.is_empty() && (!self.schema || self.leaf.header != 0) {
            let page = if self.schema { 1 } else { writer.allocate()? };
            self.leaf.finish();
            writer
                .sink
                .write_all_at(page_offset(writer.size(), page), &self.leaf.bytes)?;
            return Ok(page);
        }
        self.flush(writer)?;
        writer.finish_levels(&mut self.levels, self.schema)
    }
}

fn quoted(sql: &mut String, name: &str) -> Result<()> {
    sql.try_reserve(name.len() * 2 + 2)
        .map_err(|_| Error::OutOfMemory)?;
    sql.push('"');
    for character in name.chars() {
        if character == '"' {
            sql.push('"');
        }
        sql.push(character);
    }
    sql.push('"');
    Ok(())
}

fn schema_sql(name: &str, schema: &Schema) -> Result<String> {
    let mut sql = String::new();
    sql.try_reserve(64 + schema.columns().len() * 32)
        .map_err(|_| Error::OutOfMemory)?;
    sql.push_str("CREATE TABLE ");
    quoted(&mut sql, name)?;
    sql.push('(');
    for (index, column) in schema.columns().iter().enumerate() {
        if index != 0 {
            sql.push(',');
        }
        quoted(&mut sql, &column.name)?;
        sql.try_reserve(21).map_err(|_| Error::OutOfMemory)?;
        sql.push_str(match column.affinity {
            Affinity::Blob => " BLOB",
            Affinity::Text => " TEXT",
            Affinity::Integer if index == schema.primary_key() => " INTEGER PRIMARY KEY",
            Affinity::Integer => " INTEGER",
            Affinity::Real => " REAL",
            Affinity::Numeric => " NUMERIC",
        });
    }
    sql.push(')');
    Ok(sql)
}

fn as_sqlite(value: &Value) -> SqliteValue<'_> {
    match value {
        Value::Null => SqliteValue::Null,
        Value::Integer(value) => SqliteValue::Integer(*value),
        Value::Real(value) => SqliteValue::Real(*value),
        Value::Text(value) => SqliteValue::Text(value.as_bytes(), TextEncoding::Utf8),
        Value::Blob(value) => SqliteValue::Blob(value),
    }
}

/// Streaming builder for a private SQLite image. Input rows need no resident index.
pub struct SqliteImageWriter<'a, S> {
    writer: Writer<'a, S>,
    catalog: TableWriter,
    names: Vec<String>,
    record: Vec<u8>,
    max_record_bytes: usize,
    failed: bool,
}

/// An ordered row stream for a table under construction.
pub struct SqliteRows<'table, 'sink, S> {
    writer: &'table mut Writer<'sink, S>,
    table: &'table mut TableWriter,
    schema: &'table Schema,
    record: &'table mut Vec<u8>,
    max_record_bytes: usize,
    failed: bool,
}

impl<S: WriteImage> SqliteRows<'_, '_, S> {
    /// Append values in schema order using a strictly increasing rowid. The
    /// primary-key slot may contain NULL or the supplied rowid.
    pub fn append(&mut self, key: i64, values: &[Value]) -> Result<()> {
        if self.failed {
            return Err(Error::Poisoned);
        }
        let result = self.append_inner(key, values);
        self.failed = result.is_err();
        result
    }

    fn append_inner(&mut self, key: i64, values: &[Value]) -> Result<()> {
        let key_index = self.schema.primary_key();
        if self.table.max.is_some_and(|previous| previous >= key)
            || values.len() != self.schema.columns().len()
        {
            return Err(Error::InvalidValue);
        }
        if !matches!(&values[key_index], Value::Null) && values[key_index] != Value::Integer(key) {
            return Err(Error::InvalidValue);
        }
        if values
            .iter()
            .any(|value| matches!(value, Value::Real(real) if real.is_nan()))
        {
            return Err(Error::InvalidValue);
        }
        let values = values.iter().enumerate().map(|(index, value)| {
            if index == key_index {
                SqliteValue::Null
            } else {
                as_sqlite(value)
            }
        });
        encode_record(self.record, values, self.max_record_bytes)?;
        self.table.add(self.writer, key, self.record)
    }
}

impl<'a, S: WriteImage> SqliteImageWriter<'a, S> {
    /// Start a new image, truncating the private destination. The record limit
    /// applies to both user rows and SQLite catalog records.
    pub fn begin(sink: &'a mut S, page_size: usize, max_record_bytes: usize) -> Result<Self> {
        if !valid_page_size(page_size) || !(1..=MAX_PAYLOAD).contains(&max_record_bytes) {
            return Err(Error::InvalidConfig);
        }
        let scratch = Page::new(page_size)?;
        let catalog = TableWriter::new(page_size, true)?;
        sink.set_len(0)?;
        Ok(Self {
            writer: Writer {
                sink,
                pages: 1,
                scratch,
            },
            catalog,
            names: Vec::new(),
            record: Vec::new(),
            max_record_bytes,
            failed: false,
        })
    }

    /// Build one table from a sorted stream. Any error after writing begins
    /// prevents publication of this image through `finish`.
    pub fn add_table(
        &mut self,
        name: &str,
        schema: &Schema,
        write: impl FnOnce(&mut SqliteRows<'_, 'a, S>) -> Result<()>,
    ) -> Result<()> {
        if self.failed {
            return Err(Error::Poisoned);
        }
        let canonical = table_name(name)?;
        let name_index = self
            .names
            .binary_search_by(|existing| existing.as_str().cmp(canonical.as_ref()))
            .err()
            .ok_or(Error::AlreadyExists)?;
        let sql = schema_sql(name, schema)?;
        self.names.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        let mut output = TableWriter::new(self.writer.size(), false)?;
        self.failed = true;
        let mut rows = SqliteRows {
            writer: &mut self.writer,
            table: &mut output,
            schema,
            record: &mut self.record,
            max_record_bytes: self.max_record_bytes,
            failed: false,
        };
        write(&mut rows)?;
        if rows.failed {
            return Err(Error::Poisoned);
        }
        let root = output.finish(&mut self.writer)?;
        let name_value = SqliteValue::Text(name.as_bytes(), TextEncoding::Utf8);
        encode_record(
            &mut self.record,
            [
                SqliteValue::Text(b"table", TextEncoding::Utf8),
                name_value,
                name_value,
                SqliteValue::Integer(i64::from(root)),
                SqliteValue::Text(sql.as_bytes(), TextEncoding::Utf8),
            ]
            .into_iter(),
            self.max_record_bytes,
        )?;
        let key = i64::try_from(self.names.len() + 1).map_err(|_| Error::Limit)?;
        self.catalog.add(&mut self.writer, key, &self.record)?;
        self.names.insert(name_index, canonical.into_owned());
        self.failed = false;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        if self.failed {
            return Err(Error::Poisoned);
        }
        self.catalog.finish(&mut self.writer)?;
        finish_image(&mut self.writer)
    }
}

fn finish_image(writer: &mut Writer<'_, impl WriteImage>) -> Result<()> {
    let page_size = writer.size();
    let mut header = [0; DATABASE_HEADER];
    header[..16].copy_from_slice(MAGIC);
    let page_size_field = u16::try_from(page_size).unwrap_or(1);
    header[16..18].copy_from_slice(&page_size_field.to_be_bytes());
    header[18..24].copy_from_slice(&[1, 1, 0, 64, 32, 32]);
    header[24..28].copy_from_slice(&1u32.to_be_bytes());
    header[28..32].copy_from_slice(&writer.pages.to_be_bytes());
    header[40..44].copy_from_slice(&1u32.to_be_bytes());
    header[44..48].copy_from_slice(&4u32.to_be_bytes());
    header[56..60].copy_from_slice(&1u32.to_be_bytes());
    header[92..96].copy_from_slice(&1u32.to_be_bytes());
    // This writer does not claim a SQLite library version in bytes 96..100.
    writer.sink.write_all_at(0, &header)?;
    writer
        .sink
        .set_len(u64::from(writer.pages) * page_size as u64)?;
    writer.sink.sync()?;
    Ok(())
}

/// Build a standard SQLite file from a committed Krylite snapshot. The output is
/// truncated before writing. The destination is synchronized on success.
pub fn export_sqlite(
    snapshot: &Snapshot,
    sink: &mut impl WriteImage,
    page_size: usize,
) -> Result<()> {
    let mut image = SqliteImageWriter::begin(sink, page_size, MAX_PAYLOAD)?;
    for (name, table) in &snapshot.state().tables {
        image.add_table(name, &table.schema, |out| {
            let status = tree::scan(&table.tree, Bounds::ALL, false, &mut |key, row| match out
                .append(key, row)
            {
                Ok(()) => ControlFlow::Continue(()),
                Err(error) => ControlFlow::Break(error),
            });
            match status {
                ControlFlow::Break(error) => Err(error),
                ControlFlow::Continue(()) => Ok(()),
            }
        })?;
    }
    image.finish()
}
