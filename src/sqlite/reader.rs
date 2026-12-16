use alloc::string::String;
use core::ops::{ControlFlow, Range, RangeInclusive};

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

impl<S: ReadAt + ?Sized> ReadAt for &mut S {
    fn byte_len(&self) -> core::result::Result<u64, StorageError> {
        (**self).byte_len()
    }

    fn read_exact_at(
        &mut self,
        offset: u64,
        buffer: &mut [u8],
    ) -> core::result::Result<(), StorageError> {
        (**self).read_exact_at(offset, buffer)
    }
}

impl ReadAt for alloc::vec::Vec<u8> {
    fn byte_len(&self) -> core::result::Result<u64, StorageError> {
        self.as_slice().byte_len()
    }

    fn read_exact_at(
        &mut self,
        offset: u64,
        buffer: &mut [u8],
    ) -> core::result::Result<(), StorageError> {
        self.as_slice().read_exact_at(offset, buffer)
    }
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

/// Reads table and index B-trees with caller-supplied page and record buffers.
/// Opening and raw row operations require no heap allocations. Small buffers
/// use up to 16 LRU slots. Larger buffers also hold their own page tags and
/// validated key bounds, allowing a whole snapshot to stay in caller memory.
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

// Direct-mapped slots use a page number, a validation flag and two i64 bounds.
// Keeping tags after the last page also works for unaligned byte buffers.
const TAG_BYTES: usize = 4 + 1 + 2 * 8;

fn cache_tag(buffer: &mut [u8], slots: usize, size: usize, index: usize) -> Result<&mut [u8]> {
    let at = (slots + 1) * size + index * TAG_BYTES;
    buffer
        .get_mut(at..at + TAG_BYTES)
        .ok_or(Error::BufferTooSmall {
            required: at + TAG_BYTES,
        })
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

struct IndexCursor {
    // Even an interior page has at most 2 * u16::MAX + 1 traversal steps.
    stack: [(u32, u32); 32],
    depth: usize,
}

impl IndexCursor {
    fn new(root: u32) -> Self {
        Self {
            stack: [(root, 0); 32],
            depth: 0,
        }
    }
}

struct IndexPage {
    interior: bool,
    count: usize,
    content: usize,
}

impl IndexPage {
    fn parse(bytes: &[u8], root: bool) -> Result<Self> {
        let interior = match bytes[0] {
            2 => true,
            10 => false,
            _ => return Err(Error::Corrupt),
        };
        let count = usize::from(be16(bytes, 3)?);
        let content = match be16(bytes, 5)? {
            0 => 65536,
            n => usize::from(n),
        };
        let pointers = if interior { 12 } else { 8 };
        if pointers + 2 * count > content
            || content > bytes.len()
            || bytes[7] > 60
            || count == 0 && (!root || interior)
        {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            interior,
            count,
            content,
        })
    }

    fn offset(&self, bytes: &[u8], slot: usize) -> Result<usize> {
        let pointers = if self.interior { 12 } else { 8 };
        let offset = usize::from(be16(bytes, pointers + 2 * slot)?);
        if slot >= self.count || !(self.content..bytes.len()).contains(&offset) {
            return Err(Error::Corrupt);
        }
        Ok(offset)
    }

    fn child(&self, bytes: &[u8], slot: usize) -> Result<u32> {
        let offset = if slot == self.count {
            8
        } else {
            self.offset(bytes, slot)?
        };
        let child = be32(bytes, offset)?;
        if !self.interior || child <= 1 {
            return Err(Error::Corrupt);
        }
        Ok(child)
    }

    fn cell(&self, bytes: &[u8], slot: usize) -> Result<LeafCell> {
        let at = self.offset(bytes, slot)? + usize::from(self.interior) * 4;
        let (len, width) = take_varint(bytes.get(at..).ok_or(Error::Corrupt)?)?;
        let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
        if !(1..=MAX_PAYLOAD).contains(&len) {
            return Err(Error::Corrupt);
        }
        let offset = at + width;
        let local = super::payload_bytes(bytes.len(), len, (bytes.len() - 12) * 64 / 255 - 23);
        let end = offset
            .checked_add(local)
            .filter(|&n| n <= bytes.len())
            .ok_or(Error::Corrupt)?;
        let overflow = if len > local {
            Some(be32(bytes, end)?)
        } else {
            None
        };
        Ok(LeafCell {
            key: 0,
            len,
            offset,
            local,
            overflow,
        })
    }
}

pub(crate) struct LeafCell {
    pub(crate) key: i64,
    len: usize,
    offset: usize,
    local: usize,
    overflow: Option<u32>,
}

impl LeafCell {
    fn record_buffer<'a>(&self, scratch: &'a mut [u8]) -> Result<&'a mut [u8]> {
        scratch
            .get_mut(..self.len)
            .ok_or(Error::BufferTooSmall { required: self.len })
    }

    fn local_payload<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        &bytes[self.offset..self.offset + self.local]
    }
}

pub(super) struct RowPayload {
    page: u32,
    cell: LeafCell,
}

impl RowPayload {
    pub(super) fn len(&self) -> usize {
        self.cell.len
    }

    pub(super) fn parts(&self) -> PayloadParts<'_> {
        PayloadParts {
            row: self,
            next: self.cell.overflow.unwrap_or(0),
            offset: 0,
        }
    }
}

pub(super) struct PayloadParts<'a> {
    row: &'a RowPayload,
    next: u32,
    offset: usize,
}

pub(super) struct PayloadPart {
    pub(super) page: u32,
    pub(super) offset: usize,
    pub(super) start: usize,
    pub(super) len: usize,
}

impl PayloadParts<'_> {
    pub(super) fn next(
        &mut self,
        reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
    ) -> Result<Option<PayloadPart>> {
        if self.offset == self.row.cell.len {
            return Ok(None);
        }
        let offset = self.offset;
        let (page, start, len) = if offset == 0 {
            (self.row.page, self.row.cell.offset, self.row.cell.local)
        } else {
            let page = self.next;
            let (bytes, next) =
                reader.overflow_payload(page, self.row.page, self.row.cell.len - offset)?;
            self.next = next;
            (page, 4, bytes.len())
        };
        self.offset += len;
        Ok(Some(PayloadPart {
            page,
            offset,
            start,
            len,
        }))
    }
}

impl<S: ReadAt, B: AsMut<[u8]>> SqliteReader<&mut super::pager::Pager<S>, B> {
    pub(super) fn patch_payload(
        &mut self,
        row: &RowPayload,
        range: core::ops::Range<usize>,
        source: &mut impl ReadAt,
    ) -> Result<()> {
        if range.end > row.len() || range.start > range.end {
            return Err(Error::InvalidValue);
        }
        let mut parts = row.parts();
        let mut scratch = alloc::vec![0; self.size];
        let mut copied = 0;
        while copied < range.len() {
            let part = parts.next(self)?.ok_or(Error::Corrupt)?;
            let first = part.offset.max(range.start);
            let end = (part.offset + part.len).min(range.end);
            if first >= end {
                continue;
            }
            let start = part.start + first - part.offset;
            let bytes = &mut scratch[..end - first];
            source.read_exact_at(copied as u64, bytes)?;
            let page = self.page(part.page)?;
            let target = start..start + bytes.len();
            if &page[target.clone()] != bytes {
                let mut updated = self.page_for_write(part.page)?.to_vec();
                updated[target].copy_from_slice(bytes);
                self.source.save(part.page, updated)?;
            }
            copied += bytes.len();
        }
        Ok(())
    }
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

struct CellSlots {
    range: Range<usize>,
    descending: bool,
}

impl Iterator for CellSlots {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        if self.descending {
            self.range.next_back()
        } else {
            self.range.next()
        }
    }
}

struct Scan<F> {
    keys: KeyRange,
    descending: bool,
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
    pub fn open(source: S, page_buffer: B) -> Result<Self> {
        Self::open_image(source, page_buffer, [1, 1])
    }

    pub(crate) fn open_wal_main(source: S, page_buffer: B) -> Result<Self> {
        Self::open_image(source, page_buffer, [2, 2])
    }

    fn open_image(mut source: S, mut page_buffer: B, journal_versions: [u8; 2]) -> Result<Self> {
        let length = source.byte_len()?;
        if length < 512 {
            return Err(Error::Corrupt);
        }
        let mut header = [0; DATABASE_HEADER];
        source.read_exact_at(0, &mut header)?;
        if &header[..16] != MAGIC || header[21..24] != [64, 32, 32] {
            return Err(Error::Corrupt);
        }
        if header[18..20] != journal_versions {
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
        let mut cache_pages = if buffers <= 2 {
            buffers
        } else {
            (buffers - 1).min(16)
        };
        let bytes = page_buffer.as_mut();
        let slots = ((bytes.len() - size) / (size + TAG_BYTES)).min(pages as usize);
        if slots > 16 {
            cache_pages = slots;
            let start = (slots + 1) * size;
            bytes[start..start + slots * TAG_BYTES].fill(0);
        }
        Ok(Self {
            source,
            buffer: page_buffer,
            size,
            usable,
            pages,
            encoding,
            cache: [CacheEntry::default(); 16],
            cache_pages,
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

    pub(super) fn into_parts(self) -> (S, B) {
        (self.source, self.buffer)
    }

    fn valid_page(&self, page: u32) -> bool {
        page != 0 && page <= self.pages && page_offset(self.size, page) != LOCK_OFFSET
    }

    fn page_index(&mut self, page: u32) -> Result<usize> {
        if !self.valid_page(page) {
            return Err(Error::Corrupt);
        }
        if self.cache_pages > self.cache.len() {
            let slot = (page as usize - 1) % self.cache_pages;
            let bytes = self.buffer.as_mut();
            let tag = cache_tag(bytes, self.cache_pages, self.size, slot)?;
            if tag[..4] != page.to_ne_bytes() {
                tag[..5].fill(0);
                let offset = slot * self.size;
                self.source.read_exact_at(
                    page_offset(self.size, page),
                    &mut bytes[offset..offset + self.size],
                )?;
                cache_tag(bytes, self.cache_pages, self.size, slot)?[..4]
                    .copy_from_slice(&page.to_ne_bytes());
            }
            return Ok(slot);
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

    pub(super) fn page(&mut self, page: u32) -> Result<&[u8]> {
        let index = self.page_index(page)?;
        Ok(&cache_buffer(&mut self.buffer, self.size, index)?[..self.usable])
    }

    pub(super) fn page_for_write(&mut self, page: u32) -> Result<&mut [u8]> {
        if page == 1 {
            return Err(Error::Corrupt);
        }
        let index = self.page_index(page)?;
        if self.cache_pages > self.cache.len() {
            cache_tag(self.buffer.as_mut(), self.cache_pages, self.size, index)?[..5].fill(0);
        } else {
            self.cache[index] = CacheEntry::default();
        }
        cache_buffer(&mut self.buffer, self.size, index)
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
        let offset = index * self.size;
        let (prefix, tail) = self
            .buffer
            .as_mut()
            .split_at_mut_checked(offset + self.size)
            .ok_or(Error::BufferTooSmall {
                required: offset + self.size,
            })?;
        let tree = TablePage::parse(&prefix[offset..offset + self.usable], page)?;
        if tree.count != 0 {
            let keys = if self.cache_pages > self.cache.len() {
                let tag = cache_tag(tail, self.cache_pages - index - 1, self.size, index)?;
                if tag[4] == 0 {
                    let keys = tree.validate_order()?;
                    tag[5..13].copy_from_slice(&keys.lower.to_ne_bytes());
                    tag[13..].copy_from_slice(&keys.upper.to_ne_bytes());
                    tag[4] = 1;
                    keys
                } else {
                    KeyRange {
                        lower: i64::from_ne_bytes(tag[5..13].try_into().unwrap()),
                        upper: i64::from_ne_bytes(tag[13..].try_into().unwrap()),
                    }
                }
            } else {
                let entry = &mut self.cache[index];
                match entry.validated_keys {
                    Some(keys) => keys,
                    None => {
                        let keys = tree.validate_order()?;
                        entry.validated_keys = Some(keys);
                        keys
                    }
                }
            };
            if !allowed.includes(keys.lower) || !allowed.includes(keys.upper) {
                return Err(Error::Corrupt);
            }
        }
        Ok(tree)
    }

    fn overflow_payload(&mut self, page: u32, leaf: u32, remaining: usize) -> Result<(&[u8], u32)> {
        if page == 1 || page == leaf {
            return Err(Error::Corrupt);
        }
        let bytes = self.overflow_page(page)?;
        let next = be32(bytes, 0)?;
        let count = remaining.min(bytes.len() - 4);
        if (next == 0) != (count == remaining) {
            return Err(Error::Corrupt);
        }
        Ok((&bytes[4..4 + count], next))
    }

    pub(crate) fn payload<'a>(
        &mut self,
        page: u32,
        cell: LeafCell,
        scratch: &'a mut [u8],
    ) -> Result<Record<'a>> {
        let record = cell.record_buffer(scratch)?;
        let (local, mut overflow) = record.split_at_mut(cell.local);
        local.copy_from_slice(cell.local_payload(self.page(page)?));
        let mut next = cell.overflow.unwrap_or(0);
        while !overflow.is_empty() {
            let (bytes, following) = self.overflow_payload(next, page, overflow.len())?;
            next = following;
            overflow[..bytes.len()].copy_from_slice(bytes);
            overflow = &mut overflow[bytes.len()..];
        }
        Record::read(record, self.encoding)
    }

    fn walk<T>(
        &mut self,
        page: u32,
        depth: u8,
        allowed: KeyRange,
        scan: &mut Scan<impl FnMut(&mut Self, u32, CellSlots) -> Result<ControlFlow<T>>>,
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
        let point = scan.keys.lower == scan.keys.upper;
        let end = if interior {
            if point {
                first + 1
            } else {
                tree.lower_bound(scan.keys.upper, false)? + 1
            }
        } else {
            if scan
                .leaf_depth
                .replace(depth)
                .is_some_and(|known| known != depth)
            {
                return Err(Error::Corrupt);
            }
            if point {
                first + usize::from(first < tree.count && tree.key(first)? == scan.keys.lower)
            } else {
                tree.lower_bound(scan.keys.upper, true)?
            }
        };
        let slots = CellSlots {
            range: first..end,
            descending: scan.descending,
        };
        if !interior {
            return (scan.visit)(self, page, slots);
        }
        for index in slots {
            let (child, allowed) = self.table_page(page)?.child(index, allowed)?;
            if child == page || child == 1 {
                return Err(Error::Corrupt);
            }
            if allowed.overlaps(scan.keys) {
                let result = self.walk(child, depth + 1, allowed, scan)?;
                if result.is_break() {
                    return Ok(result);
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Seek a unique key prefix. Unlike a table separator, a matching interior
    /// index cell is the record itself. The comparator follows physical order.
    pub(crate) fn seek_index<T>(
        &mut self,
        root: u32,
        scratch: &mut [u8],
        compare: impl FnMut(Record<'_>) -> Result<core::cmp::Ordering>,
        found: impl FnOnce(Record<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        self.position_index(&mut IndexCursor::new(root), scratch, compare, found)
    }

    fn position_index<T>(
        &mut self,
        cursor: &mut IndexCursor,
        scratch: &mut [u8],
        mut compare: impl FnMut(Record<'_>) -> Result<core::cmp::Ordering>,
        found: impl FnOnce(Record<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut page = cursor.stack[0].0;
        for depth in 0..cursor.stack.len() {
            if page <= 1 || cursor.stack[..depth].iter().any(|&(p, _)| p == page) {
                return Err(Error::Corrupt);
            }
            let tree = IndexPage::parse(self.page(page)?, depth == 0)?;
            let (mut low, mut high) = (0, tree.count);
            while low < high {
                let slot = low + (high - low) / 2;
                let cell = tree.cell(self.page(page)?, slot)?;
                let record = self.payload(page, cell, scratch)?;
                match compare(record)? {
                    core::cmp::Ordering::Equal => {
                        // Interior steps alternate child, record, child. Resume
                        // with the right child even when the key was promoted.
                        let next = if tree.interior {
                            2 * slot + 2
                        } else {
                            slot + 1
                        };
                        cursor.stack[depth] = (page, next as u32);
                        cursor.depth = depth;
                        return found(record).map(Some);
                    }
                    core::cmp::Ordering::Less => low = slot + 1,
                    core::cmp::Ordering::Greater => high = slot,
                }
            }
            if !tree.interior {
                // After a deletion the insertion point is the first greater key.
                cursor.stack[depth] = (page, low as u32);
                cursor.depth = depth;
                return Ok(None);
            }
            cursor.stack[depth] = (page, (2 * low + 1) as u32);
            page = tree.child(self.page(page)?, low)?;
        }
        Err(Error::Corrupt)
    }

    // Re-seek after changes to the tree. A rewritten key must still exist,
    // while a deleted key must be absent even if its old page was recycled.
    pub(crate) fn scan_index_after<T>(
        &mut self,
        root: u32,
        scratch: &mut [u8],
        expect_present: bool,
        compare: impl FnMut(Record<'_>) -> Result<core::cmp::Ordering>,
        visit: impl FnMut(Record<'_>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        let mut cursor = IndexCursor::new(root);
        let found = self.position_index(&mut cursor, scratch, compare, |_| Ok(()))?;
        if found.is_some() != expect_present {
            return Err(Error::Corrupt);
        }
        self.walk_index(cursor, false, scratch, visit)
    }

    /// Visit a SQLite index or WITHOUT ROWID table in physical key order.
    /// Both interior and leaf cells contain records. Column order follows the
    /// stored key, which can differ from the declared table order.
    pub fn scan_index<T>(
        &mut self,
        root: u32,
        descending: bool,
        scratch: &mut [u8],
        visit: impl FnMut(Record<'_>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        self.walk_index(IndexCursor::new(root), descending, scratch, visit)
    }

    fn walk_index<T>(
        &mut self,
        cursor: IndexCursor,
        descending: bool,
        scratch: &mut [u8],
        mut visit: impl FnMut(Record<'_>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        let IndexCursor {
            mut stack,
            mut depth,
        } = cursor;
        let visited = depth as u32 + u32::from(stack[depth].1 != 0);
        let mut remaining = self.pages.checked_sub(visited).ok_or(Error::Corrupt)?;
        let mut leaf_depth = None;
        loop {
            let (page, step) = stack[depth];
            let step = step as usize;
            if page <= 1 || step == 0 && remaining == 0 {
                return Err(Error::Corrupt);
            }
            if step == 0 {
                remaining -= 1;
            }
            let bytes = self.page(page)?;
            let tree = IndexPage::parse(bytes, depth == 0)?;
            if !tree.interior && leaf_depth.replace(depth).is_some_and(|d| d != depth) {
                return Err(Error::Corrupt);
            }
            let steps = if tree.interior {
                tree.count * 2 + 1
            } else {
                tree.count
            };
            if step == steps {
                if depth == 0 {
                    return Ok(ControlFlow::Continue(()));
                }
                depth -= 1;
                continue;
            }
            stack[depth].1 += 1;
            let pos = if descending { steps - 1 - step } else { step };
            let slot = if tree.interior { pos / 2 } else { pos };
            if tree.interior && pos % 2 == 0 {
                let child = tree.child(bytes, slot)?;
                if depth + 1 == stack.len() || stack[..=depth].iter().any(|&(p, _)| p == child) {
                    return Err(Error::Corrupt);
                }
                depth += 1;
                stack[depth] = (child, 0);
                continue;
            }
            let cell = tree.cell(bytes, slot)?;
            let status = visit(self.payload(page, cell, scratch)?)?;
            if status.is_break() {
                return Ok(status);
            }
        }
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
        mut record: Option<&mut [u8]>,
        mut visit: impl FnMut(i64, Option<Record<'_>>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        self.scan_leaves(root_page, keys, descending, |reader, page, mut slots| {
            let encoding = reader.encoding;
            while !slots.range.is_empty() {
                let tree = reader.table_page(page)?;
                let overflow = loop {
                    let Some(index) = slots.next() else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    let cell = tree.leaf_cell(index)?;
                    let payload = match record.as_deref_mut() {
                        Some(_) if cell.overflow.is_some() => break cell,
                        Some(buffer) => {
                            let bytes = cell.record_buffer(buffer)?;
                            bytes.copy_from_slice(cell.local_payload(tree.bytes));
                            Some(Record::read(bytes, encoding)?)
                        }
                        None => None,
                    };
                    let result = visit(cell.key, payload)?;
                    if result.is_break() {
                        return Ok(result);
                    }
                };
                // Overflow reads can evict the leaf from a small page buffer.
                let key = overflow.key;
                let buffer = record.as_deref_mut().expect("record buffer supplied");
                let result = visit(key, Some(reader.payload(page, overflow, buffer)?))?;
                if result.is_break() {
                    return Ok(result);
                }
            }
            Ok(ControlFlow::Continue(()))
        })
    }

    pub(crate) fn scan_cells<T>(
        &mut self,
        root_page: u32,
        keys: RangeInclusive<i64>,
        descending: bool,
        mut visit: impl FnMut(&mut Self, u32, LeafCell) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        self.scan_leaves(root_page, keys, descending, |reader, page, slots| {
            for index in slots {
                let cell = reader.table_page(page)?.leaf_cell(index)?;
                let result = visit(reader, page, cell)?;
                if result.is_break() {
                    return Ok(result);
                }
            }
            Ok(ControlFlow::Continue(()))
        })
    }

    fn scan_leaves<T>(
        &mut self,
        root_page: u32,
        keys: RangeInclusive<i64>,
        descending: bool,
        visit: impl FnMut(&mut Self, u32, CellSlots) -> Result<ControlFlow<T>>,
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

    pub(super) fn locate_row(&mut self, root: u32, key: i64) -> Result<Option<RowPayload>> {
        match self.scan_cells(root, key..=key, false, |_, page, cell| {
            Ok(ControlFlow::Break(RowPayload { page, cell }))
        })? {
            ControlFlow::Break(row) => Ok(Some(row)),
            ControlFlow::Continue(()) => Ok(None),
        }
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
