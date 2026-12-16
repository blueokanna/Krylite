use super::{DATABASE_HEADER, LOCK_OFFSET, MAGIC, MAX_PAGE, ReadAt, SqliteReader, be16, be32};
use super::{page_offset, valid_page_size};
use crate::{Error, Result, StorageError};

pub(crate) const WAL_HEADER: u64 = 32;
pub(crate) const FRAME_HEADER: u64 = 24;
const WAL_VERSION: u32 = 3_007_000;
const MAGIC_LITTLE_CHECKSUM: u32 = 0x377f_0682;
const MAGIC_BIG_CHECKSUM: u32 = 0x377f_0683;

/// One slot of caller-provided workspace for [`WalSnapshot::open`].
#[derive(Clone, Copy, Debug, Default)]
pub struct WalFrame {
    pub(super) page: u32,
    pub(super) offset: u64,
}

/// Byte-exact page overlay of the latest committed SQLite WAL snapshot.
///
/// The main image and WAL must come from the same consistent offline snapshot
/// and stay immutable throughout this object's lifetime. An empty WAL represents
/// an absent or truncated log. SQLite WAL checksums do not establish that a WAL
/// belongs to a particular main image. This reader uses no locks or shared-memory
/// index and makes no changes to the sources or SQLite recovery state.
pub struct WalSnapshot<'index, M, W> {
    main: M,
    wal: W,
    frames: &'index [WalFrame],
    main_len: u64,
    page_size: usize,
    pages: u32,
}

impl<'index, M: ReadAt, W: ReadAt> WalSnapshot<'index, M, W> {
    /// Validates the main image header and the [SQLite WAL format]. A malformed
    /// nonempty WAL header is `Error::Corrupt`. A checksummed header specifying
    /// an unknown WAL version is `Error::Unsupported`. Frame validation stops
    /// at the first invalid or incomplete frame. Only frames up to and including
    /// the last commit in that prefix become visible. Source I/O errors propagate.
    ///
    /// Uses one page of temporary scratch and one index slot per frame through
    /// the last commit, including overwritten frames. `BufferTooSmall` reports
    /// required bytes for `page_scratch` or required slots for `frame_index`.
    /// A header-only or empty WAL needs no page scratch. Opening scans at most the
    /// complete WAL frames and sorts the committed index in place. Each page read
    /// does a binary search of that index and at most one source read.
    ///
    /// [SQLite WAL format]: https://www.sqlite.org/fileformat2.html#wal_file_format
    pub fn open(
        mut main: M,
        mut wal: W,
        page_scratch: &mut [u8],
        frame_index: &'index mut [WalFrame],
    ) -> Result<Self> {
        let header = read_main_header(&mut main)?;
        let scan = scan_wal(&mut wal, header.page_size, page_scratch, frame_index)?;
        Self::from_scan(main, wal, &header, &scan, frame_index)
    }

    pub(super) fn into_wal(self) -> W {
        self.wal
    }

    pub(super) fn from_scan(
        main: M,
        wal: W,
        header: &MainHeader,
        scan: &WalScan,
        frame_index: &'index mut [WalFrame],
    ) -> Result<Self> {
        let page_size = header.page_size;
        let (committed, pages) = match scan.commit {
            Some(commit) => (
                usize::try_from(commit.frames).map_err(|_| Error::Limit)?,
                commit.pages,
            ),
            None if header.pages <= header.physical_pages => (0, header.pages),
            None => return Err(Error::Corrupt),
        };
        let frames = frame_index
            .get_mut(..committed)
            .ok_or(Error::BufferTooSmall {
                required: committed,
            })?;
        frames.sort_unstable_by_key(|frame| (frame.page, frame.offset));
        Ok(Self {
            main,
            wal,
            frames,
            main_len: header.len,
            page_size,
            pages,
        })
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// The logical page count, including any growth or truncation by the last commit.
    pub fn page_count(&self) -> u32 {
        self.pages
    }

    /// Opens the snapshot with [`SqliteReader`]. Its source presents a standalone
    /// image by adapting the page-one journal mode bytes and logical page count.
    /// Read the snapshot directly to access the original page bytes.
    pub fn into_reader<B: AsMut<[u8]>>(
        mut self,
        page_buffer: B,
    ) -> Result<SqliteReader<impl ReadAt + use<'index, M, W, B>, B>> {
        let mut header = [0; DATABASE_HEADER];
        self.read_exact_at(0, &mut header)?;
        if database_page_size(&header)? != self.page_size {
            return Err(Error::Corrupt);
        }
        SqliteReader::open(Standalone(self), page_buffer)
    }
}

pub(crate) struct MainHeader {
    pub(crate) bytes: [u8; DATABASE_HEADER],
    pub(crate) page_size: usize,
    pub(crate) physical_pages: u32,
    pub(crate) pages: u32,
    len: u64,
}

pub(crate) fn read_main_header(main: &mut impl ReadAt) -> Result<MainHeader> {
    let len = main.byte_len()?;
    if len < DATABASE_HEADER as u64 {
        return Err(Error::Corrupt);
    }
    let mut bytes = [0; DATABASE_HEADER];
    main.read_exact_at(0, &mut bytes)?;
    let page_size = database_page_size(&bytes)?;
    if !len.is_multiple_of(page_size as u64) {
        return Err(Error::Corrupt);
    }
    let physical_pages = u32::try_from(len / page_size as u64).map_err(|_| Error::Corrupt)?;
    if physical_pages > MAX_PAGE {
        return Err(Error::Corrupt);
    }
    let pages = header_page_count(&bytes)?.unwrap_or(physical_pages);
    Ok(MainHeader {
        bytes,
        page_size,
        physical_pages,
        pages,
        len,
    })
}

pub(super) fn header_page_count(header: &[u8; DATABASE_HEADER]) -> Result<Option<u32>> {
    let pages = be32(header, 28)?;
    let current = pages != 0 && be32(header, 24)? == be32(header, 92)?;
    Ok(current.then_some(pages))
}

pub(super) fn database_page_size(header: &[u8; DATABASE_HEADER]) -> Result<usize> {
    if &header[..16] != MAGIC {
        return Err(Error::Corrupt);
    }
    if !matches!(header[18..20], [1, 1] | [2, 2]) {
        return Err(Error::Unsupported);
    }
    let size = match be16(header, 16)? {
        1 => 65536,
        encoded => usize::from(encoded),
    };
    if !valid_page_size(size) {
        return Err(Error::Corrupt);
    }
    Ok(size)
}

#[derive(Clone, Copy)]
pub(crate) struct WalHeader {
    salt: [u8; 8],
    pub(super) checksum: [u32; 2],
    word: fn([u8; 4]) -> u32,
}

impl WalHeader {
    pub(super) fn new(page_size: usize, salt: [u32; 2]) -> (Self, [u8; WAL_HEADER as usize]) {
        let mut bytes = [0; WAL_HEADER as usize];
        put_be32(&mut bytes, 0, MAGIC_LITTLE_CHECKSUM);
        put_be32(&mut bytes, 4, WAL_VERSION);
        put_be32(&mut bytes, 8, page_size as u32);
        put_be32(&mut bytes, 16, salt[0]);
        put_be32(&mut bytes, 20, salt[1]);
        let mut header = Self {
            salt: [0; 8],
            checksum: [0; 2],
            word: u32::from_le_bytes,
        };
        header.salt.copy_from_slice(&bytes[16..24]);
        update_checksum(&mut header.checksum, &bytes[..24], header.word);
        put_be32(&mut bytes, 24, header.checksum[0]);
        put_be32(&mut bytes, 28, header.checksum[1]);
        (header, bytes)
    }

    fn parse(bytes: &[u8; WAL_HEADER as usize], page_size: usize) -> Result<Self> {
        let word = match be32(bytes, 0)? {
            MAGIC_LITTLE_CHECKSUM => u32::from_le_bytes,
            MAGIC_BIG_CHECKSUM => u32::from_be_bytes,
            _ => return Err(Error::Corrupt),
        };
        let mut checksum = [0; 2];
        update_checksum(&mut checksum, &bytes[..24], word);
        if checksum != [be32(bytes, 24)?, be32(bytes, 28)?] {
            return Err(Error::Corrupt);
        }
        if be32(bytes, 4)? != WAL_VERSION {
            return Err(Error::Unsupported);
        }
        if u64::from(be32(bytes, 8)?) != page_size as u64 {
            return Err(Error::Corrupt);
        }
        let mut salt = [0; 8];
        salt.copy_from_slice(&bytes[16..24]);
        Ok(Self {
            salt,
            checksum,
            word,
        })
    }

    pub(super) fn frame(
        &self,
        page: u32,
        commit_pages: u32,
        data: &[u8],
        checksum: &mut [u32; 2],
    ) -> [u8; FRAME_HEADER as usize] {
        let mut frame = [0; FRAME_HEADER as usize];
        put_be32(&mut frame, 0, page);
        put_be32(&mut frame, 4, commit_pages);
        frame[8..16].copy_from_slice(&self.salt);
        self.update_frame_checksum(checksum, &frame, data);
        put_be32(&mut frame, 16, checksum[0]);
        put_be32(&mut frame, 20, checksum[1]);
        frame
    }

    fn update_frame_checksum(&self, checksum: &mut [u32; 2], frame: &[u8], data: &[u8]) {
        update_checksum(checksum, &frame[..8], self.word);
        update_checksum(checksum, data, self.word);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct WalCommit {
    pub(crate) frames: u64,
    pub(crate) pages: u32,
    pub(crate) end: u64,
    pub(crate) page_one: Option<u64>,
    pub(super) checksum: [u32; 2],
}

pub(crate) struct WalScan {
    pub(crate) len: u64,
    pub(crate) header: Option<WalHeader>,
    pub(crate) commit: Option<WalCommit>,
}

pub(crate) fn frame_offset(page_size: usize, index: u64) -> u64 {
    WAL_HEADER + index * (FRAME_HEADER + page_size as u64)
}

pub(super) fn valid_frame_page(page_size: usize, page: u32) -> bool {
    (1..=MAX_PAGE).contains(&page) && page_offset(page_size, page) != LOCK_OFFSET
}

pub(crate) fn scan_wal(
    wal: &mut impl ReadAt,
    page_size: usize,
    page_scratch: &mut [u8],
    frame_index: &mut [WalFrame],
) -> Result<WalScan> {
    let len = wal.byte_len()?;
    let mut scan = WalScan {
        len,
        header: None,
        commit: None,
    };
    if len == 0 {
        return Ok(scan);
    }
    if len < WAL_HEADER {
        return Err(Error::Corrupt);
    }
    let mut bytes = [0; WAL_HEADER as usize];
    wal.read_exact_at(0, &mut bytes)?;
    let header = WalHeader::parse(&bytes, page_size)?;
    scan.header = Some(header);

    let frame_size = FRAME_HEADER + page_size as u64;
    let count = (len - WAL_HEADER) / frame_size;
    if count == 0 {
        return Ok(scan);
    }
    let data = page_scratch
        .get_mut(..page_size)
        .ok_or(Error::BufferTooSmall {
            required: page_size,
        })?;
    let mut checksum = header.checksum;
    let mut frame = [0; FRAME_HEADER as usize];
    let mut page_one = None;
    let mut slots = frame_index.iter_mut();
    for index in 0..count {
        // count is derived from len, so the header and payload both fit in the source.
        let start = frame_offset(page_size, index);
        wal.read_exact_at(start, &mut frame)?;
        let page = be32(&frame, 0)?;
        let commit_pages = be32(&frame, 4)?;
        if frame[8..16] != header.salt
            || !valid_frame_page(page_size, page)
            || commit_pages > MAX_PAGE
        {
            break;
        }
        let offset = start + FRAME_HEADER;
        wal.read_exact_at(offset, data)?;
        header.update_frame_checksum(&mut checksum, &frame, data);
        if checksum != [be32(&frame, 16)?, be32(&frame, 20)?] {
            break;
        }
        if let Some(slot) = slots.next() {
            *slot = WalFrame { page, offset };
        }
        if page == 1 {
            page_one = Some(offset);
        }
        if commit_pages != 0 {
            scan.commit = Some(WalCommit {
                frames: index + 1,
                pages: commit_pages,
                end: offset + page_size as u64,
                page_one,
                checksum,
            });
        }
    }
    Ok(scan)
}

fn put_be32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn update_checksum(checksum: &mut [u32; 2], bytes: &[u8], word: fn([u8; 4]) -> u32) {
    for &[a, b, c, d, e, f, g, h] in bytes.as_chunks::<8>().0 {
        checksum[0] = checksum[0]
            .wrapping_add(word([a, b, c, d]))
            .wrapping_add(checksum[1]);
        checksum[1] = checksum[1]
            .wrapping_add(word([e, f, g, h]))
            .wrapping_add(checksum[0]);
    }
}

impl<M: ReadAt, W: ReadAt> ReadAt for WalSnapshot<'_, M, W> {
    fn byte_len(&self) -> core::result::Result<u64, StorageError> {
        Ok(u64::from(self.pages) * self.page_size as u64)
    }

    fn read_exact_at(
        &mut self,
        mut offset: u64,
        mut buffer: &mut [u8],
    ) -> core::result::Result<(), StorageError> {
        let end = offset
            .checked_add(u64::try_from(buffer.len()).map_err(|_| StorageError(1))?)
            .ok_or(StorageError(1))?;
        if end > self.byte_len()? {
            return Err(StorageError(1));
        }
        while !buffer.is_empty() {
            let size = self.page_size as u64;
            let page = (offset / size) as u32 + 1;
            let within = (offset % size) as usize;
            let take = buffer.len().min(self.page_size - within);
            let (chunk, rest) = buffer.split_at_mut(take);
            let upper = self.frames.partition_point(|frame| frame.page <= page);
            let latest = upper.checked_sub(1).map(|index| self.frames[index]);
            if let Some(frame) = latest.filter(|frame| frame.page == page) {
                self.wal
                    .read_exact_at(frame.offset + within as u64, chunk)?;
            } else if offset < self.main_len {
                self.main.read_exact_at(offset, chunk)?;
            } else {
                // SQLite's main-file pager fallback zero-fills past physical EOF.
                chunk.fill(0);
            }
            offset += take as u64;
            buffer = rest;
        }
        Ok(())
    }
}

struct Standalone<'index, M, W>(WalSnapshot<'index, M, W>);

impl<M: ReadAt, W: ReadAt> ReadAt for Standalone<'_, M, W> {
    fn byte_len(&self) -> core::result::Result<u64, StorageError> {
        self.0.byte_len()
    }

    fn read_exact_at(
        &mut self,
        offset: u64,
        buffer: &mut [u8],
    ) -> core::result::Result<(), StorageError> {
        self.0.read_exact_at(offset, buffer)?;
        if offset < 32 {
            let offset = offset as usize;
            let pages = self.0.pages.to_be_bytes();
            for (position, byte) in (18usize..20).zip([1, 1]).chain((28..32).zip(pages)) {
                if let Some(destination) = position
                    .checked_sub(offset)
                    .and_then(|index| buffer.get_mut(index))
                {
                    *destination = byte;
                }
            }
        }
        Ok(())
    }
}
