use alloc::string::String;
use core::ops::{ControlFlow, RangeInclusive};

use super::record::text;
use super::{
    DATABASE_HEADER, LOCK_OFFSET, MAGIC, MAX_PAGE, MAX_PAYLOAD, Record, SqliteValue, TextEncoding,
    be16, be32, local_payload, page_offset, take_varint, valid_page_size,
};
use crate::{Error, Result, StorageError};

/// Random access to an immutable, committed SQLite image. Produce an image with
/// SQLite's backup API or `VACUUM INTO` when the source database may be active.
pub trait ReadAt {
    fn byte_len(&self) -> core::result::Result<u64, StorageError>;
    fn read_exact_at(
        &mut self,
        offset: u64,
        buffer: &mut [u8],
    ) -> core::result::Result<(), StorageError>;
}

impl ReadAt for &[u8] {
    fn byte_len(&self) -> core::result::Result<u64, StorageError> {
        Ok(self.len() as u64)
    }

    fn read_exact_at(
        &mut self,
        offset: u64,
        buffer: &mut [u8],
    ) -> core::result::Result<(), StorageError> {
        let start = usize::try_from(offset).map_err(|_| StorageError(1))?;
        let end = start.checked_add(buffer.len()).ok_or(StorageError(1))?;
        buffer.copy_from_slice(self.get(start..end).ok_or(StorageError(1))?);
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SqliteTable {
    pub root_page: u32,
    pub create_sql: String,
}

/// Reads rowid B-trees with caller-supplied page and record buffers.
/// Opening and raw row operations require no heap allocations.
pub struct SqliteReader<S, B> {
    source: S,
    buffer: B,
    size: usize,
    usable: usize,
    pages: u32,
    encoding: TextEncoding,
    cache: [CacheEntry; 16],
    cache_pages: usize,
    overflow_scratch: bool,
    access: u64,
}

#[derive(Clone, Copy, Default)]
struct CacheEntry {
    page: u32,
    access: u64,
    validated_keys: Option<KeyRange>,
}

#[derive(Clone, Copy)]
struct KeyRange {
    lower: i64,
    upper: i64,
}

impl KeyRange {
    fn includes(self, key: i64) -> bool {
        self.lower <= key && key <= self.upper
    }

    fn overlaps(self, other: Self) -> bool {
        self.lower <= other.upper && other.lower <= self.upper
    }
}

struct TablePage<'a> {
    bytes: &'a [u8],
    count: usize,
    pointers: usize,
    content: usize,
    right_child: Option<u32>,
}

struct LeafCell {
    key: i64,
    len: usize,
    offset: usize,
    local: usize,
    overflow: Option<u32>,
}

impl<'a> TablePage<'a> {
    fn parse(bytes: &'a [u8], page: u32) -> Result<Self> {
        let header = if page == 1 { DATABASE_HEADER } else { 0 };
        let right_child = match bytes[header] {
            5 => Some(be32(bytes, header + 8)?),
            13 => None,
            2 | 10 => return Err(Error::Unsupported),
            _ => return Err(Error::Corrupt),
        };
        let pointers = header + if right_child.is_some() { 12 } else { 8 };
        let count = usize::from(be16(bytes, header + 3)?);
        let content = match be16(bytes, header + 5)? {
            0 => 65536,
            offset => usize::from(offset),
        };
        if pointers + count * 2 > content || content > bytes.len() || bytes[header + 7] > 60 {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            bytes,
            count,
            pointers,
            content,
            right_child,
        })
    }

    fn cell_offset(&self, cell: usize) -> Result<usize> {
        if cell >= self.count {
            return Err(Error::Corrupt);
        }
        let offset = usize::from(be16(self.bytes, self.pointers + cell * 2)?);
        if !(self.content..self.bytes.len()).contains(&offset) {
            return Err(Error::Corrupt);
        }
        Ok(offset)
    }

    fn interior_cell(&self, index: usize) -> Result<(u32, i64)> {
        let offset = self.cell_offset(index)?;
        let page = be32(self.bytes, offset)?;
        let (key, _) = take_varint(&self.bytes[offset + 4..])?;
        Ok((page, key as i64))
    }

    fn leaf_cell(&self, index: usize) -> Result<LeafCell> {
        let offset = self.cell_offset(index)?;
        let (len, len_width) = take_varint(&self.bytes[offset..])?;
        let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
        if len == 0 || len > MAX_PAYLOAD {
            return Err(Error::Corrupt);
        }
        let (key, key_width) = take_varint(&self.bytes[offset + len_width..])?;
        let offset = offset + len_width + key_width;
        let local = local_payload(self.bytes.len(), len);
        let end = offset.checked_add(local).ok_or(Error::Corrupt)?;
        if end > self.bytes.len() {
            return Err(Error::Corrupt);
        }
        let overflow = if local < len {
            Some(be32(self.bytes, end)?)
        } else {
            None
        };
        Ok(LeafCell {
            key: key as i64,
            len,
            offset,
            local,
            overflow,
        })
    }

    fn key(&self, index: usize) -> Result<i64> {
        if self.right_child.is_some() {
            Ok(self.interior_cell(index)?.1)
        } else {
            Ok(self.leaf_cell(index)?.key)
        }
    }

    fn validate_order(&self) -> Result<KeyRange> {
        let lower = self.key(0)?;
        let mut upper = lower;
        for index in 1..self.count {
            let key = self.key(index)?;
            if key <= upper {
                return Err(Error::Corrupt);
            }
            upper = key;
        }
        Ok(KeyRange { lower, upper })
    }

    fn lower_bound(&self, key: i64, strict: bool) -> Result<usize> {
        let mut start = 0;
        let mut end = self.count;
        while start < end {
            let mid = start + (end - start) / 2;
            let compare = self.key(mid)?;
            if compare < key || (strict && compare == key) {
                start = mid + 1;
            } else {
                end = mid;
            }
        }
        Ok(start)
    }

    fn child(&self, index: usize, parent: KeyRange) -> Result<(u32, KeyRange)> {
        let lower = if index == 0 {
            parent.lower
        } else {
            self.key(index - 1)?.checked_add(1).ok_or(Error::Corrupt)?
        };
        let (page, upper) = if index == self.count {
            (self.right_child.ok_or(Error::Corrupt)?, parent.upper)
        } else {
            self.interior_cell(index)?
        };
        if lower > upper {
            return Err(Error::Corrupt);
        }
        Ok((page, KeyRange { lower, upper }))
    }
}

struct Scan<'a, F> {
    keys: KeyRange,
    descending: bool,
    record: Option<&'a mut [u8]>,
    visit: F,
    remaining: u32,
    leaf_depth: Option<u8>,
}

fn cache_buffer(buffer: &mut impl AsMut<[u8]>, size: usize, index: usize) -> Result<&mut [u8]> {
    let end = (index + 1) * size;
    buffer
        .as_mut()
        .get_mut(index * size..end)
        .ok_or(Error::BufferTooSmall { required: end })
}

impl<S: ReadAt, B: AsMut<[u8]>> SqliteReader<S, B> {
    pub fn open(mut source: S, mut page_buffer: B) -> Result<Self> {
        let length = source.byte_len()?;
        if length < 512 {
            return Err(Error::Corrupt);
        }
        let mut header = [0; DATABASE_HEADER];
        source.read_exact_at(0, &mut header)?;
        if &header[..16] != MAGIC || header[21..24] != [64, 32, 32] {
            return Err(Error::Corrupt);
        }
        if header[18..20] != [1, 1] {
            return Err(Error::Unsupported);
        }
        let size = match be16(&header, 16)? {
            1 => 65536,
            size => usize::from(size),
        };
        if !valid_page_size(size) || !length.is_multiple_of(size as u64) {
            return Err(Error::Corrupt);
        }
        let usable = size - usize::from(header[20]);
        let physical = u32::try_from(length / size as u64).map_err(|_| Error::Corrupt)?;
        let declared = be32(&header, 28)?;
        let pages = if declared != 0 && be32(&header, 24)? == be32(&header, 92)? {
            declared
        } else {
            physical
        };
        if usable < 480 || pages > MAX_PAGE || pages > physical || be32(&header, 44)? > 4 {
            return Err(Error::Corrupt);
        }
        let encoding = match be32(&header, 56)? {
            0 if be32(&header, 44)? == 0 => TextEncoding::Utf8,
            1 => TextEncoding::Utf8,
            2 => TextEncoding::Utf16Le,
            3 => TextEncoding::Utf16Be,
            _ => return Err(Error::Corrupt),
        };
        let buffers = page_buffer.as_mut().len() / size;
        if buffers == 0 {
            return Err(Error::BufferTooSmall { required: size });
        }
        Ok(Self {
            source,
            buffer: page_buffer,
            size,
            usable,
            pages,
            encoding,
            cache: [CacheEntry::default(); 16],
            cache_pages: if buffers <= 2 {
                buffers
            } else {
                (buffers - 1).min(16)
            },
            overflow_scratch: buffers > 2,
            access: 0,
        })
    }

    pub fn page_size(&self) -> usize {
        self.size
    }

    pub fn page_count(&self) -> u32 {
        self.pages
    }

    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }

    pub fn cache_pages(&self) -> usize {
        self.cache_pages
    }

    pub fn into_source(self) -> S {
        self.source
    }

    fn valid_page(&self, page: u32) -> bool {
        page != 0 && page <= self.pages && page_offset(self.size, page) != LOCK_OFFSET
    }

    fn page_index(&mut self, page: u32) -> Result<usize> {
        if !self.valid_page(page) {
            return Err(Error::Corrupt);
        }
        let entries = &mut self.cache[..self.cache_pages];
        let index = if let Some(hit) = entries.iter().position(|entry| entry.page == page) {
            hit
        } else {
            let (index, oldest) = entries
                .iter_mut()
                .enumerate()
                .min_by_key(|(_, entry)| entry.access)
                .expect("cache has at least one page");
            *oldest = CacheEntry::default();
            let buffer = cache_buffer(&mut self.buffer, self.size, index)?;
            self.source
                .read_exact_at(page_offset(self.size, page), buffer)?;
            oldest.page = page;
            index
        };
        self.access = self.access.wrapping_add(1);
        if self.access == 0 {
            for entry in entries.iter_mut() {
                entry.access = 0;
            }
        }
        entries[index].access = self.access;
        Ok(index)
    }

    fn page(&mut self, page: u32) -> Result<&[u8]> {
        let index = self.page_index(page)?;
        Ok(&cache_buffer(&mut self.buffer, self.size, index)?[..self.usable])
    }

    fn overflow_page(&mut self, page: u32) -> Result<&[u8]> {
        if !self.overflow_scratch {
            return self.page(page);
        }
        if !self.valid_page(page) {
            return Err(Error::Corrupt);
        }
        let buffer = cache_buffer(&mut self.buffer, self.size, self.cache_pages)?;
        self.source
            .read_exact_at(page_offset(self.size, page), buffer)?;
        Ok(&buffer[..self.usable])
    }

    fn table_page(&mut self, page: u32) -> Result<TablePage<'_>> {
        TablePage::parse(self.page(page)?, page)
    }

    fn validate_table_page(&mut self, page: u32, allowed: KeyRange) -> Result<TablePage<'_>> {
        let index = self.page_index(page)?;
        let bytes = cache_buffer(&mut self.buffer, self.size, index)?;
        let tree = TablePage::parse(&bytes[..self.usable], page)?;
        if tree.count != 0 {
            let entry = &mut self.cache[index];
            let keys = match entry.validated_keys {
                Some(keys) => keys,
                None => {
                    let keys = tree.validate_order()?;
                    entry.validated_keys = Some(keys);
                    keys
                }
            };
            if !allowed.includes(keys.lower) || !allowed.includes(keys.upper) {
                return Err(Error::Corrupt);
            }
        }
        Ok(tree)
    }

    fn payload<'a>(
        &mut self,
        page: u32,
        cell: LeafCell,
        scratch: &'a mut [u8],
    ) -> Result<Record<'a>> {
        let record = scratch
            .get_mut(..cell.len)
            .ok_or(Error::BufferTooSmall { required: cell.len })?;
        let (local, mut overflow) = record.split_at_mut(cell.local);
        local.copy_from_slice(&self.page(page)?[cell.offset..cell.offset + cell.local]);
        let mut next = cell.overflow.unwrap_or(0);
        while !overflow.is_empty() {
            if next == 1 || next == page {
                return Err(Error::Corrupt);
            }
            let bytes = self.overflow_page(next)?;
            next = be32(bytes, 0)?;
            let count = overflow.len().min(bytes.len() - 4);
            overflow[..count].copy_from_slice(&bytes[4..4 + count]);
            overflow = &mut overflow[count..];
        }
        if next != 0 {
            return Err(Error::Corrupt);
        }
        Record::read(record, self.encoding)
    }

    fn walk<T>(
        &mut self,
        page: u32,
        depth: u8,
        allowed: KeyRange,
        scan: &mut Scan<'_, impl FnMut(i64, Option<Record<'_>>) -> Result<ControlFlow<T>>>,
    ) -> Result<ControlFlow<T>> {
        if depth >= 32 || scan.remaining == 0 {
            return Err(Error::Corrupt);
        }
        scan.remaining -= 1;
        let tree = self.validate_table_page(page, allowed)?;
        let interior = tree.right_child.is_some();
        if tree.count == 0 && (depth != 0 || (interior && page != 1)) {
            return Err(Error::Corrupt);
        }
        let first = tree.lower_bound(scan.keys.lower, false)?;
        let end = if interior {
            tree.lower_bound(scan.keys.upper, false)? + 1
        } else {
            if scan
                .leaf_depth
                .replace(depth)
                .is_some_and(|known| known != depth)
            {
                return Err(Error::Corrupt);
            }
            tree.lower_bound(scan.keys.upper, true)?
        };
        for position in first..end {
            let index = if scan.descending {
                end - 1 - (position - first)
            } else {
                position
            };
            let result = if interior {
                let (child, allowed) = self.table_page(page)?.child(index, allowed)?;
                if child == page || child == 1 {
                    return Err(Error::Corrupt);
                }
                if allowed.overlaps(scan.keys) {
                    self.walk(child, depth + 1, allowed, scan)?
                } else {
                    ControlFlow::Continue(())
                }
            } else {
                let cell = self.table_page(page)?.leaf_cell(index)?;
                let key = cell.key;
                let record = match scan.record.as_deref_mut() {
                    Some(buffer) => Some(self.payload(page, cell, buffer)?),
                    None => None,
                };
                (scan.visit)(key, record)?
            };
            if result.is_break() {
                return Ok(result);
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Visit rowid records in key order. The record buffer is reused after each call.
    pub fn scan<T>(
        &mut self,
        root_page: u32,
        keys: RangeInclusive<i64>,
        descending: bool,
        record_buffer: &mut [u8],
        mut visit: impl FnMut(i64, Record<'_>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        self.scan_impl(
            root_page,
            keys,
            descending,
            Some(record_buffer),
            |key, record| visit(key, record.expect("record buffer supplied")),
        )
    }

    /// Visit keys without loading their payloads or overflow pages.
    pub fn scan_rowids<T>(
        &mut self,
        root_page: u32,
        keys: RangeInclusive<i64>,
        descending: bool,
        mut visit: impl FnMut(i64) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        self.scan_impl(root_page, keys, descending, None, |key, _| visit(key))
    }

    pub(crate) fn scan_impl<T>(
        &mut self,
        root_page: u32,
        keys: RangeInclusive<i64>,
        descending: bool,
        record: Option<&mut [u8]>,
        visit: impl FnMut(i64, Option<Record<'_>>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        if !self.valid_page(root_page) {
            return Err(Error::Corrupt);
        }
        if keys.is_empty() {
            return Ok(ControlFlow::Continue(()));
        }
        let mut scan = Scan {
            keys: KeyRange {
                lower: *keys.start(),
                upper: *keys.end(),
            },
            descending,
            record,
            visit,
            remaining: self.pages,
            leaf_depth: None,
        };
        self.walk(
            root_page,
            0,
            KeyRange {
                lower: i64::MIN,
                upper: i64::MAX,
            },
            &mut scan,
        )
    }

    pub fn get<'a>(
        &mut self,
        root_page: u32,
        key: i64,
        record_buffer: &'a mut [u8],
    ) -> Result<Option<Record<'a>>> {
        let result = self.scan(root_page, key..=key, false, record_buffer, |_, record| {
            Ok(ControlFlow::Break(record.encoded_len()))
        })?;
        match result {
            ControlFlow::Break(length) => {
                Record::read(&record_buffer[..length], self.encoding).map(Some)
            }
            ControlFlow::Continue(()) => Ok(None),
        }
    }

    pub fn find_table(
        &mut self,
        name: &str,
        record_buffer: &mut [u8],
    ) -> Result<Option<SqliteTable>> {
        let result = self.scan(1, i64::MIN..=i64::MAX, false, record_buffer, |_, record| {
            let mut values = record.values();
            let [kind, table, owner, root, definition] = [
                values.next().ok_or(Error::Corrupt)??,
                values.next().ok_or(Error::Corrupt)??,
                values.next().ok_or(Error::Corrupt)??,
                values.next().ok_or(Error::Corrupt)??,
                values.next().ok_or(Error::Corrupt)??,
            ];
            if values.next().is_some() {
                return Err(Error::Corrupt);
            }
            let (SqliteValue::Text(kind, kind_encoding), SqliteValue::Text(table, table_encoding)) =
                (kind, table)
            else {
                return Err(Error::Corrupt);
            };
            if !text(kind, kind_encoding)?.eq_ignore_ascii_case("table")
                || !text(table, table_encoding)?.eq_ignore_ascii_case(name)
            {
                return Ok(ControlFlow::Continue(()));
            }
            let (
                SqliteValue::Integer(root),
                SqliteValue::Text(sql, encoding),
                SqliteValue::Text(owner, owner_encoding),
            ) = (root, definition, owner)
            else {
                return Err(Error::Corrupt);
            };
            if !text(owner, owner_encoding)?.eq_ignore_ascii_case(name) {
                return Err(Error::Corrupt);
            }
            let root_page = u32::try_from(root).map_err(|_| Error::Corrupt)?;
            if root_page == 0 {
                return Err(Error::Unsupported);
            }
            Ok(ControlFlow::Break(SqliteTable {
                root_page,
                create_sql: text(sql, encoding)?,
            }))
        })?;
        match result {
            ControlFlow::Break(table)
                if self.valid_page(table.root_page) && table.root_page != 1 =>
            {
                Ok(Some(table))
            }
            ControlFlow::Break(_) => Err(Error::Corrupt),
            ControlFlow::Continue(()) => Ok(None),
        }
    }
}
