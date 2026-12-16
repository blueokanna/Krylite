use alloc::{string::String, vec::Vec};
use core::ops::ControlFlow;

use super::{
    DATABASE_HEADER, LOCK_OFFSET, MAGIC, MAX_PAGE, MAX_PAYLOAD, ReadAt, SqliteValue, TextEncoding,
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

#[derive(Clone, Copy)]
enum Field<'a> {
    Value(SqliteValue<'a>),
    StreamedBlob(usize),
}

fn serial(field: Field<'_>) -> Result<(u64, usize)> {
    let value = match field {
        Field::Value(value) => value,
        Field::StreamedBlob(len) => return Ok((12 + 2 * len as u64, len)),
    };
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

enum Body<'a> {
    Bytes(&'a [u8]),
    Number([u8; 8], usize),
    Stream(usize),
}

impl<'a> Field<'a> {
    fn body(self) -> Result<Body<'a>> {
        Ok(match self {
            Field::StreamedBlob(len) => Body::Stream(len),
            Field::Value(SqliteValue::Null) => Body::Bytes(&[]),
            Field::Value(SqliteValue::Integer(value)) => {
                Body::Number(value.to_be_bytes(), serial(self)?.1)
            }
            Field::Value(SqliteValue::Real(value)) => Body::Number(value.to_be_bytes(), 8),
            Field::Value(SqliteValue::Blob(bytes) | SqliteValue::Text(bytes, _)) => {
                Body::Bytes(bytes)
            }
        })
    }
}

struct Payload<'data, 'source, I> {
    fields: I,
    current: Body<'data>,
    offset: usize,
    len: usize,
    source: Option<&'source mut dyn ReadAt>,
}

impl<'a, I: Iterator<Item = Field<'a>>> Payload<'a, '_, I> {
    fn fill(&mut self, mut dest: &mut [u8]) -> Result<()> {
        while !dest.is_empty() {
            let remaining = match self.current {
                Body::Bytes(bytes) => bytes.len(),
                Body::Number(_, len) | Body::Stream(len) => len,
            } - self.offset;
            if remaining == 0 {
                self.current = self.fields.next().ok_or(Error::Corrupt)?.body()?;
                self.offset = 0;
                continue;
            }
            let count = remaining.min(dest.len());
            let (chunk, tail) = dest.split_at_mut(count);
            match &self.current {
                Body::Bytes(bytes) => {
                    chunk.copy_from_slice(&bytes[self.offset..self.offset + count]);
                }
                Body::Number(bytes, len) => {
                    let start = 8 - len + self.offset;
                    chunk.copy_from_slice(&bytes[start..start + count]);
                }
                Body::Stream(_) => self
                    .source
                    .as_deref_mut()
                    .ok_or(Error::Corrupt)?
                    .read_exact_at(self.offset as u64, chunk)?,
            }
            self.offset += count;
            dest = tail;
        }
        Ok(())
    }
}

struct RecordEncoder {
    header: Vec<u8>,
    max_bytes: usize,
}

impl RecordEncoder {
    fn encode<'data, 'source, I>(
        &'data mut self,
        fields: I,
        source: Option<&'source mut dyn ReadAt>,
    ) -> Result<Payload<'data, 'source, I>>
    where
        I: Iterator<Item = Field<'data>> + Clone,
    {
        let mut serial_bytes = 0usize;
        let mut body = 0usize;
        for field in fields.clone() {
            let (code, width) = serial(field)?;
            serial_bytes = serial_bytes
                .checked_add(varint_width(code))
                .ok_or(Error::Limit)?;
            body = body.checked_add(width).ok_or(Error::Limit)?;
        }
        let mut header = serial_bytes.checked_add(1).ok_or(Error::Limit)?;
        loop {
            let sized = serial_bytes
                .checked_add(varint_width(header as u64))
                .ok_or(Error::Limit)?;
            if sized == header {
                break;
            }
            header = sized;
        }
        let len = header
            .checked_add(body)
            .filter(|&size| size <= self.max_bytes)
            .ok_or(Error::Limit)?;
        self.header.clear();
        self.header
            .try_reserve_exact(header)
            .map_err(|_| Error::OutOfMemory)?;
        self.header
            .extend_from_slice(put_varint(header as u64, &mut [0; 9]));
        for field in fields.clone() {
            self.header
                .extend_from_slice(put_varint(serial(field)?.0, &mut [0; 9]));
        }
        Ok(Payload {
            fields,
            current: Body::Bytes(&self.header),
            offset: 0,
            len,
            source,
        })
    }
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
        let mut cell = self.reserve_cell(length)?;
        for bytes in pieces {
            let (dest, remaining) = cell.split_at_mut(bytes.len());
            dest.copy_from_slice(bytes);
            cell = remaining;
        }
        Ok(())
    }

    fn reserve_cell(&mut self, length: usize) -> Result<&mut [u8]> {
        if !self.fits(length) {
            return Err(Error::Limit);
        }
        self.top -= length;
        let pointer = self.pointers + self.count * 2;
        self.bytes[pointer..pointer + 2].copy_from_slice(&(self.top as u16).to_be_bytes());
        self.count += 1;
        Ok(&mut self.bytes[self.top..self.top + length])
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
    overflow_buffer: Vec<u8>,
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

    fn overflow(
        &mut self,
        mut remaining: usize,
        mut fill: impl FnMut(&mut [u8]) -> Result<()>,
    ) -> Result<u32> {
        let size = self.size();
        let capacity = size - 4;
        let batch_pages = remaining.div_ceil(capacity).min((64 * 1024) / size);
        let first = self.allocate()?;
        let mut page = first;
        while remaining != 0 {
            let start = page;
            let mut pages = remaining.div_ceil(capacity).min(batch_pages);
            let offset = page_offset(size, start);
            if offset < LOCK_OFFSET {
                pages = pages.min(((LOCK_OFFSET - offset) / size as u64) as usize);
            }
            let more = remaining > pages * capacity;
            let last = start.checked_add(pages as u32 - 1).ok_or(Error::Limit)?;
            if last > MAX_PAGE {
                return Err(Error::Limit);
            }
            self.pages = last;
            let next = if more { self.allocate()? } else { 0 };
            let buffer = if pages == 1 {
                &mut self.scratch.bytes
            } else {
                let len = pages * size;
                self.overflow_buffer
                    .try_reserve_exact(len.saturating_sub(self.overflow_buffer.len()))
                    .map_err(|_| Error::OutOfMemory)?;
                if len > self.overflow_buffer.len() {
                    self.overflow_buffer.resize(len, 0);
                }
                &mut self.overflow_buffer[..len]
            };
            for (i, chunk) in buffer.chunks_exact_mut(size).enumerate() {
                let link = if i + 1 == pages {
                    next
                } else {
                    start + i as u32 + 1
                };
                let count = remaining.min(capacity);
                chunk[..4].copy_from_slice(&link.to_be_bytes());
                fill(&mut chunk[4..4 + count])?;
                chunk[4 + count..].fill(0);
                remaining -= count;
            }
            self.sink.write_all_at(offset, buffer)?;
            page = next;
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

    fn add<'data>(
        &mut self,
        writer: &mut Writer<'_, impl WriteImage>,
        key: i64,
        mut record: Payload<'data, '_, impl Iterator<Item = Field<'data>>>,
    ) -> Result<()> {
        let mut len = [0; 9];
        let mut rowid = [0; 9];
        let len = put_varint(record.len as u64, &mut len);
        let rowid = put_varint(key as u64, &mut rowid);
        let local = local_payload(writer.size(), record.len);
        let overflow = record.len - local;
        let length = len.len() + rowid.len() + local + if overflow != 0 { 4 } else { 0 };
        if !self.leaf.fits(length) {
            if self.leaf.header != 0 {
                self.leaf.release_header();
            }
            if !self.leaf.fits(length) {
                self.flush(writer)?;
            }
        }
        let cell = self.leaf.reserve_cell(length)?;
        let (length_field, cell) = cell.split_at_mut(len.len());
        length_field.copy_from_slice(len);
        let (rowid_field, cell) = cell.split_at_mut(rowid.len());
        rowid_field.copy_from_slice(rowid);
        let (payload, pointer) = cell.split_at_mut(local);
        record.fill(payload)?;
        if overflow != 0 {
            let first = writer.overflow(overflow, |dest| record.fill(dest))?;
            pointer.copy_from_slice(&first.to_be_bytes());
        }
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

pub(super) fn local_field<'a>(
    value: &'a Value,
    expected: u64,
    number: &'a mut [u8; 8],
) -> Result<Option<&'a [u8]>> {
    let field = Field::Value(as_sqlite(value));
    if serial(field)?.0 != expected {
        return Ok(None);
    }
    Ok(Some(match field.body()? {
        Body::Bytes(bytes) => bytes,
        Body::Number(bytes, n) => {
            *number = bytes;
            &number[8 - n..]
        }
        Body::Stream(_) => return Err(Error::InvalidValue),
    }))
}

pub(crate) fn encode_record<'a>(
    values: impl Iterator<Item = &'a Value> + Clone,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut encoder = RecordEncoder {
        header: Vec::new(),
        max_bytes: limit.min(MAX_PAYLOAD),
    };
    let mut payload = encoder.encode(values.map(|v| Field::Value(as_sqlite(v))), None)?;
    let mut bytes = zeros(payload.len)?;
    payload.fill(&mut bytes)?;
    Ok(bytes)
}

/// Streaming builder for a private SQLite image. Input rows need no resident index.
pub struct SqliteImageWriter<'a, S> {
    writer: Writer<'a, S>,
    catalog: TableWriter,
    names: Vec<String>,
    encoder: RecordEncoder,
    failed: bool,
}

/// An ordered row stream for a table under construction.
pub struct SqliteRows<'table, 'sink, S> {
    writer: &'table mut Writer<'sink, S>,
    table: &'table mut TableWriter,
    schema: &'table Schema,
    encoder: &'table mut RecordEncoder,
    failed: bool,
}

impl<S: WriteImage> SqliteRows<'_, '_, S> {
    /// Append values in schema order using a strictly increasing rowid. The
    /// primary-key slot may contain NULL or the supplied rowid.
    pub fn append(&mut self, key: i64, values: &[Value]) -> Result<()> {
        self.append_row(key, values, None)
    }

    /// Append a row with one BLOB read directly into SQLite pages. Pass NULL
    /// in `blob_column`, which uses a zero-based index in schema order and
    /// must differ from the primary key. An empty source encodes an empty BLOB.
    /// The source reports its length once and serves sequential reads at most
    /// one page in size. Its contents must stay stable throughout the call.
    pub fn append_blob(
        &mut self,
        key: i64,
        values: &[Value],
        blob_column: usize,
        source: &mut dyn ReadAt,
    ) -> Result<()> {
        self.append_row(key, values, Some((blob_column, source)))
    }

    fn append_row(
        &mut self,
        key: i64,
        values: &[Value],
        blob: Option<(usize, &mut dyn ReadAt)>,
    ) -> Result<()> {
        if self.failed {
            return Err(Error::Poisoned);
        }
        let result = self.append_inner(key, values, blob);
        self.failed = result.is_err();
        result
    }

    fn append_inner(
        &mut self,
        key: i64,
        values: &[Value],
        blob: Option<(usize, &mut dyn ReadAt)>,
    ) -> Result<()> {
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
        let (blob_field, source) = match blob {
            Some((index, source)) => {
                if index == key_index || !matches!(values.get(index), Some(Value::Null)) {
                    return Err(Error::InvalidValue);
                }
                let len = usize::try_from(source.byte_len()?)
                    .ok()
                    .filter(|&len| len <= self.encoder.max_bytes)
                    .ok_or(Error::Limit)?;
                (Some((index, len)), Some(source))
            }
            None => (None, None),
        };
        let fields = values.iter().enumerate().map(|(index, value)| {
            if let Some((_, len)) = blob_field.filter(|&(column, _)| column == index) {
                return Field::StreamedBlob(len);
            }
            Field::Value(if index == key_index {
                SqliteValue::Null
            } else {
                as_sqlite(value)
            })
        });
        let record = self.encoder.encode(fields, source)?;
        self.table.add(self.writer, key, record)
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
                overflow_buffer: Vec::new(),
            },
            catalog,
            names: Vec::new(),
            encoder: RecordEncoder {
                header: Vec::new(),
                max_bytes: max_record_bytes,
            },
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
            encoder: &mut self.encoder,
            failed: false,
        };
        write(&mut rows)?;
        if rows.failed {
            return Err(Error::Poisoned);
        }
        let root = output.finish(&mut self.writer)?;
        let name_value = SqliteValue::Text(name.as_bytes(), TextEncoding::Utf8);
        let record = self.encoder.encode(
            [
                SqliteValue::Text(b"table", TextEncoding::Utf8),
                name_value,
                name_value,
                SqliteValue::Integer(i64::from(root)),
                SqliteValue::Text(sql.as_bytes(), TextEncoding::Utf8),
            ]
            .into_iter()
            .map(Field::Value),
            None,
        )?;
        let key = i64::try_from(self.names.len() + 1).map_err(|_| Error::Limit)?;
        self.catalog.add(&mut self.writer, key, record)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_batches_skip_the_lock_page() {
        #[derive(Default)]
        struct Sink(Vec<(u64, Vec<u8>)>);

        impl WriteImage for Sink {
            fn set_len(&mut self, _: u64) -> core::result::Result<(), StorageError> {
                Ok(())
            }

            fn write_all_at(
                &mut self,
                offset: u64,
                bytes: &[u8],
            ) -> core::result::Result<(), StorageError> {
                self.0.push((offset, bytes.to_vec()));
                Ok(())
            }

            fn sync(&mut self) -> core::result::Result<(), StorageError> {
                Ok(())
            }
        }

        let mut sink = Sink::default();
        let size = 512;
        let lock_page = (LOCK_OFFSET / size as u64) as u32 + 1;
        let mut writer = Writer {
            sink: &mut sink,
            pages: lock_page - 3,
            scratch: Page::new(size).unwrap(),
            overflow_buffer: Vec::new(),
        };
        let first = writer
            .overflow(3 * (size - 4) + 1, |page| {
                page.fill(0xaa);
                Ok(())
            })
            .unwrap();
        assert_eq!(first, lock_page - 2);
        assert_eq!(sink.0.len(), 2);
        let (offset, first) = &sink.0[0];
        assert_eq!(*offset, LOCK_OFFSET - 2 * size as u64);
        assert_eq!(first.len(), 2 * size);
        assert_eq!(super::super::be32(first, 0), Ok(lock_page - 1));
        assert_eq!(super::super::be32(first, size), Ok(lock_page + 1));
        let (offset, last) = &sink.0[1];
        assert_eq!(*offset, LOCK_OFFSET + size as u64);
        assert_eq!(last.len(), 2 * size);
        assert_eq!(super::super::be32(last, 0), Ok(lock_page + 2));
        assert_eq!(super::super::be32(last, size), Ok(0));
        assert_eq!(last[size + 4], 0xaa);
        assert!(last[size + 5..].iter().all(|&byte| byte == 0));
    }
}
