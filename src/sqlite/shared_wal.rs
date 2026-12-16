use super::wal::{
    MainHeader, WalScan, frame_offset, header_page_count, read_main_header, scan_wal,
};
use super::wal_write::validate_page_one;
use super::{ReadAt, SqliteWriteBatch, WalFrame, WalSnapshot, WriteImage};
use crate::{Error, Result, StorageError};
use alloc::{vec, vec::Vec};

/// Host-managed access to an initialized SQLite WAL index. The host owns all
/// locks and mappings. Offsets are in bytes and values use native byte order.
/// Implement each aligned load/store atomically with acquire/release ordering
/// and `barrier` as a full shared-memory fence. A successful `prepare` must
/// guarantee infallible access until the next `prepare` or the end of the call.
/// Never alias these bytes with either file image.
pub trait WalIndex {
    /// Map at least `bytes` starting at offset zero. Fail if the backing store
    /// is short unless `grow` is true. Never shrink or clear existing bytes.
    fn prepare(&mut self, bytes: usize, grow: bool) -> Result<()>;
    fn load_word(&self, offset: usize) -> u32;
    fn load_slot(&self, offset: usize) -> u16;
    fn store_word(&mut self, offset: usize, value: u32);
    fn store_slot(&mut self, offset: usize, value: u16);
    fn barrier(&self);
}

struct Prefix<'a, W>(&'a mut W, u64);

impl<W: ReadAt> ReadAt for Prefix<'_, W> {
    fn byte_len(&self) -> core::result::Result<u64, StorageError> {
        Ok(self.1)
    }
    fn read_exact_at(
        &mut self,
        at: u64,
        bytes: &mut [u8],
    ) -> core::result::Result<(), StorageError> {
        if at > self.1 || bytes.len() as u64 > self.1 - at {
            return Err(StorageError(1));
        }
        self.0.read_exact_at(at, bytes)
    }
}

fn sample(index: &mut impl WalIndex) -> Result<[u8; 100]> {
    index.prepare(BLOCK, false)?;
    let mut bytes = [0; 100];
    for at in (0..100).step_by(4) {
        if at == 48 {
            index.barrier();
        }
        bytes[at..at + 4].copy_from_slice(&index.load_word(at).to_ne_bytes());
    }
    Ok(bytes)
}

/// Open a snapshot at precisely the published boundary. Before calling, the
/// host must stabilize the main image and WAL index under SQLite's SHARED main,
/// DMS, shared WRITE, CKPT and RECOVER locks. Keep a nonzero read slot pinned
/// and retain SHARED, DMS and checkpoint protection until the snapshot drops.
/// The WRITE lock may be released once this function returns. Check for hot
/// journals and verify file identities before acquiring the snapshot.
pub fn snapshot_with_index<'a, M: ReadAt, W: ReadAt>(
    main: &'a mut M,
    wal: &'a mut W,
    index: &'a mut impl WalIndex,
    scratch: &mut [u8],
    frames: &'a mut [WalFrame],
) -> Result<WalSnapshot<'a, &'a mut M, &'a mut W>> {
    let header = read_main_header(main)?;
    validate_page_one(&header.bytes, header.page_size, header.bytes[20])?;
    let published = Published::parse(sample(index)?)?;
    let physical = wal.byte_len()?;
    let len = published.prefix(&header, Some(&mut *wal), physical)?;
    let scan = scan_wal(&mut Prefix(wal, len), header.page_size, scratch, frames)?;
    published.verify(&scan)?;
    if let Some(commit) = scan.commit {
        let mut page_one = header.bytes;
        if let Some(at) = commit.page_one {
            wal.read_exact_at(at, &mut page_one)?;
            validate_page_one(&page_one, header.page_size, header.bytes[20])?;
        }
        if header_page_count(&page_one)?.is_some_and(|pages| pages != commit.pages) {
            return Err(Error::Corrupt);
        }
    }
    WalSnapshot::from_scan(main, wal, &header, &scan, frames)
}

const BLOCK: usize = 32_768;
const ENTRIES: usize = 4_096;
const SLOTS: usize = 8_192;
const HEADER: usize = 136;
const RESERVED: usize = HEADER / 4;

/// Run one SQL write transaction alongside readers of a live local SQLite WAL.
/// Requires an initialized, actively mapped SQLite `-shm` and a matching WAL.
/// Supply a fresh salt for an empty WAL, a slot per published frame and a dirty
/// page budget. The callback may use `execute`, `patch_blob` and `reader`.
/// Success commits once. Returning an error discards the batch.
///
/// The host must hold an exclusive SQLite WRITE lock and shared main, DMS,
/// CKPT and RECOVER locks throughout the call. Verify file identities, reject
/// hot journals and exclude recovery or file replacement before entry. After
/// a WAL reset with stale physical bytes, let SQLite write or truncate first.
/// On [`Error::Indeterminate`] reconcile with SQLite before retrying. A crash
/// between WAL sync and index publication can leave a recoverable commit.
/// A mapped-file fault can terminate the process outside Rust error handling.
pub fn write_with_index<T, M: ReadAt, W: ReadAt + WriteImage>(
    main: &mut M,
    wal: &mut W,
    shm: &mut impl WalIndex,
    frames: &mut [WalFrame],
    initial_salt: [u32; 2],
    max_dirty_pages: usize,
    operation: impl FnOnce(&mut SqliteWriteBatch<'_, M, W>) -> Result<T>,
) -> Result<T> {
    if max_dirty_pages == 0 {
        return Err(Error::InvalidConfig);
    }
    let mut bytes = sample(shm)?;
    let index = Published::parse(bytes)?;
    let header = read_main_header(main)?;
    let size = header.page_size;
    validate_page_one(&header.bytes, size, 0)?;
    let physical = wal.byte_len()?;
    let len = index.prefix(&header, Some(&mut *wal), physical)?;
    if len == 0 && physical != 0 {
        return Err(Error::Busy);
    }
    let count = index.frames as usize;
    if frames.len() < count {
        return Err(Error::BufferTooSmall { required: count });
    }
    let mut scan = scan_wal(&mut Prefix(wal, len), size, &mut vec![0; size], frames)?;
    index.verify(&scan)?;
    // The log may contain spill frames or the tail of a prior WAL generation.
    // Only the published prefix is readable. Truncate the rest at commit time.
    scan.len = physical;
    let mut plan = IndexPlan::verify(shm, &frames[..count])?;
    let mut batch = SqliteWriteBatch::begin_scanned(
        main,
        wal,
        frames,
        initial_salt,
        max_dirty_pages,
        header,
        scan,
    )?;
    let result = operation(&mut batch)?;
    let (pages, new_count) = {
        let (pages, pending) = batch.pending_frames()?;
        if pending.len() == 0 {
            return Ok(result);
        }
        let total = count.checked_add(pending.len()).ok_or(Error::Limit)?;
        let new_count = u32::try_from(total).map_err(|_| Error::Limit)?;
        if new_count == u32::MAX {
            return Err(Error::Limit);
        }
        shm.prepare(extent(total)?, true)?;
        plan.extend(count, pending)?;
        (pages, new_count)
    };
    if count == 0 {
        bytes[13] = 0;
        let encoded_size = if size == 65536 { 1 } else { size as u16 };
        bytes[14..16].copy_from_slice(&encoded_size.to_ne_bytes());
        bytes[32..36].copy_from_slice(&initial_salt[0].to_be_bytes());
        bytes[36..40].copy_from_slice(&initial_salt[1].to_be_bytes());
    }
    let change = u32::from_ne_bytes(bytes[8..12].try_into().map_err(|_| Error::Corrupt)?);
    bytes[8..12].copy_from_slice(&change.wrapping_add(1).to_ne_bytes());
    bytes[16..20].copy_from_slice(&new_count.to_ne_bytes());
    bytes[20..24].copy_from_slice(&pages.to_ne_bytes());
    // All allocation, mapping, validation and hash probing precede the durable
    // marker. Only memory stores and barriers remain after successful sync.
    if let Some(checksum) = batch.commit_checksum()? {
        bytes[24..28].copy_from_slice(&checksum[0].to_ne_bytes());
        bytes[28..32].copy_from_slice(&checksum[1].to_ne_bytes());
        let check = Published::header_checksum(&bytes);
        bytes[40..44].copy_from_slice(&check[0].to_ne_bytes());
        bytes[44..48].copy_from_slice(&check[1].to_ne_bytes());
        plan.publish(shm, count, &bytes);
    }
    Ok(result)
}

fn extent(frames: usize) -> Result<usize> {
    frames
        .checked_add(RESERVED)
        .and_then(|n| n.div_ceil(ENTRIES).checked_mul(BLOCK))
        .ok_or(Error::Limit)
}

// Every 32 KiB region contains a page number array and a linear-probing
// hash table. Region zero reserves 34 page numbers for the WAL-index header.
fn position(frame: usize) -> (usize, usize, usize) {
    let absolute = frame + RESERVED;
    let block = absolute / ENTRIES;
    let entry = absolute % ENTRIES;
    let base = block * BLOCK;
    let index = entry + 1 - if block == 0 { RESERVED } else { 0 };
    (base, base + 4 * entry, index)
}

struct IndexPlan {
    slots: Vec<u16>,
    pending: Vec<(u32, usize)>,
}

impl IndexPlan {
    fn insert(&mut self, page: u32, index: usize) -> usize {
        if index == 1 {
            self.slots.fill(0);
        }
        let mut slot = page.wrapping_mul(383) as usize % SLOTS;
        while self.slots[slot] != 0 {
            slot = (slot + 1) % SLOTS;
        }
        self.slots[slot] = index as u16;
        slot
    }

    fn verify(mapping: &mut impl WalIndex, frames: &[WalFrame]) -> Result<Self> {
        mapping.prepare(extent(frames.len())?, false)?;
        let mut plan = Self {
            slots: vec![0; SLOTS],
            pending: Vec::new(),
        };
        for (i, frame) in frames.iter().enumerate() {
            let (base, offset, index) = position(i);
            if mapping.load_word(offset) != frame.page {
                return Err(Error::Corrupt);
            }
            plan.insert(frame.page, index);
            if i + 1 == frames.len() || offset + 4 == base + BLOCK / 2 {
                // SQLite may leave spill entries beyond mxFrame, but no
                // valid slot can point past the end of its own region.
                let capacity = if base == 0 {
                    ENTRIES - RESERVED
                } else {
                    ENTRIES
                };
                for (slot, &expected) in plan.slots.iter().enumerate() {
                    let actual = mapping.load_slot(base + BLOCK / 2 + slot * 2);
                    if usize::from(actual) > capacity
                        || (actual != expected && (expected != 0 || usize::from(actual) <= index))
                    {
                        return Err(Error::Corrupt);
                    }
                }
            }
        }
        Ok(plan)
    }

    fn extend(&mut self, count: usize, pages: impl ExactSizeIterator<Item = u32>) -> Result<()> {
        self.pending
            .try_reserve_exact(pages.len())
            .map_err(|_| Error::OutOfMemory)?;
        for (i, page) in pages.enumerate() {
            let slot = self.insert(page, position(count + i).2);
            self.pending.push((page, slot));
        }
        Ok(())
    }

    fn publish(self, map: &mut impl WalIndex, count: usize, bytes: &[u8; 100]) {
        for (i, (page, slot)) in self.pending.into_iter().enumerate() {
            let (base, offset, index) = position(count + i);
            let hash = base + BLOCK / 2;
            if i == 0 || index == 1 {
                // Preserve every slot an existing reader may still probe.
                for at in (hash..base + BLOCK).step_by(2) {
                    if usize::from(map.load_slot(at)) >= index {
                        map.store_slot(at, 0);
                    }
                }
                for at in (offset..hash).step_by(4) {
                    map.store_word(at, 0);
                }
            }
            map.store_word(offset, page);
            map.store_slot(hash + 2 * slot, index as u16);
        }
        // SQLite readers sample copy one before copy two. Publish in reverse
        // order so a reader racing this commit observes a mismatch and retries.
        for start in [48, 0] {
            map.barrier();
            for (i, &word) in bytes[..48].as_chunks::<4>().0.iter().enumerate() {
                map.store_word(start + i * 4, u32::from_ne_bytes(word));
            }
        }
        map.barrier();
    }
}

pub(super) struct Published {
    pub(super) frames: u32,
    pages: u32,
    page_size: usize,
    big_endian: u8,
    salt: [u8; 8],
    checksum: [u32; 2],
}

impl Published {
    fn header_checksum(bytes: &[u8; 100]) -> [u32; 2] {
        let mut a = 0u32;
        let mut b = 0u32;
        for &[x, y] in bytes[..40].as_chunks::<4>().0.as_chunks::<2>().0 {
            a = a.wrapping_add(u32::from_ne_bytes(x)).wrapping_add(b);
            b = b.wrapping_add(u32::from_ne_bytes(y)).wrapping_add(a);
        }
        [a, b]
    }

    pub(super) fn parse(bytes: [u8; 100]) -> Result<Self> {
        if bytes[..48] != bytes[48..96] || bytes[12] != 1 {
            return Err(Error::Busy);
        }
        let words = bytes.as_chunks::<4>().0;
        let word = |at: usize| u32::from_ne_bytes(words[at / 4]);
        if Self::header_checksum(&bytes) != [word(40), word(44)]
            || bytes[13] > 1
            || word(96) > word(16)
        {
            return Err(Error::Corrupt);
        }
        if word(0) != 3_007_000 {
            return Err(Error::Unsupported);
        }
        let size = u16::from_ne_bytes([bytes[14], bytes[15]]);
        Ok(Self {
            frames: word(16),
            pages: word(20),
            page_size: if size == 1 { 65536 } else { usize::from(size) },
            big_endian: bytes[13],
            salt: bytes[32..40].try_into().map_err(|_| Error::Corrupt)?,
            checksum: [word(24), word(28)],
        })
    }

    pub(super) fn prefix(
        &self,
        main: &MainHeader,
        wal: Option<&mut impl ReadAt>,
        physical: u64,
    ) -> Result<u64> {
        if self.frames == 0 {
            // A reset may leave the old WAL header and frames on disk.
            if (self.page_size != 0 && self.page_size != main.page_size)
                || (self.pages != 0 && self.pages != main.pages)
            {
                return Err(Error::Corrupt);
            }
            return Ok(0);
        }
        let end = frame_offset(main.page_size, u64::from(self.frames));
        if self.page_size != main.page_size || physical < end {
            return Err(Error::Corrupt);
        }
        let mut header = [0; 24];
        wal.ok_or(Error::Corrupt)?.read_exact_at(0, &mut header)?;
        if header[3] & 1 != self.big_endian || header[16..24] != self.salt {
            return Err(Error::Corrupt);
        }
        Ok(end)
    }

    pub(super) fn verify(&self, scan: &WalScan) -> Result<()> {
        match scan.commit {
            None if self.frames == 0 => Ok(()),
            Some(commit)
                if commit.frames == u64::from(self.frames)
                    && commit.pages == self.pages
                    && commit.checksum == self.checksum =>
            {
                Ok(())
            }
            _ => Err(Error::Corrupt),
        }
    }
}
