//! Nonblocking coordination with the stock SQLite `win32` VFS on local Windows disks.
//!
//! Enable `windows-wal` and pass the path of the main database to either guard.
//! [`ReadGuard::open`] pins the state consumed by [`ReadGuard::snapshot`].
//! [`write_online`] appends one SQL transaction to a live SQLite WAL index.
//! [`ExclusiveGuard::files`] lends the pair to Krylite's offline writers.
//! A lock or sharing conflict returns [`Error::Busy`].
//! Drop the guard before retrying with a different access mode. No busy handler
//! runs here. Windows releases outstanding byte locks on handle close or process
//! exit, which can take a short time after a crash.
//!
//! Use an existing WAL-mode database in a trusted directory, with one stable
//! pathname and the ordinary `-wal`, `-shm` and `-journal` suffixes. All peers
//! must use SQLite's default locking bytes and honor the [WAL protocol]. Network
//! drives, links, alternate names or streams, 8.3 suffixes, immutable/nolock
//! opens, custom VFSes, and concurrent file replacement are unsupported. A
//! nonempty rollback journal requires separate SQLite recovery or inspection.
//!
//! After interruption, keep the main file and WAL together. A live index defines
//! the published prefix. With exclusive access the offline scanner instead uses
//! the last checksummed commit, as during SQLite recovery. This can include a
//! commit whose caller never saw success. Reconcile indeterminate commits before
//! retrying. Preserve the WAL through a failed checkpoint and retry under
//! exclusion. Leave malformed files for recovery. `sync` uses `File::sync_all`.
//! Directory durability, atomic truncation and protection against torn sectors
//! depend on the filesystem and storage device. The guards add no crash journal.
//!
//! [WAL protocol]: https://www.sqlite.org/walformat.html

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{self, Component, Path, PathBuf, Prefix};

use super::online::{DMS, Open, main_header, storage};
pub use super::online::{ExclusiveGuard, FileImage, ReadGuard, write_online};
use crate::{Error, Result};

pub(super) use win::{lock, map, unlock, unmap};
const SHARE_READ_WRITE: u32 = 3;

pub(super) fn access(error: io::Error) -> Error {
    match error.raw_os_error() {
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_USER_MAPPED_FILE
        Some(32 | 33 | 1224) => Error::Busy,
        _ if error.kind() == io::ErrorKind::Unsupported => Error::Unsupported,
        _ => Error::Storage(storage(error)),
    }
}

pub(super) fn database_path(path: &Path) -> Result<PathBuf> {
    // Resolve the working directory once for the whole file set.
    let path = path::absolute(path).map_err(access)?;
    if !matches!(path.components().next(), Some(Component::Prefix(p))
        if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || path.file_name().is_none_or(|name| {
            let bytes = name.as_encoded_bytes();
            bytes.contains(&b':') || matches!(bytes.last(), Some(b' ' | b'.'))
        })
    {
        return Err(Error::Unsupported);
    }
    Ok(path)
}

pub(super) fn open_file(path: &Path, mode: Open) -> io::Result<File> {
    let write = matches!(mode, Open::Write | Open::PrivateWrite | Open::CreateWal);
    let share = match mode {
        Open::PrivateRead | Open::PrivateWrite | Open::CreateWal => 0,
        _ => SHARE_READ_WRITE,
    };
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const REPARSE_POINT: u32 = 0x400;
    // In particular, never follow a sidecar symlink and truncate its target.
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .share_mode(share)
        .custom_flags(OPEN_REPARSE_POINT)
        .create(matches!(mode, Open::CreateWal))
        .open(path)?;
    if file.metadata()?.file_attributes() & REPARSE_POINT != 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(file)
}

pub(super) fn join(shm: &File, path: &Path, main: &mut File) -> Result<()> {
    // A blind shared DMS lock could cause SQLite to trust a pre-crash index.
    match win::lock(shm, DMS, 1, true) {
        Ok(()) => {
            // Only a WAL database owns this sidecar. A rollback-mode reader
            // can also hold a SHARED main lock while an unrelated -shm exists.
            main_header(path, main)?;
            shm.set_len(0).map_err(access)?;
            return Err(Error::Busy);
        }
        Err(Error::Busy) => win::lock(shm, DMS, 1, false)?,
        Err(error) => return Err(error),
    }
    Ok(())
}

// The standard library's file locks cover the whole file. SQLite needs exact
// byte ranges, and Windows guarantees coherence between mapped views of a local
// file, but not between a mapped view and ReadFile. Keep both FFI uses here.
#[allow(unsafe_code)]
mod win {
    use core::ffi::c_void;
    use core::ptr;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

    use super::{Result, access};

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: RawHandle,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LockFileEx(
            file: RawHandle,
            flags: u32,
            reserved: u32,
            low: u32,
            high: u32,
            ov: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            file: RawHandle,
            reserved: u32,
            low: u32,
            high: u32,
            ov: *mut Overlapped,
        ) -> i32;
        fn CreateFileMappingW(
            file: RawHandle,
            attributes: *const c_void,
            protect: u32,
            high: u32,
            low: u32,
            name: *const u16,
        ) -> RawHandle;
        fn MapViewOfFile(
            mapping: RawHandle,
            access: u32,
            high: u32,
            low: u32,
            size: usize,
        ) -> *mut c_void;
        fn UnmapViewOfFile(base: *const c_void) -> i32;
    }

    pub(in crate::sqlite) fn lock(
        file: &File,
        start: u32,
        len: u32,
        exclusive: bool,
    ) -> Result<()> {
        const FAIL_IMMEDIATELY: u32 = 1;
        const EXCLUSIVE: u32 = 2;
        let flags = FAIL_IMMEDIATELY | if exclusive { EXCLUSIVE } else { 0 };
        range(file, start, len, Some(flags))
    }

    pub(in crate::sqlite) fn unlock(file: &File, start: u32, len: u32) -> Result<()> {
        range(file, start, len, None)
    }

    fn range(file: &File, start: u32, len: u32, flags: Option<u32>) -> Result<()> {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: start,
            offset_high: 0,
            event: ptr::null_mut(),
        };
        let h = file.as_raw_handle();
        // SAFETY: All handles are live synchronous OpenOptions handles. The
        // OVERLAPPED offset union uses its two DWORDs on both Win32 and Win64.
        // No operation can retain the stack pointer after this call.
        let ok = unsafe {
            match flags {
                Some(flags) => LockFileEx(h, flags, 0, len, 0, &mut ov),
                None => UnlockFileEx(h, 0, len, 0, &mut ov),
            }
        };
        if ok == 0 {
            Err(access(io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }

    pub(in crate::sqlite) fn map(shm: &File, len: usize) -> Result<*mut u8> {
        const PAGE_READWRITE: u32 = 4;
        const FILE_MAP_WRITE: u32 = 2;
        // SAFETY: An unnamed local file mapping. The requested extent is
        // also the maximum size, allowing growth under the WAL write lock.
        let mapping = unsafe {
            CreateFileMappingW(
                shm.as_raw_handle(),
                ptr::null(),
                PAGE_READWRITE,
                ((len as u64) >> 32) as u32,
                len as u32,
                ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(access(io::Error::last_os_error()));
        }
        // SAFETY: The successful call transfers a new handle. The view
        // holds its own reference until UnmapViewOfFile.
        let mapping = unsafe { OwnedHandle::from_raw_handle(mapping) };
        let view = unsafe { MapViewOfFile(mapping.as_raw_handle(), FILE_MAP_WRITE, 0, 0, len) };
        if view.is_null() {
            return Err(access(io::Error::last_os_error()));
        }
        Ok(view.cast())
    }

    pub(in crate::sqlite) unsafe fn unmap(view: *mut u8, _len: usize) {
        // SAFETY: The caller owns this MapViewOfFile view.
        unsafe { UnmapViewOfFile(view.cast()) };
    }
}
