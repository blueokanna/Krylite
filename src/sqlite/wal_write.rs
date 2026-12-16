use super::wal::{
    FRAME_HEADER, MainHeader, WAL_HEADER, WalHeader, WalScan, database_page_size,
    header_page_count, read_main_header, scan_wal, valid_frame_page,
};
use super::{DATABASE_HEADER, MAX_PAGE, ReadAt, WriteImage};
use crate::{Error, Result};

/// A streaming transaction over an existing SQLite WAL-mode database.
///
/// The caller must keep the main database and its matching WAL exclusively
/// offline for the entire operation. Close all SQLite connections and ensure
/// that any old `-shm` index is absent before handing the files back to SQLite.
/// SQLite will rebuild its index from the WAL. Hold the main image unchanged,
/// including when it is supplied through a separate I/O object.
///
/// Supply full, valid SQLite pages with any required updates to page one,
/// allocation metadata, and related pages. This interface writes physical WAL
/// frames and implements no pager, SQL, locking, checkpointing, or shared memory.
///
/// The WAL adapter must support exact truncation and extension and make
/// successful `sync` calls durable, including file length changes. A write or
/// truncation must preserve previously synced bytes outside the affected range,
/// including on failure. If the sidecar is newly created, the caller is
/// responsible for durable publication at the database's `-wal` path, including
/// syncing its parent directory where required.
#[must_use = "dropping a WAL transaction leaves its frames uncommitted"]
pub struct WalTransaction<'a, W> {
    wal: &'a mut W,
    header: WalHeader,
    page_size: usize,
    pages: u32,
    header_pages: Option<u32>,
    reserved: u8,
    committed_end: u64,
    end: u64,
    checksum: [u32; 2],
    poisoned: bool,
}

impl<'a, W: ReadAt + WriteImage> WalTransaction<'a, W> {
    /// Opens the log at its last valid commit, truncating any uncommitted,
    /// incomplete, or invalid frame suffix before it can be overwritten. An
    /// existing WAL is synced before reusing its tail, so a retry also makes
    /// any earlier truncation durable. The existing header and committed frames
    /// are preserved. A nonempty malformed WAL header is an error. Scratch is
    /// required only to scan complete frames and must then fit one database page.
    ///
    /// An empty WAL receives a header with `initial_salt` and a checkpoint
    /// sequence of zero. Supply fresh, unpredictable salts for a new WAL
    /// generation. The salts in an existing WAL always take precedence. If I/O
    /// fails during header initialization and its cleanup, the caller must restore
    /// the previously empty sidecar before retrying.
    pub fn begin(
        main: &mut impl ReadAt,
        wal: &'a mut W,
        page_scratch: &mut [u8],
        initial_salt: [u32; 2],
    ) -> Result<Self> {
        let main = read_main_header(main)?;
        validate_page_one(&main.bytes, main.page_size, main.bytes[20])?;
        let scan = scan_wal(wal, main.page_size, page_scratch, &mut [])?;
        Self::begin_scanned(main, wal, scan, initial_salt)
    }

    pub(super) fn begin_scanned(
        main: MainHeader,
        wal: &'a mut W,
        scan: WalScan,
        initial_salt: [u32; 2],
    ) -> Result<Self> {
        let mut page_one = main.bytes;
        let reserved = page_one[20];
        let pages = match scan.commit {
            Some(commit) => {
                if let Some(offset) = commit.page_one {
                    wal.read_exact_at(offset, &mut page_one)?;
                    validate_page_one(&page_one, main.page_size, reserved)?;
                }
                commit.pages
            }
            None if main.pages <= main.physical_pages => main.pages,
            None => return Err(Error::Corrupt),
        };
        let header_pages = header_page_count(&page_one)?;
        if header_pages.is_some_and(|count| count != pages) {
            return Err(Error::Corrupt);
        }
        let header = match scan.header {
            Some(header) => header,
            None => {
                let (header, encoded) = WalHeader::new(main.page_size, initial_salt);
                if let Err(error) = wal.write_all_at(0, &encoded) {
                    let _ = wal.set_len(0);
                    return Err(error.into());
                }
                header
            }
        };
        let (end, checksum) = scan.commit.map_or((WAL_HEADER, header.checksum), |commit| {
            (commit.end, commit.checksum)
        });
        if scan.len > end {
            wal.set_len(end)?;
        }
        if scan.len != 0 {
            // A previous attempt may have truncated the log without syncing it.
            wal.sync()?;
        }
        Ok(Self {
            wal,
            header,
            page_size: main.page_size,
            pages,
            header_pages,
            reserved,
            committed_end: end,
            end,
            checksum,
            poisoned: false,
        })
    }

    /// Size in bytes of each raw database page.
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// Logical database page count at the start of this transaction.
    pub fn page_count(&self) -> u32 {
        self.pages
    }

    /// Appends a full page without a commit marker. Repeated page numbers are
    /// allowed and are resolved in append order by SQLite. An I/O error poisons
    /// this transaction. It can then only be rolled back or dropped.
    pub fn append_page(&mut self, page: u32, bytes: &[u8]) -> Result<()> {
        let header_pages = self.validate_page(page, bytes)?;
        let (payload, end) = self.frame_offsets()?;
        let mut checksum = self.checksum;
        let frame = self.header.frame(page, 0, bytes, &mut checksum);
        let result = self
            .wal
            .write_all_at(self.end, &frame)
            .and_then(|()| self.wal.write_all_at(payload, bytes));
        if let Err(error) = result {
            self.poisoned = true;
            return Err(error.into());
        }
        self.end = end;
        self.checksum = checksum;
        self.header_pages = header_pages;
        Ok(())
    }

    /// Appends the last full page and commits all pages in this transaction.
    /// `database_pages` is the final logical size and must include `page`.
    /// An authoritative page-one size must match `database_pages`. Earlier
    /// frames may contain pages beyond this size, as in a SQLite cache
    /// spill followed by truncation. Callers must supply every page needed to
    /// make the final image valid when growing or shrinking it.
    ///
    /// The frame data and preceding tail are synced before publishing the
    /// commit marker. A write error before the marker leaves the transaction
    /// uncommitted. A marker write or final sync error returns
    /// [`Error::Indeterminate`]. Recover the WAL and reconcile the outcome
    /// before retrying or discarding the sidecar.
    pub fn commit(self, page: u32, bytes: &[u8], database_pages: u32) -> Result<()> {
        self.commit_checksum(page, bytes, database_pages)
            .map(|_| ())
    }

    pub(super) fn commit_checksum(
        self,
        page: u32,
        bytes: &[u8],
        database_pages: u32,
    ) -> Result<[u32; 2]> {
        let header_pages = self.validate_page(page, bytes)?;
        if !(page..=MAX_PAGE).contains(&database_pages)
            || header_pages.is_some_and(|count| count != database_pages)
        {
            return Err(Error::InvalidValue);
        }
        let (payload, _) = self.frame_offsets()?;
        let mut checksum = self.checksum;
        let mut frame = self
            .header
            .frame(page, database_pages, bytes, &mut checksum);
        frame[4..8].fill(0);
        self.wal.write_all_at(self.end, &frame)?;
        self.wal.write_all_at(payload, bytes)?;
        self.wal.sync()?;
        self.wal
            .write_all_at(self.end + 4, &database_pages.to_be_bytes())
            .and_then(|()| self.wal.sync())
            .map_err(Error::Indeterminate)?;
        Ok(checksum)
    }

    /// Truncates and syncs the WAL back to its committed prefix. The WAL header
    /// remains in place, even if the WAL contains no committed frames.
    /// Dropping the transaction instead performs no I/O.
    pub fn rollback(self) -> Result<()> {
        self.wal.set_len(self.committed_end)?;
        self.wal.sync()?;
        Ok(())
    }

    fn validate_page(&self, page: u32, bytes: &[u8]) -> Result<Option<u32>> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if !valid_frame_page(self.page_size, page) || bytes.len() != self.page_size {
            return Err(Error::InvalidValue);
        }
        if page != 1 {
            return Ok(self.header_pages);
        }
        let header = bytes[..DATABASE_HEADER]
            .try_into()
            .map_err(|_| Error::InvalidValue)?;
        validate_page_one(header, self.page_size, self.reserved)?;
        header_page_count(header)
    }

    fn frame_offsets(&self) -> Result<(u64, u64)> {
        let frame_size = FRAME_HEADER + self.page_size as u64;
        if (self.end - WAL_HEADER) / frame_size >= u64::from(u32::MAX - 1) {
            return Err(Error::Limit);
        }
        Ok((self.end + FRAME_HEADER, self.end + frame_size))
    }
}

pub(super) fn validate_page_one(
    header: &[u8; DATABASE_HEADER],
    page_size: usize,
    reserved: u8,
) -> Result<()> {
    if database_page_size(header)? != page_size
        || header[18..20] != [2, 2]
        || header[20] != reserved
    {
        return Err(Error::Unsupported);
    }
    if header[21..24] != [64, 32, 32] || page_size - usize::from(reserved) < 480 {
        return Err(Error::Corrupt);
    }
    Ok(())
}
