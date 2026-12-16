use core::result::Result as IoResult;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::shared_wal::Published;
use super::wal::{MainHeader, header_page_count, read_main_header, scan_wal};
use super::wal_write::validate_page_one;
use super::{LOCK_OFFSET, ReadAt, WalFrame, WalSnapshot, WriteImage};
use super::{SqliteWriteBatch, WalIndex, write_with_index};
use crate::{Error, Result, StorageError};
use core::sync::atomic::{Ordering, fence};

#[cfg(unix)]
use super::unix as host;
#[cfg(windows)]
use super::windows as host;
use host::{access, database_path, open_file};

#[derive(Debug)]
struct LockedFile(File);

impl core::ops::Deref for LockedFile {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl core::ops::DerefMut for LockedFile {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

#[cfg(unix)]
impl Drop for LockedFile {
    fn drop(&mut self) {
        // A concurrent fork can keep the OFD alive until exec. Explicitly
        // release this description's locks, including on failed acquisition.
        let _ = host::unlock(&self.0, 0, 0);
    }
}

#[cfg(all(test, unix))]
#[test]
fn guard_drop_unlocks_even_while_a_duplicate_descriptor_is_alive() {
    let path = std::env::temp_dir().join(std::format!("krylite-ofd-{}", std::process::id()));
    let guard = LockedFile(
        File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap(),
    );
    let contender = File::options().read(true).write(true).open(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    let inherited = guard.try_clone().unwrap();
    host::lock(&guard, CHECKPOINT, 2, false).unwrap();
    host::lock(&guard, READ_ONE, 1, false).unwrap();
    assert_eq!(
        host::lock(&contender, CHECKPOINT, 1, true),
        Err(Error::Busy)
    );
    drop(guard);
    host::lock(&contender, CHECKPOINT, READ_ONE - CHECKPOINT + 1, true).unwrap();
    drop(inherited);
}

struct HostIndex<'a> {
    file: &'a File,
    map: IndexMap,
    bytes: usize,
}

impl WalIndex for HostIndex<'_> {
    fn prepare(&mut self, bytes: usize, grow: bool) -> Result<()> {
        if bytes > self.bytes {
            if !grow && self.file.metadata().map_err(access)?.len() < bytes as u64 {
                return Err(Error::Corrupt);
            }
            self.map = IndexMap::new(self.file, bytes)?;
            self.bytes = bytes;
        }
        Ok(())
    }
    fn load_word(&self, at: usize) -> u32 {
        self.map.word(at).load(Ordering::Acquire)
    }
    fn load_slot(&self, at: usize) -> u16 {
        self.map.slot(at).load(Ordering::Acquire)
    }
    fn store_word(&mut self, at: usize, value: u32) {
        self.map.word(at).store(value, Ordering::Release);
    }
    fn store_slot(&mut self, at: usize, value: u16) {
        self.map.slot(at).store(value, Ordering::Release);
    }
    fn barrier(&self) {
        fence(Ordering::SeqCst);
    }
}

/// Run one SQL transaction under SQLite's writer lock alongside live readers.
/// Requires an active WAL and shared index. Competing writers or checkpoints
/// return [`Error::Busy`]. Callback errors discard the batch. See
/// [`write_with_index`] for workspace, durability and recovery requirements.
pub fn write_online<T>(
    path: impl AsRef<Path>,
    frames: &mut [WalFrame],
    initial_salt: [u32; 2],
    max_dirty_pages: usize,
    operation: impl FnOnce(&mut SqliteWriteBatch<'_, FileImage<'_>, FileImage<'_>>) -> Result<T>,
) -> Result<T> {
    if max_dirty_pages == 0 {
        return Err(Error::InvalidConfig);
    }
    let path = database_path(path.as_ref())?;
    let mut main = LockedFile(open_file(&path, Open::Write).map_err(access)?);
    let shm = shared(&path, &main)?;
    let map = Published::acquire(&shm, &path, &mut main, true)?;
    main_header(&path, &mut main)?;
    let mut wal = existing(&sidecar(&path, "-wal"), Open::Write)?.ok_or(Error::Busy)?;
    let mut index = HostIndex {
        file: &shm,
        map,
        bytes: 32768,
    };
    write_with_index(
        &mut FileImage(&mut main),
        &mut FileImage(&mut wal),
        &mut index,
        frames,
        initial_salt,
        max_dirty_pages,
        operation,
    )
}

pub(super) enum Open {
    ReadMain,
    Read,
    Write,
    PrivateRead,
    PrivateWrite,
    CreateWal,
}
const PENDING: u32 = LOCK_OFFSET as u32;
const SHARED_FIRST: u32 = PENDING + 2;
const SHARED_SIZE: u32 = 510;
const WRITE: u32 = 120;
const CHECKPOINT: u32 = 121;
const READ_ONE: u32 = 124;
pub(super) const DMS: u32 = 128;

pub(super) fn storage(error: io::Error) -> StorageError {
    StorageError(error.raw_os_error().unwrap_or(1) as u32)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn existing(path: &Path, mode: Open) -> Result<Option<File>> {
    match open_file(path, mode) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(access(error)),
    }
}

fn shared(path: &Path, main: &File) -> Result<LockedFile> {
    host::lock(main, PENDING, 1, false)?;
    host::lock(main, SHARED_FIRST, SHARED_SIZE, false)?;
    host::unlock(main, PENDING, 1)?;
    existing(&sidecar(path, "-shm"), Open::Write)?
        .map(LockedFile)
        .ok_or(Error::Busy)
}

pub(super) fn main_header(path: &Path, main: &mut File) -> Result<MainHeader> {
    if let Some(journal) = existing(&sidecar(path, "-journal"), Open::Read)?
        && journal.metadata().map_err(access)?.len() != 0
    {
        return Err(Error::Unsupported);
    }
    let header = read_main_header(&mut FileImage(main))?;
    validate_page_one(&header.bytes, header.page_size, header.bytes[20])?;
    Ok(header)
}

/// Exclusive access to an existing WAL-mode database. No SQLite connection may
/// hold even a SHARED main-file lock. The guard never upgrades a read snapshot.
#[derive(Debug)]
pub struct ExclusiveGuard {
    // Drop the sidecar before releasing the main-file locks.
    wal: File,
    main: LockedFile,
}

impl ExclusiveGuard {
    /// Takes PENDING, RESERVED and the entire SHARED range atomically, opens or
    /// creates `-wal`, and truncates and syncs any stale `-shm` before lending
    /// either file. SQLite will rebuild its index on its next access.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = database_path(path.as_ref())?;
        let mut main = LockedFile(open_file(&path, Open::Write).map_err(access)?);
        host::lock(&main, PENDING, 2 + SHARED_SIZE, true)?;
        main_header(&path, &mut main)?;
        let shm = existing(&sidecar(&path, "-shm"), Open::PrivateWrite)?.map(LockedFile);
        if let Some(shm) = &shm {
            host::lock(shm, DMS, 1, true)?;
        }
        let wal = open_file(&sidecar(&path, "-wal"), Open::CreateWal).map_err(access)?;
        if let Some(shm) = shm {
            shm.set_len(0).map_err(access)?;
            shm.sync_all().map_err(access)?;
        }
        Ok(Self { wal, main })
    }

    /// Borrows `(main, wal)` for [`super::WalTransaction`], [`super::SqliteWriteBatch`],
    /// [`super::overwrite_blob`] or [`super::checkpoint_sqlite_wal`]. Each API's
    /// page, salt, sync and recovery requirements still apply. Dropping the guard
    /// neither commits nor rolls back raw writes.
    pub fn files(&mut self) -> (FileImage<'_>, FileImage<'_>) {
        (FileImage(&mut self.main), FileImage(&mut self.wal))
    }
}

/// A synchronous file adapter borrowed from [`ExclusiveGuard::files`].
pub struct FileImage<'a>(&'a mut File);

impl ReadAt for FileImage<'_> {
    fn byte_len(&self) -> IoResult<u64, StorageError> {
        self.0.metadata().map(|m| m.len()).map_err(storage)
    }

    fn read_exact_at(&mut self, offset: u64, buffer: &mut [u8]) -> IoResult<(), StorageError> {
        self.0.seek(SeekFrom::Start(offset)).map_err(storage)?;
        self.0.read_exact(buffer).map_err(storage)
    }
}

impl WriteImage for FileImage<'_> {
    fn set_len(&mut self, size: u64) -> IoResult<(), StorageError> {
        self.0.set_len(size).map_err(storage)
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> IoResult<(), StorageError> {
        self.0.seek(SeekFrom::Start(offset)).map_err(storage)?;
        self.0.write_all(bytes).map_err(storage)
    }

    fn sync(&mut self) -> IoResult<(), StorageError> {
        self.0.sync_all().map_err(storage)
    }
}

/// A pinned WAL snapshot. Drop promptly to let SQLite checkpoint and recycle
/// the WAL. Other SQLite connections can read and append while an online guard
/// is held. Long-lived guards may therefore cause the WAL to grow.
pub struct ReadGuard {
    wal: Option<File>,
    _shm: Option<LockedFile>,
    main: LockedFile,
    header: MainHeader,
    published: Option<Published>,
    wal_len: u64,
}

impl ReadGuard {
    /// On a quiescent database, takes the exclusive main range for a read-only
    /// offline scan, ignoring stale SHM. This blocks new connections. Otherwise
    /// joins a live SQLite WAL index under a SHARED main lock. An active writer,
    /// checkpoint, recovery or missing live index can return [`Error::Busy`].
    ///
    /// Online access requires a writable `-shm` for SQLite's dead-man switch
    /// protocol. An abandoned index returns `Busy` on the online path. Windows
    /// also truncates it. Unix needs a writable main descriptor for exclusive
    /// locking. No main or WAL bytes are written. A mapped-file I/O fault can
    /// terminate the process outside Rust error handling.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = database_path(path.as_ref())?;
        let mut main = LockedFile(open_file(&path, Open::ReadMain).map_err(access)?);
        let (shm, published) = match host::lock(&main, PENDING, 2 + SHARED_SIZE, true) {
            Ok(()) => (None, None),
            Err(Error::Busy) => {
                let shm = shared(&path, &main)?;
                let published = Published::pin(&shm, &path, &mut main)?;
                (Some(shm), Some(published))
            }
            Err(error) => return Err(error),
        };
        let header = main_header(&path, &mut main)?;
        // An upgrading SQLite connection may briefly drop its main SHARED lock
        // while still holding the WAL open. Never scan that WAL as offline.
        let mode = if published.is_some() {
            Open::Read
        } else {
            Open::PrivateRead
        };
        let mut wal = existing(&sidecar(&path, "-wal"), mode)?;
        let physical = match &wal {
            Some(file) => file.metadata().map_err(access)?.len(),
            None => 0,
        };
        let wal_len = match &published {
            None => physical,
            Some(index) => index.prefix(&header, wal.as_mut().map(FileImage).as_mut(), physical)?,
        };
        Ok(Self {
            wal,
            _shm: shm,
            main,
            header,
            published,
            wal_len,
        })
    }

    /// Validates and indexes the pinned snapshot with the same workspace as
    /// [`WalSnapshot::open`]. Online, the checksum chain must reach exactly the
    /// published commit. A bad prefix is an error even if an earlier commit is
    /// readable. Any bytes beyond the published boundary are invisible.
    pub fn snapshot<'a>(
        &'a mut self,
        page_scratch: &mut [u8],
        frame_index: &'a mut [WalFrame],
    ) -> Result<WalSnapshot<'a, impl ReadAt + use<'a>, impl ReadAt + use<'a>>> {
        let mut wal = PrefixReader {
            file: self.wal.as_mut(),
            len: self.wal_len,
        };
        let scan = scan_wal(&mut wal, self.header.page_size, page_scratch, frame_index)?;
        if let Some(index) = &self.published {
            index.verify(&scan)?;
        }
        if let Some(commit) = scan.commit {
            let mut page_one = self.header.bytes;
            if let Some(offset) = commit.page_one {
                wal.read_exact_at(offset, &mut page_one)?;
                validate_page_one(&page_one, self.header.page_size, self.header.bytes[20])?;
            }
            if header_page_count(&page_one)?.is_some_and(|pages| pages != commit.pages) {
                return Err(Error::Corrupt);
            }
        }
        WalSnapshot::from_scan(
            FileImage(&mut self.main),
            wal,
            &self.header,
            &scan,
            frame_index,
        )
    }
}

struct PrefixReader<'a> {
    file: Option<&'a mut File>,
    len: u64,
}

impl ReadAt for PrefixReader<'_> {
    fn byte_len(&self) -> IoResult<u64, StorageError> {
        Ok(self.len)
    }

    fn read_exact_at(&mut self, offset: u64, buffer: &mut [u8]) -> IoResult<(), StorageError> {
        if offset > self.len || buffer.len() as u64 > self.len - offset {
            return Err(StorageError(1));
        }
        FileImage(self.file.as_deref_mut().ok_or(StorageError(1))?).read_exact_at(offset, buffer)
    }
}

impl Published {
    fn acquire(shm: &File, path: &Path, main: &mut File, writer: bool) -> Result<IndexMap> {
        host::join(shm, path, main)?;
        host::lock(shm, WRITE, 1, writer)?;
        host::lock(shm, CHECKPOINT, 2, false)?; // CKPT and RECOVER
        if shm.metadata().map_err(access)?.len() < 32768 {
            return Err(Error::Busy);
        }
        IndexMap::new(shm, if writer { 32768 } else { 100 })
    }

    fn pin(shm: &File, path: &Path, main: &mut File) -> Result<Self> {
        let index = Self::parse(Self::acquire(shm, path, main, false)?.header())?;
        // CKPT freezes the base even if read-mark 1 is old or unused. A shared
        // lock on any nonzero slot prevents WAL restart. No mark is modified.
        if index.frames != 0 {
            host::lock(shm, READ_ONE, 1, false)?;
        }
        host::unlock(shm, WRITE, 1)?;
        Ok(index)
    }
}

#[allow(unsafe_code)]
mod mapping {
    use super::*;
    use core::ptr;

    pub(super) struct IndexMap {
        view: *mut u8,
        len: usize,
    }

    impl IndexMap {
        pub(super) fn new(shm: &File, len: usize) -> Result<Self> {
            if len == 0 || len > isize::MAX as usize {
                return Err(Error::Limit);
            }
            Ok(Self {
                view: host::map(shm, len)?,
                len,
            })
        }

        pub(super) fn header(&self) -> [u8; 100] {
            assert!(self.len >= 100);
            // SAFETY: DMS, WRITE, CKPT and RECOVER protect these 100 bytes.
            // Do not read the adjacent read marks or lock bytes.
            unsafe { ptr::read_volatile(self.view.cast()) }
        }
        pub(super) fn word(&self, offset: usize) -> &core::sync::atomic::AtomicU32 {
            assert!(
                offset.is_multiple_of(4)
                    && offset.checked_add(4).is_some_and(|end| end <= self.len)
            );
            // SAFETY: Both hosts map at page-aligned addresses. This
            // aligned word is in the live view and only used for 32-bit fields.
            unsafe { core::sync::atomic::AtomicU32::from_ptr(self.view.add(offset).cast()) }
        }

        pub(super) fn slot(&self, offset: usize) -> &core::sync::atomic::AtomicU16 {
            assert!(
                offset.is_multiple_of(2)
                    && offset.checked_add(2).is_some_and(|end| end <= self.len)
            );
            // SAFETY: The same bounds and alignment guarantees apply to the
            // separate 16-bit hash array, which never overlaps the page array.
            unsafe { core::sync::atomic::AtomicU16::from_ptr(self.view.add(offset).cast()) }
        }
    }

    impl Drop for IndexMap {
        fn drop(&mut self) {
            // SAFETY: This object owns the live view and unmaps it exactly once.
            unsafe { host::unmap(self.view, self.len) }
        }
    }
}
use mapping::IndexMap;
