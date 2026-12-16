use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use krylite::sqlite::{
    ReadAt, WalFrame, WalSnapshot, WalTransaction, WriteImage, checkpoint_sqlite_wal,
    checkpoint_sqlite_wal_indexed,
};
use krylite::{Error, StorageError};

const PAGE: usize = 512;
const HEADER: usize = 32;
const FRAME_HEADER: usize = 24;
const FRAME: usize = FRAME_HEADER + PAGE;
const SALT: [u32; 2] = [0x6a68_b0e5, 0xd20f_2eae];
const FAULT: StorageError = StorageError(71);

fn main_image() -> Vec<u8> {
    let mut main = vec![0; 2 * PAGE];
    main[..16].copy_from_slice(b"SQLite format 3\0");
    main[16..18].copy_from_slice(&(PAGE as u16).to_be_bytes());
    main[18..20].copy_from_slice(&[2, 2]);
    main[21..24].copy_from_slice(&[64, 32, 32]);
    put_word(&mut main, 28, 2);
    main[100] = 13;
    main
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn put_word(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

#[derive(Clone, Copy)]
enum Fault {
    Read(usize),
    Truncate,
    Write { offset: usize, written: usize },
    Sync { successful_calls: usize },
}

#[derive(Default)]
struct MemoryWal {
    bytes: Vec<u8>,
    durable: Vec<u8>,
    fault: Option<Fault>,
    writes: u64,
    bytes_written: usize,
}

impl MemoryWal {
    fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            durable: bytes.to_vec(),
            ..Self::default()
        }
    }
}

impl ReadAt for MemoryWal {
    fn byte_len(&self) -> Result<u64, StorageError> {
        self.bytes.as_slice().byte_len()
    }

    fn read_exact_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), StorageError> {
        if matches!(self.fault, Some(Fault::Read(at)) if at as u64 == offset) {
            return Err(FAULT);
        }
        self.bytes.as_slice().read_exact_at(offset, buffer)
    }
}

impl WriteImage for MemoryWal {
    fn set_len(&mut self, size: u64) -> Result<(), StorageError> {
        if matches!(self.fault, Some(Fault::Truncate)) {
            return Err(FAULT);
        }
        WriteImage::set_len(&mut self.bytes, size)
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        if let Some(Fault::Write {
            offset: at,
            written,
        }) = self.fault
            && at as u64 == offset
        {
            self.fault = None;
            self.bytes.write_all_at(offset, &bytes[..written])?;
            self.writes += 1;
            self.bytes_written += written;
            return Err(FAULT);
        }
        self.bytes.write_all_at(offset, bytes)?;
        self.writes += 1;
        self.bytes_written += bytes.len();
        Ok(())
    }

    fn sync(&mut self) -> Result<(), StorageError> {
        if let Some(Fault::Sync { successful_calls }) = &mut self.fault {
            if *successful_calls == 0 {
                self.fault = None;
                return Err(FAULT);
            }
            *successful_calls -= 1;
        }
        self.durable.clone_from(&self.bytes);
        Ok(())
    }
}

fn page_at(main: &[u8], wal: &[u8], page: u32) -> (u32, u8) {
    let mut scratch = [0; PAGE];
    let mut index = [WalFrame::default(); 8];
    let mut snapshot = WalSnapshot::open(main, wal, &mut scratch, &mut index).unwrap();
    let mut byte = [0];
    snapshot
        .read_exact_at(u64::from(page - 1) * PAGE as u64, &mut byte)
        .unwrap();
    (snapshot.page_count(), byte[0])
}

fn committed_wal(main: &[u8]) -> MemoryWal {
    let mut wal = MemoryWal::default();
    WalTransaction::begin(&mut &main[..], &mut wal, &mut [], SALT)
        .unwrap()
        .commit(2, &[0x21; PAGE], 2)
        .unwrap();
    assert_eq!(wal.durable, wal.bytes);
    wal
}

fn change_checksum_order(wal: &mut [u8]) {
    fn checksum(bytes: &[u8], sums: &mut [u32; 2]) {
        let (words, tail) = bytes.as_chunks::<8>();
        assert!(tail.is_empty());
        for pair in words {
            sums[0] = sums[0].wrapping_add(sums[1]).wrapping_add(word(pair, 0));
            sums[1] = sums[1].wrapping_add(sums[0]).wrapping_add(word(pair, 4));
        }
    }

    put_word(wal, 0, 0x377f_0683);
    put_word(wal, 12, 7);
    let mut sums = [0; 2];
    checksum(&wal[..24], &mut sums);
    put_word(wal, 24, sums[0]);
    put_word(wal, 28, sums[1]);
    let (frames, tail) = wal[HEADER..].as_chunks_mut::<FRAME>();
    assert!(tail.is_empty());
    for frame in frames {
        checksum(&frame[..8], &mut sums);
        checksum(&frame[FRAME_HEADER..], &mut sums);
        put_word(frame, 16, sums[0]);
        put_word(frame, 20, sums[1]);
    }
}

#[test]
fn preserves_committed_prefix_and_reuses_checksum_in_both_orders() {
    let main = main_image();
    for big_endian in [false, true] {
        let mut wal = committed_wal(&main);
        if big_endian {
            change_checksum_order(&mut wal.bytes);
            wal.sync().unwrap();
        }
        let prefix = wal.bytes.clone();
        {
            let mut dropped =
                WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], [0; 2]).unwrap();
            assert_eq!(dropped.page_size(), PAGE);
            assert_eq!(dropped.page_count(), 2);
            dropped.append_page(2, &[0x31; PAGE]).unwrap();
            dropped.append_page(1, &main[..PAGE]).unwrap();
        }
        assert_eq!(wal.bytes.len(), HEADER + 3 * FRAME);
        assert_eq!(word(&wal.bytes, HEADER + FRAME + 4), 0);
        assert_eq!(word(&wal.bytes, HEADER + 2 * FRAME + 4), 0);
        assert_eq!(page_at(&main, &wal.bytes, 2), (2, 0x21));
        wal.bytes.extend([0xff; FRAME - 1]);
        let mut resumed =
            WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], [0; 2]).unwrap();
        let mut page_one: [u8; PAGE] = main[..PAGE].try_into().unwrap();
        put_word(&mut page_one, 28, 3);
        resumed.append_page(1, &page_one).unwrap();
        resumed.append_page(2, &[0x41; PAGE]).unwrap();
        resumed.commit(3, &[0x43; PAGE], 3).unwrap();
        assert_eq!(wal.bytes.len(), HEADER + 4 * FRAME);
        assert_eq!(&wal.bytes[..prefix.len()], prefix);
        assert_eq!(
            &wal.bytes[prefix.len() + 8..prefix.len() + 16],
            &prefix[16..24]
        );
        assert_eq!(page_at(&main, &wal.bytes, 2), (3, 0x41));
        assert_eq!(page_at(&main, &wal.bytes, 3), (3, 0x43));

        let prefix = wal.bytes.clone();
        let mut tx = WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
        assert_eq!(tx.page_count(), 3);
        tx.append_page(2, &[0x51; PAGE]).unwrap();
        tx.rollback().unwrap();
        assert_eq!(wal.bytes, prefix);
        assert_eq!(wal.durable, prefix);
    }
}

#[test]
fn rejects_unsupported_and_invalid_inputs_without_discarding_commits() {
    let main = main_image();
    let mut wal = committed_wal(&main);
    let prefix = wal.bytes.clone();
    let mut rollback_mode = main.clone();
    rollback_mode[18..20].fill(1);
    assert_eq!(
        WalTransaction::begin(&mut &rollback_mode[..], &mut wal, &mut [0; PAGE], SALT).map(|_| ()),
        Err(Error::Unsupported)
    );
    assert_eq!(
        WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE - 1], SALT).map(|_| ()),
        Err(Error::BufferTooSmall { required: PAGE })
    );
    wal.fault = Some(Fault::Read(HEADER + FRAME_HEADER));
    assert_eq!(
        WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).map(|_| ()),
        Err(Error::Storage(FAULT))
    );
    assert_eq!(wal.bytes, prefix);
    wal.fault = None;
    let mut tx = WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
    for page in [0, u32::MAX, 0x4000_0000 / PAGE as u32 + 1] {
        assert_eq!(tx.append_page(page, &[0; PAGE]), Err(Error::InvalidValue));
    }
    assert_eq!(tx.append_page(2, &[0; PAGE - 1]), Err(Error::InvalidValue));
    assert_eq!(tx.append_page(2, &[0; PAGE + 1]), Err(Error::InvalidValue));
    assert_eq!(
        tx.append_page(1, &rollback_mode[..PAGE]),
        Err(Error::Unsupported)
    );
    let mut page_one: [u8; PAGE] = main[..PAGE].try_into().unwrap();
    page_one[20] = 1;
    assert_eq!(tx.append_page(1, &page_one), Err(Error::Unsupported));
    assert_eq!(tx.commit(2, &[0; PAGE], 1), Err(Error::InvalidValue));
    let tx = WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
    assert_eq!(tx.commit(3, &[0; PAGE], 3), Err(Error::InvalidValue));
    assert_eq!(wal.bytes, prefix);

    let mut malformed = MemoryWal {
        bytes: prefix[..HEADER - 1].to_vec(),
        ..MemoryWal::default()
    };
    assert_eq!(
        WalTransaction::begin(&mut &main[..], &mut malformed, &mut [0; PAGE], SALT).map(|_| ()),
        Err(Error::Corrupt)
    );
    assert_eq!(malformed.bytes, prefix[..HEADER - 1]);
}

#[test]
fn repairs_only_uncommitted_suffix_and_rolls_back_partial_appends() {
    let main = main_image();
    let mut wal = committed_wal(&main);
    let prefix = wal.bytes.clone();
    wal.bytes.extend([0xff; FRAME]);
    wal.sync().unwrap();
    wal.fault = Some(Fault::Truncate);
    assert_eq!(
        WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).map(|_| ()),
        Err(Error::Storage(FAULT))
    );
    assert_eq!(wal.bytes.len(), prefix.len() + FRAME);
    assert_eq!(&wal.bytes[..prefix.len()], prefix);
    wal.fault = Some(Fault::Sync {
        successful_calls: 0,
    });
    assert_eq!(
        WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).map(|_| ()),
        Err(Error::Storage(FAULT))
    );
    assert_eq!(wal.bytes, prefix);
    assert_eq!(wal.durable.len(), prefix.len() + FRAME);
    {
        let mut tx = WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
        tx.append_page(2, &[0x30; PAGE]).unwrap();
    }
    assert_eq!(wal.durable, prefix);
    wal.fault = Some(Fault::Write {
        offset: prefix.len() + FRAME_HEADER,
        written: 53,
    });
    let mut tx = WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
    assert_eq!(tx.append_page(2, &[0x31; PAGE]), Err(Error::Storage(FAULT)));
    assert_eq!(tx.append_page(2, &[0x41; PAGE]), Err(Error::Poisoned));
    tx.rollback().unwrap();
    assert_eq!(wal.bytes, prefix);
    assert_eq!(wal.durable, prefix);

    wal.fault = Some(Fault::Write {
        offset: prefix.len(),
        written: 11,
    });
    let mut tx = WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
    assert_eq!(tx.append_page(2, &[0x31; PAGE]), Err(Error::Storage(FAULT)));
    assert_eq!(tx.commit(2, &[0x41; PAGE], 2), Err(Error::Poisoned));
    assert_eq!(page_at(&main, &wal.bytes, 2), (2, 0x21));
    WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT)
        .unwrap()
        .rollback()
        .unwrap();
    assert_eq!(wal.bytes, prefix);
}

#[test]
fn publishes_commit_marker_only_after_payload_sync() {
    let main = main_image();
    let final_header = HEADER + 2 * FRAME;
    let database_pages = 0x0001_0203;
    let mut page_one: [u8; PAGE] = main[..PAGE].try_into().unwrap();
    put_word(&mut page_one, 28, database_pages);
    for (fault, expected, live_page) in [
        (
            Fault::Write {
                offset: final_header,
                written: 8,
            },
            Error::Storage(FAULT),
            0x21,
        ),
        (
            Fault::Write {
                offset: final_header + FRAME_HEADER,
                written: 215,
            },
            Error::Storage(FAULT),
            0x21,
        ),
        (
            Fault::Sync {
                successful_calls: 1,
            },
            Error::Storage(FAULT),
            0x21,
        ),
        (
            Fault::Write {
                offset: final_header + 4,
                written: 3,
            },
            Error::Indeterminate(FAULT),
            0x21,
        ),
        (
            Fault::Write {
                offset: final_header + 4,
                written: 4,
            },
            Error::Indeterminate(FAULT),
            0x43,
        ),
        (
            Fault::Sync {
                successful_calls: 2,
            },
            Error::Indeterminate(FAULT),
            0x43,
        ),
    ] {
        let mut wal = committed_wal(&main);
        let prefix = wal.bytes.clone();
        wal.fault = Some(fault);
        let mut tx = WalTransaction::begin(&mut &main[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
        tx.append_page(1, &page_one).unwrap();
        assert_eq!(tx.commit(2, &[0x43; PAGE], database_pages), Err(expected));
        assert_eq!(&wal.bytes[..prefix.len()], prefix);
        assert_eq!(page_at(&main, &wal.durable, 2), (2, 0x21));
        let live_count = if live_page == 0x43 { database_pages } else { 2 };
        assert_eq!(page_at(&main, &wal.bytes, 2), (live_count, live_page));
        if matches!(fault, Fault::Write { offset, written: 3 } if offset == final_header + 4) {
            assert_eq!(word(&wal.bytes, final_header + 4), database_pages & !0xff);
        }
        if matches!(expected, Error::Indeterminate(_)) {
            assert_eq!(wal.durable.len(), final_header + FRAME);
            assert_eq!(word(&wal.durable, final_header + 4), 0);
            assert_eq!(wal.durable[final_header + FRAME_HEADER..], [0x43; PAGE]);
        }
    }
}

#[test]
fn a_partial_new_header_can_be_retried_and_header_only_rollback_is_valid() {
    let main = main_image();
    let mut wal = MemoryWal {
        fault: Some(Fault::Write {
            offset: 0,
            written: 24,
        }),
        ..MemoryWal::default()
    };
    assert_eq!(
        WalTransaction::begin(&mut &main[..], &mut wal, &mut [], SALT).map(|_| ()),
        Err(Error::Storage(FAULT))
    );
    assert!(wal.bytes.is_empty());
    WalTransaction::begin(&mut &main[..], &mut wal, &mut [], SALT)
        .unwrap()
        .rollback()
        .unwrap();
    assert_eq!(wal.bytes.len(), HEADER);
    assert_eq!(word(&wal.bytes, 16), SALT[0]);
    assert_eq!(word(&wal.bytes, 20), SALT[1]);
    assert_eq!(page_at(&main, &wal.bytes, 2), (2, 0));
}

#[test]
fn resumes_at_the_header_after_dropping_a_transaction_with_maximum_size_pages() {
    let size = 65536;
    let mut main = main_image();
    main.resize(2 * size, 0);
    main[16..18].copy_from_slice(&[0, 1]);
    let mut wal = MemoryWal::default();
    let mut page = vec![0x35; size];
    {
        let mut tx = WalTransaction::begin(&mut &main[..], &mut wal, &mut [], SALT).unwrap();
        assert_eq!(tx.page_size(), size);
        tx.append_page(2, &page).unwrap();
    }
    page[size - 1] = 0x59;
    let mut scratch = vec![0; size];
    WalTransaction::begin(&mut &main[..], &mut wal, &mut scratch, [0; 2])
        .unwrap()
        .commit(2, &page, 2)
        .unwrap();
    assert_eq!(wal.bytes.len(), HEADER + FRAME_HEADER + size);
    assert_eq!(word(&wal.bytes, 8), size as u32);
    assert_eq!(word(&wal.bytes, 16), SALT[0]);
    let mut index = [WalFrame::default()];
    let mut snapshot =
        WalSnapshot::open(&main[..], &wal.bytes[..], &mut scratch, &mut index).unwrap();
    let mut last = [0];
    snapshot
        .read_exact_at((2 * size - 1) as u64, &mut last)
        .unwrap();
    assert_eq!(last, [0x59]);
}

#[test]
fn indexed_checkpoint_reduces_hot_page_writes() {
    let initial = main_image();
    let mut wal = MemoryWal::default();
    let mut first: [u8; PAGE] = initial[..PAGE].try_into().unwrap();
    put_word(&mut first, 28, 4);
    for generation in 1..=64u8 {
        let mut tx =
            WalTransaction::begin(&mut &initial[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
        first[PAGE - 1] = generation;
        tx.append_page(1, &first).unwrap();
        tx.append_page(3, &[generation; PAGE]).unwrap();
        tx.append_page(2, &[generation + 1; PAGE]).unwrap();
        tx.commit(4, &[generation + 2; PAGE], 4).unwrap();
    }
    let mut sequential = MemoryWal::from_bytes(&initial);
    let mut log = wal.bytes.clone();
    let baseline = checkpoint_sqlite_wal(&mut sequential, &mut log, &mut [0; PAGE]).unwrap();
    assert_eq!(baseline.frames_copied, sequential.writes);
    assert_eq!(
        (sequential.writes, sequential.bytes_written),
        (256, 256 * PAGE)
    );

    let mut index = [WalFrame::default(); 256];
    for slots in [256, 3, 1] {
        let mut main = MemoryWal::from_bytes(&initial);
        let mut log = MemoryWal::from_bytes(&wal.bytes);
        let result =
            checkpoint_sqlite_wal_indexed(&mut main, &mut log, &mut [0; PAGE], &mut index[..slots])
                .unwrap();
        assert_eq!(main.durable, sequential.durable);
        assert!(result.wal_reset && log.durable.is_empty());
        assert_eq!(result.database_pages, baseline.database_pages);
        assert_eq!(result.frames_copied, main.writes);
        assert_eq!((main.writes, main.bytes_written), (4, 4 * PAGE));
        println!(
            "{slots} slots, sequential {} writes ({} bytes), indexed {} writes ({} bytes)",
            sequential.writes, sequential.bytes_written, main.writes, main.bytes_written
        );
    }
}

#[test]
fn indexed_checkpoint_matches_sequential_across_resize_and_incomplete_tails() {
    let mut index = [WalFrame::default(); 12];
    for physical_pages in [2, 15] {
        let mut initial = main_image();
        initial.resize(physical_pages * PAGE, 0x88);
        put_word(&mut initial, 28, physical_pages as u32);
        let mut first: [u8; PAGE] = initial[..PAGE].try_into().unwrap();
        put_word(&mut first, 28, 11);
        let mut wal = MemoryWal::default();
        let mut tx = WalTransaction::begin(&mut &initial[..], &mut wal, &mut [], SALT).unwrap();
        tx.append_page(9, &[0x19; PAGE]).unwrap();
        tx.append_page(17, &[0x17; PAGE]).unwrap();
        tx.append_page(2, &[0x12; PAGE]).unwrap();
        tx.append_page(1, &first).unwrap();
        tx.append_page(9, &[0x29; PAGE]).unwrap();
        tx.commit(6, &[0x26; PAGE], 11).unwrap();
        let committed = wal.bytes.len();
        let mut tx =
            WalTransaction::begin(&mut &initial[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
        tx.append_page(9, &[0xff; PAGE]).unwrap();
        tx.append_page(1, &initial[..PAGE]).unwrap();
        tx.commit(2, &[0xfe; PAGE], physical_pages as u32).unwrap();
        change_checksum_order(&mut wal.bytes);
        *wal.bytes.last_mut().unwrap() ^= 1;

        for end in [
            committed - 1,
            committed,
            wal.bytes.len() - 1,
            wal.bytes.len(),
        ] {
            let mut expected = initial.clone();
            let mut log = wal.bytes[..end].to_vec();
            let baseline = checkpoint_sqlite_wal(&mut expected, &mut log, &mut [0; PAGE]).unwrap();
            for slots in [0, 1, 2, 5, 6, 12] {
                let mut main = MemoryWal::from_bytes(&initial);
                let mut tail = wal.bytes[..end].to_vec();
                let result = checkpoint_sqlite_wal_indexed(
                    &mut main,
                    &mut tail,
                    &mut [0; PAGE],
                    &mut index[..slots],
                )
                .unwrap();
                assert_eq!(result.database_pages, baseline.database_pages);
                assert_eq!(result.wal_reset, end >= committed);
                assert_eq!(result.frames_copied, main.writes);
                assert_eq!(main.bytes, expected);
                assert_eq!(tail, log);
                if end < committed {
                    assert_eq!(main.writes, 0);
                    assert_eq!(tail, wal.bytes[..end]);
                } else {
                    assert_eq!(main.bytes.len(), 11 * PAGE);
                    assert_eq!(main.writes, if slots == 0 { 5 } else { 4 });
                    assert_eq!(&main.bytes[8 * PAGE..9 * PAGE], &[0x29; PAGE]);
                }
            }
        }
    }
}

#[test]
fn indexed_checkpoint_validates_before_changing_either_image() {
    let initial = main_image();
    let mut main = MemoryWal::from_bytes(&initial);
    let mut wal = committed_wal(&initial);
    let mut tx = WalTransaction::begin(&mut &initial[..], &mut wal, &mut [0; PAGE], SALT).unwrap();
    tx.append_page(2, &[0x42; PAGE]).unwrap();
    tx.commit(1, &initial[..PAGE], 2).unwrap();
    let last = HEADER + 2 * FRAME;
    put_word(&mut wal.bytes, last + FRAME_HEADER + 28, 3);
    change_checksum_order(&mut wal.bytes);
    let original = wal.bytes.clone();
    let mut index = [WalFrame::default(); 3];
    for slots in [1, 3] {
        for (fault, expected) in [
            (Fault::Read(last + FRAME_HEADER), Error::Storage(FAULT)),
            (
                Fault::Sync {
                    successful_calls: 0,
                },
                Error::Corrupt,
            ),
        ] {
            wal.fault = Some(fault);
            assert_eq!(
                checkpoint_sqlite_wal_indexed(
                    &mut main,
                    &mut wal,
                    &mut [0; PAGE],
                    &mut index[..slots]
                ),
                Err(expected)
            );
            assert_eq!(main.writes, 0);
            assert_eq!(main.bytes, initial);
            assert_eq!(wal.bytes, original);
        }
    }
}

#[test]
fn interrupted_indexed_checkpoint_retries_from_visible_and_durable_images() {
    let initial = main_image();
    let mut expected = initial.clone();
    expected.resize(259 * PAGE, 0);
    put_word(&mut expected, 28, 259);
    expected[PAGE..2 * PAGE].fill(0x22);
    expected[2 * PAGE..3 * PAGE].fill(0x33);
    let mut log = MemoryWal::default();
    let mut tx = WalTransaction::begin(&mut &initial[..], &mut log, &mut [], SALT).unwrap();
    tx.append_page(1, &initial[..PAGE]).unwrap();
    tx.append_page(3, &expected[2 * PAGE..3 * PAGE]).unwrap();
    tx.append_page(2, &[0x12; PAGE]).unwrap();
    tx.append_page(1, &expected[..PAGE]).unwrap();
    tx.commit(2, &expected[PAGE..2 * PAGE], 259).unwrap();
    // A checksummed but superseded header must never become the base for a retry.
    log.bytes[HEADER + FRAME_HEADER] = 0;
    change_checksum_order(&mut log.bytes);

    let mut index = [WalFrame::default(); 5];
    let sync = Fault::Sync {
        successful_calls: 0,
    };
    for slots in [0, 1, 5] {
        for (main_fault, wal_fault) in [
            (None, Some(sync)),
            (Some(Fault::Truncate), None),
            (
                Some(Fault::Write {
                    offset: PAGE,
                    written: 73,
                }),
                None,
            ),
            (
                Some(Fault::Write {
                    offset: 0,
                    written: 31,
                }),
                None,
            ),
            (Some(sync), None),
            (None, Some(Fault::Truncate)),
            (
                None,
                Some(Fault::Sync {
                    successful_calls: 1,
                }),
            ),
        ] {
            let mut main = MemoryWal::from_bytes(&initial);
            let mut wal = MemoryWal::from_bytes(&log.bytes);
            main.fault = main_fault;
            wal.fault = wal_fault;
            let workspace = &mut index[..slots];
            assert_eq!(
                checkpoint_sqlite_wal_indexed(&mut main, &mut wal, &mut [0; PAGE], workspace),
                Err(Error::Storage(FAULT))
            );
            if matches!(
                wal_fault,
                Some(Fault::Sync {
                    successful_calls: 0
                })
            ) {
                assert_eq!(main.bytes, initial);
                assert_eq!(main.writes, 0);
            }
            if matches!(main_fault, Some(Fault::Write { offset: PAGE, .. })) {
                assert_eq!(&main.bytes[..PAGE], &initial[..PAGE]);
            }
            for (mut base, mut tail) in [(main.bytes, wal.bytes), (main.durable, wal.durable)] {
                checkpoint_sqlite_wal_indexed(&mut base, &mut tail, &mut [0; PAGE], workspace)
                    .unwrap();
                assert_eq!(base, expected);
                assert!(tail.is_empty());
            }
        }
    }
}

struct FileImage(File);

fn storage_error(error: io::Error) -> StorageError {
    StorageError(error.raw_os_error().map_or(1, |code| code.unsigned_abs()))
}

impl ReadAt for FileImage {
    fn byte_len(&self) -> Result<u64, StorageError> {
        self.0
            .metadata()
            .map(|metadata| metadata.len())
            .map_err(storage_error)
    }

    fn read_exact_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), StorageError> {
        self.0
            .seek(SeekFrom::Start(offset))
            .map_err(storage_error)?;
        self.0.read_exact(buffer).map_err(storage_error)
    }
}

impl WriteImage for FileImage {
    fn set_len(&mut self, size: u64) -> Result<(), StorageError> {
        self.0.set_len(size).map_err(storage_error)
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.0
            .seek(SeekFrom::Start(offset))
            .map_err(storage_error)?;
        self.0.write_all(bytes).map_err(storage_error)
    }

    fn sync(&mut self) -> Result<(), StorageError> {
        self.0.sync_all().map_err(storage_error)
    }
}

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = PathBuf::from(format!(
            ".sqlite-wal-write-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("sqlite-init.sql"), []).unwrap();
        Self(path)
    }

    fn sqlite(&self, executable: &OsStr, database: &str, sql: &str) -> io::Result<Output> {
        Command::new(executable)
            .current_dir(&self.0)
            .args(["-batch", "-bail", "-init", "sqlite-init.sql", database, sql])
            .output()
    }

    fn read(&self, name: &str) -> Vec<u8> {
        fs::read(self.0.join(name)).unwrap()
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sqlite_output(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .replace("\r\n", "\n")
}

#[test]
fn stock_sqlite_reopens_checkpoints_and_updates_written_wals() {
    let configured = std::env::var_os("KRYLITE_SQLITE3");
    let mut sqlite = configured
        .clone()
        .unwrap_or_else(|| OsString::from("sqlite3"));
    let path = Path::new(&sqlite);
    if path.is_relative() && path.is_file() {
        sqlite = std::env::current_dir().unwrap().join(path).into_os_string();
    }
    let fixture = FixtureDir::new();
    let source = fixture.sqlite(
        &sqlite,
        "source.db",
        r#"
        PRAGMA page_size=512;
        VACUUM;
        CREATE TABLE keep(id INTEGER PRIMARY KEY, note TEXT);
        CREATE TABLE edits(id INTEGER PRIMARY KEY, note TEXT, data BLOB);
        INSERT INTO keep VALUES(1, 'from-main');
        INSERT INTO edits VALUES(1, 'initial', zeroblob(12));
        PRAGMA journal_mode=WAL;
        PRAGMA wal_autocheckpoint=0;
        SELECT writefile('empty.db', readfile('source.db'));
        BEGIN;
        UPDATE keep SET note='sqlite-prefix' WHERE id=1;
        UPDATE edits SET note='first-update' WHERE id=1;
        COMMIT;
        SELECT writefile('prefix.db', readfile('source.db'));
        SELECT writefile('prefix.db-wal', readfile('source.db-wal'));
        BEGIN;
        UPDATE edits SET note='second-update' WHERE id=1;
        INSERT INTO edits VALUES(2, 'overflow', zeroblob(2000));
        COMMIT;
        SELECT writefile('complete.wal', readfile('source.db-wal'));
    "#,
    );
    let output = match source {
        Err(error) if error.kind() == io::ErrorKind::NotFound && configured.is_none() => {
            eprintln!("sqlite-wal-write-oracle: skipped (sqlite3 was not found)");
            return;
        }
        other => other.unwrap(),
    };
    assert!(sqlite_output(output).lines().any(|line| line == "wal"));
    let prefix = fixture.read("prefix.db-wal");
    let complete = fixture.read("complete.wal");
    assert!(prefix.len() >= HEADER + 2 * FRAME);
    assert_eq!(&complete[..prefix.len()], prefix);
    assert!(complete.len() >= prefix.len() + 2 * FRAME);
    assert_eq!(fixture.read("empty.db"), fixture.read("prefix.db"));

    for (name, existing, expected_frames, note, second) in [
        ("empty", false, &prefix[HEADER..], "first-update", 0),
        (
            "prefix",
            true,
            &complete[prefix.len()..],
            "second-update",
            2000,
        ),
    ] {
        let name_db = format!("{name}.db");
        let wal_db = format!("{name}.db-wal");
        {
            let mut main = FileImage(File::open(fixture.0.join(&name_db)).unwrap());
            let mut wal = FileImage(
                OpenOptions::new()
                    .create(!existing)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(fixture.0.join(&wal_db))
                    .unwrap(),
            );
            let mut tx = WalTransaction::begin(&mut main, &mut wal, &mut [0; PAGE], SALT).unwrap();
            let (frames, tail) = expected_frames.as_chunks::<FRAME>();
            assert!(tail.is_empty());
            let (last, preceding) = frames.split_last().unwrap();
            for frame in preceding {
                assert_eq!(word(frame, 4), 0);
                tx.append_page(word(frame, 0), &frame[FRAME_HEADER..])
                    .unwrap();
            }
            tx.commit(word(last, 0), &last[FRAME_HEADER..], word(last, 4))
                .unwrap();
        }
        if existing {
            assert_eq!(fixture.read(&wal_db), complete);
        }
        assert!(!fixture.0.join(format!("{name}.db-shm")).exists());
        let output = sqlite_output(
            fixture
                .sqlite(
                    &sqlite,
                    &name_db,
                    r#"
            PRAGMA journal_mode;
            SELECT note FROM keep;
            SELECT note, length(data) FROM edits WHERE id=1;
            SELECT coalesce((SELECT length(data) FROM edits WHERE id=2), 0);
            PRAGMA integrity_check;
            PRAGMA wal_autocheckpoint=0;
            UPDATE edits SET note='sqlite-after-writer' WHERE id=1;
            PRAGMA integrity_check;
            PRAGMA wal_checkpoint(TRUNCATE);
        "#,
                )
                .unwrap(),
        );
        assert_eq!(
            output,
            format!("wal\nsqlite-prefix\n{note}|12\n{second}\nok\n0\nok\n0|0|0\n")
        );
        let reopened = sqlite_output(
            fixture
                .sqlite(&sqlite, &name_db, "SELECT note FROM edits WHERE id=1;")
                .unwrap(),
        );
        assert_eq!(reopened, "sqlite-after-writer\n");
    }
    println!("sqlite-wal-write-oracle: verified");
}
