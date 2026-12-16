#[path = "vacuum.rs"]
mod vacuum;

use alloc::{collections::BTreeMap, vec, vec::Vec};
pub(super) use vacuum::Pointer;

use super::wal::{
    MainHeader, WalScan, header_page_count, read_main_header, scan_wal, valid_frame_page,
};
use super::wal_write::validate_page_one;
use super::{
    ReadAt, SqliteReader, WalFrame, WalSnapshot, WalTransaction, WriteImage, be32, page_offset,
};
use crate::sql::page_write::{Catalog, execute};
use crate::{Error, Result, Statement, StorageError, Value};

/// A page-backed SQL transaction over a SQLite WAL-mode file pair.
///
/// Direct `begin` calls have the same storage, exclusion and sidecar requirements
/// as [`WalTransaction`]. Use [`super::write_with_index`] with a locked host
/// index or the OS adapters' `write_online` for a live SQLite WAL.
/// The committed prefix is validated once. Changes are private until `commit`,
/// which appends at most one frame per dirty page. Drop to abort without I/O.
#[must_use = "dropping the batch discards its changes"]
pub struct SqliteWriteBatch<'a, M, W> {
    pager: Pager<WalSnapshot<'a, &'a mut M, &'a mut W>>,
    main: MainHeader,
    scan: WalScan,
    salt: [u32; 2],
    catalog: Option<Catalog>,
    poisoned: bool,
}

impl<'a, M: ReadAt, W: ReadAt + WriteImage> SqliteWriteBatch<'a, M, W> {
    /// Open a UTF-8, schema format 4 database without reserved bytes, or an
    /// empty WAL-mode image with a single uninitialized schema page.
    /// FULL auto-vacuum compacts at commit. INCREMENTAL keeps a reusable freelist.
    /// Provide one slot per committed frame, a fresh salt for
    /// a new WAL, and a nonzero cap on the number of resident dirty pages.
    /// Up to four additional pages from the immutable snapshot are cached
    /// across statements, capped at the same number as the dirty-page limit.
    pub fn begin(
        main: &'a mut M,
        wal: &'a mut W,
        frame_index: &'a mut [WalFrame],
        initial_salt: [u32; 2],
        max_dirty_pages: usize,
    ) -> Result<Self> {
        if max_dirty_pages == 0 {
            return Err(Error::InvalidConfig);
        }
        let header = read_main_header(main)?;
        let size = header.page_size;
        validate_page_one(&header.bytes, size, 0)?;
        let scan = scan_wal(wal, size, &mut vec![0; size], frame_index)?;
        Self::begin_scanned(
            main,
            wal,
            frame_index,
            initial_salt,
            max_dirty_pages,
            header,
            scan,
        )
    }

    pub(super) fn begin_scanned(
        main: &'a mut M,
        wal: &'a mut W,
        frame_index: &'a mut [WalFrame],
        initial_salt: [u32; 2],
        max_dirty_pages: usize,
        header: MainHeader,
        scan: WalScan,
    ) -> Result<Self> {
        let size = header.page_size;
        let mut base = WalSnapshot::from_scan(main, wal, &header, &scan, frame_index)?;
        let pages = base.page_count();
        let mut bytes = header.bytes;
        base.read_exact_at(0, &mut bytes)?;
        validate_page_one(&bytes, size, 0)?;
        if header_page_count(&bytes)?.is_some_and(|count| count != pages) {
            return Err(Error::Corrupt);
        }
        match (be32(&bytes, 44)?, be32(&bytes, 56)?) {
            (4, 1) => {}
            (0, 0 | 1) if pages == 1 && bytes[32..40] == [0; 8] => {
                let mut root = [0; 8];
                base.read_exact_at(super::DATABASE_HEADER as u64, &mut root)?;
                if root[..5] != [13, 0, 0, 0, 0]
                    || root[5..7] != (size as u16).to_be_bytes()
                    || root[7] != 0
                {
                    return Err(Error::Corrupt);
                }
            }
            _ => return Err(Error::Unsupported),
        }
        let mut pager = Pager {
            base,
            header: bytes,
            size,
            pages,
            largest_root: be32(&bytes, 52)?,
            clean: Vec::new(),
            dirty: BTreeMap::new(),
            max_dirty_pages,
        };
        pager.validate_vacuum()?;
        Ok(Self {
            pager,
            main: header,
            scan,
            salt: initial_salt,
            catalog: None,
            poisoned: false,
        })
    }

    /// Execute one schema change against the current page image. An error aborts
    /// the entire batch. Auto-vacuum may relocate other roots in the same batch.
    pub fn execute_ddl(&mut self, sql: &str, record: &mut [u8]) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.poisoned = true;
        if self.catalog.is_none() {
            self.catalog = Some(Catalog::read(&mut self.pager, record)?);
        }
        let catalog = self.catalog.as_ref().ok_or(Error::Corrupt)?;
        catalog.execute_ddl(&mut self.pager, sql, record)?;
        self.catalog = Some(Catalog::read(&mut self.pager, record)?);
        self.poisoned = false;
        Ok(())
    }

    /// Execute INSERT, UPDATE or DELETE. Scratch must fit each catalog record,
    /// affected table record and index key. An error aborts the entire batch.
    pub fn execute(
        &mut self,
        statement: &Statement,
        parameters: &[Value],
        record: &mut [u8],
    ) -> Result<u64> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.poisoned = true;
        if self.catalog.is_none() {
            self.catalog = Some(Catalog::read(&mut self.pager, record)?);
        }
        let changed = execute(
            &mut self.pager,
            self.catalog.as_mut().ok_or(Error::Corrupt)?,
            statement,
            parameters,
            record,
        )?;
        self.poisoned = false;
        Ok(changed)
    }

    /// Stream a byte range into an existing BLOB without materializing the record.
    /// Only pages containing changed bytes consume dirty slots. Use SQL for tables
    /// with triggers, length changes, or columns involved in an index, foreign key
    /// or CHECK. The source must be stable and independent of the pair.
    /// An out-of-range write or any other error aborts the batch.
    pub fn patch_blob(
        &mut self,
        target: super::BlobTarget<'_>,
        offset: usize,
        source: &mut impl ReadAt,
        schema_buffer: &mut [u8],
    ) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.poisoned = true;
        if self.catalog.is_none() {
            self.catalog = Some(Catalog::read(&mut self.pager, schema_buffer)?);
        }
        let column = self
            .catalog
            .as_ref()
            .ok_or(Error::Corrupt)?
            .blob_column(target)?;
        let size = self.pager.size;
        let mut reader = SqliteReader::open_wal_main(&mut self.pager, vec![0; size])?;
        let row = reader
            .locate_row(column.root, target.rowid)?
            .ok_or(Error::InvalidValue)?;
        let blob = super::blob_write::validate_payload(&mut reader, &row, &column)?;
        let len = usize::try_from(source.byte_len()?).map_err(|_| Error::Limit)?;
        if offset.checked_add(len).is_none_or(|end| end > blob.len()) {
            return Err(Error::InvalidValue);
        }
        let start = blob.start + offset;
        reader.patch_payload(&row, start..start + len, source)?;
        self.poisoned = false;
        Ok(())
    }

    /// Reclaim up to `steps` freelist pages in an INCREMENTAL auto-vacuum
    /// database. Zero reclaims all free pages. Returns the number reclaimed,
    /// excluding discarded pointer-map pages. Other modes return zero.
    /// Like SQL writes, changes are private until commit and errors abort the batch.
    pub fn incremental_vacuum(&mut self, steps: u32) -> Result<u32> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.poisoned = true;
        let reclaimed = self.pager.vacuum_steps(steps)?;
        self.poisoned = false;
        Ok(reclaimed)
    }

    /// Read the transaction's current state, including earlier statements.
    pub fn reader<B: AsMut<[u8]>>(
        &mut self,
        buffer: B,
    ) -> Result<SqliteReader<impl ReadAt + '_, B>> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        SqliteReader::open_wal_main(&mut self.pager, buffer)
    }

    /// Number of distinct pages currently staged for publication.
    pub fn dirty_pages(&self) -> usize {
        self.pager.dirty.len()
    }

    /// Publish one SQLite WAL transaction. On [`Error::Indeterminate`] reopen
    /// the pair and inspect the recovered state before retrying.
    pub fn commit(mut self) -> Result<()> {
        self.prepare_pages()?;
        self.commit_checksum().map(|_| ())
    }

    fn prepare_pages(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.poisoned = true;
        if let Some(catalog) = &mut self.catalog {
            catalog.check_deferred(&mut self.pager)?;
        }
        self.pager.finish_vacuum()?;
        self.poisoned = false;
        Ok(())
    }

    pub(super) fn pending_frames(
        &mut self,
    ) -> Result<(u32, impl ExactSizeIterator<Item = u32> + '_)> {
        self.prepare_pages()?;
        Ok((self.pager.pages, self.pager.dirty.keys().copied()))
    }

    pub(super) fn commit_checksum(self) -> Result<Option<[u32; 2]>> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let Pager {
            base,
            pages,
            mut dirty,
            ..
        } = self.pager;
        let Some((last, data)) = dirty.pop_last() else {
            return Ok(None);
        };
        let mut tx =
            WalTransaction::begin_scanned(self.main, base.into_wal(), self.scan, self.salt)?;
        for (number, page) in dirty {
            tx.append_page(number, &page)?;
        }
        tx.commit_checksum(last, &data, pages).map(Some)
    }
}

pub(crate) struct Pager<S> {
    base: S,
    header: [u8; super::DATABASE_HEADER],
    pub(crate) size: usize,
    pages: u32,
    largest_root: u32,
    clean: Vec<(u32, Vec<u8>)>,
    dirty: BTreeMap<u32, Vec<u8>>,
    max_dirty_pages: usize,
}

impl<S: ReadAt> ReadAt for Pager<S> {
    fn byte_len(&self) -> core::result::Result<u64, StorageError> {
        Ok(u64::from(self.pages) * self.size as u64)
    }

    fn read_exact_at(
        &mut self,
        mut offset: u64,
        mut buffer: &mut [u8],
    ) -> core::result::Result<(), StorageError> {
        let len = self.byte_len()?;
        if offset
            .checked_add(buffer.len() as u64)
            .is_none_or(|end| end > len)
        {
            return Err(StorageError(1));
        }
        while !buffer.is_empty() {
            let index = (offset / self.size as u64) as u32 + 1;
            let start = (offset % self.size as u64) as usize;
            let count = buffer.len().min(self.size - start);
            let (chunk, rest) = buffer.split_at_mut(count);
            if let Some(page) = self.dirty.get(&index) {
                chunk.copy_from_slice(&page[start..start + count]);
            } else if index == 1 && start + count <= self.header.len() {
                chunk.copy_from_slice(&self.header[start..start + count]);
            } else if let Some(slot) = self.clean.iter().position(|(page, _)| *page == index) {
                self.clean[..=slot].rotate_right(1);
                chunk.copy_from_slice(&self.clean[0].1[start..start + count]);
            } else {
                self.base.read_exact_at(offset, chunk)?;
                // Keep hot branch pages across the short-lived readers used by DML.
                // The base snapshot is immutable and dirty pages take precedence.
                if count == self.size && matches!(chunk[0], 2 | 5) {
                    if self.clean.len() < self.max_dirty_pages.min(4) {
                        self.clean.push((index, chunk.to_vec()));
                    } else if let Some((page, bytes)) = self.clean.last_mut() {
                        *page = index;
                        bytes.copy_from_slice(chunk);
                    }
                    self.clean.rotate_right(1);
                }
            }
            offset += count as u64;
            buffer = rest;
        }
        Ok(())
    }
}

impl<S: ReadAt> Pager<S> {
    // A local field with an unchanged serial type can be written without
    // fetching unrelated overflow pages, even for a very large record.
    pub(crate) fn patch_local(
        &mut self,
        column: super::BlobColumn,
        key: i64,
        value: &Value,
    ) -> Result<Option<u64>> {
        let size = self.size;
        let mut reader = SqliteReader::open_wal_main(self, vec![0; size])?;
        let Some(row) = reader.locate_row(column.root, key)? else {
            return Ok(Some(0));
        };
        let part = row.parts().next(&mut reader)?.ok_or(Error::Corrupt)?;
        let local = &reader.page(part.page)?[part.start..part.start + part.len];
        let end = super::record::record_header(local)?.end;
        let Some(header) = local.get(..end) else {
            return Ok(None);
        };
        let Some((serial, range)) = super::record::field_range(
            header,
            row.len(),
            column.index,
            column.columns,
            column.rowid_alias,
        )?
        else {
            return Ok(None);
        };
        if range.end > local.len() {
            return Ok(None);
        }
        let mut number = [0; 8];
        let Some(replacement) = super::writer::local_field(value, serial, &mut number)? else {
            return Ok(None);
        };
        if replacement.len() != range.len() {
            return Err(Error::Corrupt);
        }
        if &local[range.clone()] != replacement {
            let updated = reader.page_for_write(part.page)?;
            updated[part.start + range.start..part.start + range.end].copy_from_slice(replacement);
            let (pager, buffer) = reader.into_parts();
            pager.save(part.page, buffer)?;
        }
        Ok(Some(1))
    }

    pub(crate) fn patch_record(&mut self, root: u32, key: i64, mut data: &[u8]) -> Result<()> {
        let size = self.size;
        let mut reader = SqliteReader::open_wal_main(self, vec![0; size])?;
        let row = reader.locate_row(root, key)?.ok_or(Error::Corrupt)?;
        if data.len() != row.len() {
            return Err(Error::Corrupt);
        }
        reader.patch_payload(&row, 0..data.len(), &mut data)
    }

    pub(crate) fn valid(&self, page: u32) -> bool {
        page > 1
            && page <= self.pages
            && valid_frame_page(self.size, page)
            && !self.is_map_page(page)
    }

    pub(super) fn load(&mut self, page: u32) -> Result<Vec<u8>> {
        if page != 1 && !self.valid(page) {
            return Err(Error::Corrupt);
        }
        let mut bytes = vec![0; self.size];
        self.read_exact_at(page_offset(self.size, page), &mut bytes)?;
        Ok(bytes)
    }

    pub(super) fn save(&mut self, page: u32, bytes: Vec<u8>) -> Result<()> {
        if (page != 1 && !self.valid(page)) || bytes.len() != self.size {
            return Err(Error::Corrupt);
        }
        self.stage(page, bytes)
    }

    fn stage(&mut self, page: u32, bytes: Vec<u8>) -> Result<()> {
        if self.dirty.len() >= self.max_dirty_pages && !self.dirty.contains_key(&page) {
            return Err(Error::Limit);
        }
        self.dirty.insert(page, bytes);
        Ok(())
    }

    pub(crate) fn bump_schema_cookie(&mut self) -> Result<()> {
        let mut header = self.load(1)?;
        // SQLite leaves these fields unset until the first schema change.
        if be32(&header, 44)? == 0 {
            header[44..48].copy_from_slice(&4u32.to_be_bytes());
            header[56..60].copy_from_slice(&1u32.to_be_bytes());
        }
        let cookie = be32(&header, 40)?.wrapping_add(1);
        header[40..44].copy_from_slice(&cookie.to_be_bytes());
        self.save(1, header)
    }

    fn free_list(&mut self) -> Result<(Vec<u8>, u32, u32)> {
        let header = self.load(1)?;
        let head = be32(&header, 32)?;
        let count = be32(&header, 36)?;
        if (head == 0) != (count == 0) || count >= self.pages || (head != 0 && !self.valid(head)) {
            return Err(Error::Corrupt);
        }
        if head != 0 {
            self.expect_pointer(head, Pointer::Free)?;
        }
        Ok((header, head, count))
    }

    pub(super) fn allocate(&mut self) -> Result<u32> {
        let (mut header, head, count) = self.free_list()?;
        let page = if head == 0 {
            loop {
                self.pages = self.pages.checked_add(1).ok_or(Error::Limit)?;
                if !valid_frame_page(self.size, self.pages) {
                    continue;
                }
                if self.is_map_page(self.pages) {
                    self.stage(self.pages, vec![0; self.size])?;
                    continue;
                }
                break;
            }
            header[28..32].copy_from_slice(&self.pages.to_be_bytes());
            self.pages
        } else {
            let mut trunk = self.load(head)?;
            let leaves = be32(&trunk, 4)?;
            if leaves as usize > self.size / 4 - 2 || leaves >= count {
                return Err(Error::Corrupt);
            }
            header[36..40].copy_from_slice(&(count - 1).to_be_bytes());
            if leaves == 0 {
                let next = be32(&trunk, 0)?;
                if next == head || (next != 0 && !self.valid(next)) || (next == 0) != (count == 1) {
                    return Err(Error::Corrupt);
                }
                header[32..36].copy_from_slice(&next.to_be_bytes());
                head
            } else {
                let page = be32(&trunk, 4 + 4 * leaves as usize)?;
                if page == head || !self.valid(page) {
                    return Err(Error::Corrupt);
                }
                trunk[4..8].copy_from_slice(&(leaves - 1).to_be_bytes());
                self.save(head, trunk)?;
                page
            }
        };
        if head != 0 && self.auto_vacuum() {
            self.expect_pointer(page, Pointer::Free)?;
            // A duplicate freelist entry must not hand this page out again
            // before the new owner has installed its pointer.
            self.write_map(page, [0; 5])?;
        }
        self.save(1, header)?;
        Ok(page)
    }

    pub(super) fn release(&mut self, page: u32) -> Result<()> {
        if self.auto_vacuum() && matches!(self.pointer(page)?, Pointer::Root | Pointer::Free) {
            return Err(Error::Corrupt);
        }
        self.release_unlinked(page)
    }

    fn release_unlinked(&mut self, page: u32) -> Result<()> {
        let (mut header, head, count) = self.free_list()?;
        if !self.valid(page) || page == head || count >= self.pages - 1 {
            return Err(Error::Corrupt);
        }
        self.set_pointer(page, Pointer::Free)?;
        header[36..40].copy_from_slice(&(count + 1).to_be_bytes());
        if head != 0 {
            let mut trunk = self.load(head)?;
            let n = be32(&trunk, 4)? as usize;
            if n > self.size / 4 - 2 || n >= count as usize {
                return Err(Error::Corrupt);
            }
            // SQLite keeps the last six slots unused for older file readers.
            if n < self.size / 4 - 8 {
                trunk[4..8].copy_from_slice(&((n + 1) as u32).to_be_bytes());
                trunk[8 + 4 * n..12 + 4 * n].copy_from_slice(&page.to_be_bytes());
                self.save(head, trunk)?;
                return self.save(1, header);
            }
        }
        let mut trunk = vec![0; self.size];
        trunk[..4].copy_from_slice(&head.to_be_bytes());
        header[32..36].copy_from_slice(&page.to_be_bytes());
        self.save(page, trunk)?;
        self.save(1, header)
    }
}
