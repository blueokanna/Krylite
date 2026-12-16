//! Nonblocking coordination with SQLite's stock `unix` VFS on Linux and macOS.
//!
//! Enable `unix-wal` and pass the main database path to [`ReadGuard::open`],
//! [`write_online`] or [`ExclusiveGuard::open`]. Use a local filesystem with
//! coherent shared mappings and interoperable `fcntl` open-file-description
//! locks. Unsupported lock operations fail closed. Main and SHM files must be
//! writable, including for snapshot acquisition.
//!
//! Run SQLite in a **separate process** for the entire lifetime of its opens.
//! Closing any descriptor for an inode drops that process's traditional POSIX
//! locks on it, even if the descriptor never took a lock. Krylite uses only OFD
//! locks, so its own guards can coexist and close independently. Do not use or
//! retain inherited guards across `fork`.
//!
//! Use one stable path in a trusted directory, SQLite's usual `-wal`, `-shm`
//! and `-journal` names, and the default locking bytes. Network filesystems,
//! links, aliases, concurrent replacement, custom VFSes and lock bypasses are
//! unsupported. Keep the main and WAL together after interruption. Reconcile
//! indeterminate commits before retrying. Online access uses the published
//! prefix. Offline access uses the last checksummed commit. File sync cannot
//! guarantee directory durability or protect against torn sectors. A mapped
//! I/O failure can raise SIGBUS.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{self, Path, PathBuf};

use super::online::{DMS, Open, main_header, storage};
pub use super::online::{ExclusiveGuard, FileImage, ReadGuard, write_online};
use crate::{Error, Result};

pub(super) use posix::{lock, map, unlock, unmap};

pub(super) fn access(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::Unsupported || error.raw_os_error() == Some(abi::ELOOP) {
        Error::Unsupported
    } else {
        Error::Storage(storage(error))
    }
}

pub(super) fn database_path(path: &Path) -> Result<PathBuf> {
    // Only use the flock layout, off_t width and open flags verified below.
    if !cfg!(all(
        target_pointer_width = "64",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )) || path.file_name().is_none()
    {
        return Err(Error::Unsupported);
    }
    path::absolute(path).map_err(access)
}

pub(super) fn open_file(path: &Path, mode: Open) -> io::Result<File> {
    // A POSIX write lock requires a writable descriptor even for offline reads.
    let file = OpenOptions::new()
        .read(true)
        .write(!matches!(mode, Open::Read | Open::PrivateRead))
        .create(matches!(mode, Open::CreateWal))
        .mode(0o600)
        .custom_flags(abi::O_NOFOLLOW | abi::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    let named = fs::symlink_metadata(path).map_err(|error| {
        // Losing the name after open must not look like an absent sidecar.
        if error.kind() == io::ErrorKind::NotFound {
            io::ErrorKind::Unsupported.into()
        } else {
            error
        }
    })?;
    if !meta.is_file()
        || meta.nlink() != 1
        || (meta.dev(), meta.ino()) != (named.dev(), named.ino())
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(file)
}

pub(super) fn join(shm: &File, path: &Path, main: &mut File) -> Result<()> {
    // As in SQLite's unix VFS, distinguish a shared mapper from an exclusive
    // initializer *before* joining. A failed exclusive probe cannot do this.
    match posix::conflict(shm, DMS, 1)? {
        abi::F_RDLCK => lock(shm, DMS, 1, false),
        abi::F_UNLCK => {
            main_header(path, main)?;
            // Leave first-opener truncation and recovery to SQLite.
            Err(Error::Busy)
        }
        _ => Err(Error::Busy),
    }
}

#[cfg(target_os = "linux")]
mod abi {
    pub const O_NOFOLLOW: i32 = if cfg!(target_arch = "aarch64") {
        0x8000
    } else {
        0x20000
    };
    pub const O_NONBLOCK: i32 = 0x800;
    pub const ELOOP: i32 = 40;
    pub const F_GETLK: i32 = 5;
    pub const F_OFD_SETLK: i32 = 37;
    pub const F_RDLCK: i16 = 0;
    pub const F_WRLCK: i16 = 1;
    pub const F_UNLCK: i16 = 2;

    #[repr(C)]
    pub struct Flock {
        pub kind: i16,
        pub whence: i16,
        pub start: i64,
        pub len: i64,
        pub pid: i32,
    }
}

#[cfg(target_os = "macos")]
mod abi {
    pub const O_NOFOLLOW: i32 = 0x100;
    pub const O_NONBLOCK: i32 = 4;
    pub const ELOOP: i32 = 62;
    pub const F_GETLK: i32 = 7;
    pub const F_OFD_SETLK: i32 = 90;
    pub const F_RDLCK: i16 = 1;
    pub const F_WRLCK: i16 = 3;
    pub const F_UNLCK: i16 = 2;

    #[repr(C)]
    pub struct Flock {
        pub start: i64,
        pub len: i64,
        pub pid: i32,
        pub kind: i16,
        pub whence: i16,
    }
}

#[allow(unsafe_code)]
mod posix {
    use super::abi::*;
    use super::*;
    use core::ffi::c_void;
    use core::ptr;
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn fcntl(fd: i32, command: i32, ...) -> i32;
        fn getpagesize() -> i32;
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    fn range(file: &File, command: i32, start: u32, len: u32, kind: i16) -> Result<i16> {
        let mut request = Flock {
            kind,
            whence: 0,
            start: start.into(),
            len: len.into(),
            pid: 0,
        };
        // SAFETY: Both commands take a pointer to a writable native flock,
        // valid for the duration of the call. OFD requests require pid zero.
        if unsafe { fcntl(file.as_raw_fd(), command, &raw mut request) } < 0 {
            let error = io::Error::last_os_error();
            return Err(match error.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::PermissionDenied => Error::Busy,
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported => Error::Unsupported,
                _ => access(error),
            });
        }
        Ok(request.kind)
    }

    pub(super) fn conflict(file: &File, start: u32, len: u32) -> Result<i16> {
        range(file, F_GETLK, start, len, F_WRLCK)
    }

    pub(in crate::sqlite) fn lock(
        file: &File,
        start: u32,
        len: u32,
        exclusive: bool,
    ) -> Result<()> {
        let kind = if exclusive { F_WRLCK } else { F_RDLCK };
        range(file, F_OFD_SETLK, start, len, kind)?;
        // SQLite uses traditional POSIX locks. Require that its F_GETLK can
        // actually see this OFD lock before relying on mutual exclusion.
        if conflict(file, start, len)? != kind {
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    pub(in crate::sqlite) fn unlock(file: &File, start: u32, len: u32) -> Result<()> {
        range(file, F_OFD_SETLK, start, len, F_UNLCK).map(|_| ())
    }

    pub(in crate::sqlite) fn map(shm: &File, len: usize) -> Result<*mut u8> {
        const PROT_READ_WRITE: i32 = 3;
        const MAP_SHARED: i32 = 1;
        let current = shm.metadata().map_err(access)?.len();
        if current < len as u64 {
            // Only the writer requests growth, before committing. Match SQLite's
            // allocation granularity even on systems with 64 KiB pages. Touch
            // each new 4 KiB chunk now so ENOSPC can be reported before mmap.
            // SAFETY: getpagesize takes no arguments and returns the host page size.
            let page = unsafe { getpagesize() } as u64;
            if !page.is_power_of_two() {
                return Err(Error::Unsupported);
            }
            let extent = (len as u64).next_multiple_of(page.max(4096));
            for chunk in current / 4096..extent / 4096 {
                shm.write_all_at(&[0], (chunk + 1) * 4096 - 1)
                    .map_err(access)?;
            }
        }
        // SAFETY: The file covers len bytes at offset zero. The owning guard
        // holds the main, DMS and WAL locks until after the last view is gone.
        let view = unsafe {
            mmap(
                ptr::null_mut(),
                len,
                PROT_READ_WRITE,
                MAP_SHARED,
                shm.as_raw_fd(),
                0,
            )
        };
        if view as isize == -1 {
            return Err(access(io::Error::last_os_error()));
        }
        if view.is_null() {
            // SAFETY: A successful mapping at address zero cannot back Rust references.
            unsafe { munmap(view, len) };
            return Err(Error::Unsupported);
        }
        Ok(view.cast())
    }

    pub(in crate::sqlite) unsafe fn unmap(view: *mut u8, len: usize) {
        // SAFETY: The caller owns the whole mapping returned by mmap.
        unsafe { munmap(view.cast(), len) };
    }
}
