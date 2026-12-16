use super::wal::{
    FRAME_HEADER, WalCommit, WalFrame, frame_offset, header_page_count, read_main_header, scan_wal,
    valid_frame_page,
};
use super::wal_write::validate_page_one;
use super::{ReadAt, WriteImage, page_offset};
use crate::{Error, Result};

/// Result of a checkpoint on an exclusively held SQLite database and WAL.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WalCheckpoint {
    /// Logical page count of the database at the checkpoint boundary.
    pub database_pages: u32,
    /// Actual page writes to the main image, including any repeated copies.
    pub frames_copied: u64,
    /// Whether a committed WAL was applied and reset.
    pub wal_reset: bool,
}

/// Checkpoint a WAL-mode SQLite database using one page of scratch space.
///
/// The distinct `main` and `wal` adapters must address the same database pair.
/// The caller must hold exclusive access throughout, including against SQLite
/// itself, and must keep the SQLite shared-memory index offline. Stock SQLite
/// must rebuild that index before reusing these files. The adapters must preserve
/// existing byte prefixes, zero-fill file growth, and make writes and length
/// changes durable on successful `sync`. Changing the WAL length to zero must
/// be atomic with respect to interruption. The caller owns directory durability.
///
/// The WAL is synchronized before changing the main file. The main file is
/// synchronized before clearing the WAL. On I/O failure the operation can be
/// retried against the same pair. Until then the main file is only a WAL base,
/// and may contain partially checkpointed pages. An empty WAL or a valid WAL
/// with no committed frames leaves both files untouched.
///
/// Replay is sequential through the last valid commit without a page index.
/// Multiple committed frames for a retained page are copied in WAL order. A
/// malformed complete database header or an invalid nonempty WAL header is
/// rejected before changing either file.
pub fn checkpoint_sqlite_wal<M: ReadAt + WriteImage, W: ReadAt + WriteImage>(
    main: &mut M,
    wal: &mut W,
    scratch: &mut [u8],
) -> Result<WalCheckpoint> {
    checkpoint(main, wal, scratch, None)
}

/// Checkpoint the latest committed version of each retained page.
///
/// The exclusive access, adapter, durability and retry requirements of
/// [`checkpoint_sqlite_wal`] apply. Supply one page of scratch and a reusable
/// slice of [`WalFrame`] slots. The entire valid prefix is checked before any
/// writes. Only the final committed page one is copied, after the other pages.
///
/// With one slot per frame through the last commit, the scanned index is sorted
/// in place. A smaller nonempty index still gives one write per retained WAL
/// page, but rereads page numbers from frame headers in reverse for each range.
/// With very few slots and many distinct pages this can take quadratic time.
/// An empty index replays non-header pages sequentially, including repeats.
pub fn checkpoint_sqlite_wal_indexed<M: ReadAt + WriteImage, W: ReadAt + WriteImage>(
    main: &mut M,
    wal: &mut W,
    scratch: &mut [u8],
    frame_index: &mut [WalFrame],
) -> Result<WalCheckpoint> {
    checkpoint(main, wal, scratch, Some(frame_index))
}

fn checkpoint<M: ReadAt + WriteImage, W: ReadAt + WriteImage>(
    main: &mut M,
    wal: &mut W,
    scratch: &mut [u8],
    mut index: Option<&mut [WalFrame]>,
) -> Result<WalCheckpoint> {
    let base = read_main_header(main)?;
    let mut header = base.bytes;
    let page_size = base.page_size;
    let reserved = header[20];
    validate_page_one(&header, page_size, reserved)?;
    let page_size_bytes = page_size as u64;
    let main_len = u64::from(base.physical_pages) * page_size_bytes;

    let scan = scan_wal(
        wal,
        page_size,
        scratch,
        index.as_deref_mut().unwrap_or_default(),
    )?;
    let Some(commit) = scan.commit else {
        if base.pages > base.physical_pages {
            return Err(Error::Corrupt);
        }
        return Ok(WalCheckpoint {
            database_pages: base.pages,
            frames_copied: 0,
            wal_reset: false,
        });
    };

    if let Some(offset) = commit.page_one {
        wal.read_exact_at(offset, &mut header)?;
    }
    validate_page_one(&header, page_size, reserved)?;
    if header_page_count(&header)?.is_some_and(|pages| pages != commit.pages) {
        return Err(Error::Corrupt);
    }

    let scratch = scratch.get_mut(..page_size).ok_or(Error::BufferTooSmall {
        required: page_size,
    })?;
    let final_len = u64::from(commit.pages) * page_size_bytes;
    wal.sync()?;
    if final_len > main_len {
        // Extend first so an interrupted page copy cannot leave a partial last page.
        main.set_len(final_len)?;
    }

    let frames_copied = replay(main, wal, scratch, commit, index)?;
    if final_len < main_len {
        main.set_len(final_len)?;
    }
    main.sync()?;
    wal.set_len(0)?;
    wal.sync()?;
    Ok(WalCheckpoint {
        database_pages: commit.pages,
        frames_copied,
        wal_reset: true,
    })
}

fn read_frame(wal: &mut impl ReadAt, page_size: usize, number: u64) -> Result<WalFrame> {
    let start = frame_offset(page_size, number);
    let mut bytes = [0; 4];
    wal.read_exact_at(start, &mut bytes)?;
    let page = u32::from_be_bytes(bytes);
    if !valid_frame_page(page_size, page) {
        return Err(Error::Corrupt);
    }
    Ok(WalFrame {
        page,
        offset: start + FRAME_HEADER,
    })
}

fn replay<W: ReadAt>(
    main: &mut impl WriteImage,
    wal: &mut W,
    scratch: &mut [u8],
    commit: WalCommit,
    index: Option<&mut [WalFrame]>,
) -> Result<u64> {
    let page_size = scratch.len();
    let mut copied = 0;
    let mut copy = |wal: &mut W, frame: WalFrame| -> Result<()> {
        wal.read_exact_at(frame.offset, scratch)?;
        main.write_all_at(page_offset(page_size, frame.page), scratch)?;
        copied += 1;
        Ok(())
    };

    let indexed = index.is_some();
    let index = index.unwrap_or_default();
    if index.is_empty() {
        for number in 0..commit.frames {
            let frame = read_frame(wal, page_size, number)?;
            if frame.page <= commit.pages && !(indexed && frame.page == 1) {
                copy(wal, frame)?;
            }
        }
    } else if commit.frames <= index.len() as u64 {
        // The scan may also have populated slots for an uncommitted tail.
        let frames = &mut index[..commit.frames as usize];
        frames.sort_unstable_by_key(|frame| (frame.page, frame.offset));
        let mut upper = commit.pages;
        for &frame in frames.iter().rev() {
            if (2..=upper).contains(&frame.page) {
                copy(wal, frame)?;
                upper = frame.page - 1;
            }
        }
    } else {
        let width = u32::try_from(index.len()).unwrap_or(u32::MAX);
        let mut upper = commit.pages;
        let mut end = commit.frames;
        while upper > 1 {
            let lower = upper.saturating_sub(width - 1).max(2);
            let slots = &mut index[..(upper - lower + 1) as usize];
            slots.fill(WalFrame::default());
            // Jump over sparse page ranges and omit the already resolved WAL suffix.
            let mut next_upper = 1;
            let mut next_end = 0;
            for number in (0..end).rev() {
                let frame = read_frame(wal, page_size, number)?;
                if frame.page == 1 || frame.page > upper {
                    continue;
                }
                if frame.page < lower {
                    next_upper = next_upper.max(frame.page);
                    next_end = next_end.max(number + 1);
                } else {
                    let slot = &mut slots[(frame.page - lower) as usize];
                    if slot.page == 0 {
                        *slot = frame;
                    }
                }
            }
            for &frame in slots.iter().rev().filter(|frame| frame.page != 0) {
                copy(wal, frame)?;
            }
            upper = next_upper;
            end = next_end;
        }
    }
    // An obsolete page one could leave a header that prevents a retry.
    if indexed && let Some(offset) = commit.page_one {
        copy(wal, WalFrame { page: 1, offset })?;
    }
    Ok(copied)
}
