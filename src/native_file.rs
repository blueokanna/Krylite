use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::{Region, Storage, StorageError};

/// Native Krylite storage in dedicated local directories with exclusive file locks.
///
/// Database entries must be regular files. Keep the directories and their files
/// in place while the store is open. Checkpoint publication uses same-directory
/// replacement. On Unix the adapter syncs the containing directory after publication.
pub struct FileStorage {
    checkpoint: Option<File>,
    staging: Option<File>,
    cold: PathBuf,
    log: LockedFile,
    _checkpoint_lock: LockedFile,
}

struct LockedFile(File);

impl LockedFile {
    fn open(path: &Path) -> io::Result<Self> {
        let file = writable(path)?;
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl FileStorage {
    /// Open the WAL in `hot` and the checkpoint in `cold`. Both paths may name
    /// the same directory. A conflicting owner yields `WouldBlock`.
    pub fn open(hot: &Path, cold: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(hot)?;
        std::fs::create_dir_all(cold)?;
        let hot = std::fs::canonicalize(hot)?;
        let cold = std::fs::canonicalize(cold)?;
        let log = LockedFile::open(&hot.join("database.wal"))?;
        // The checkpoint inode is replaced on publication. A stable companion
        // lock also excludes a second WAL directory targeting this cold store.
        let checkpoint_lock = LockedFile::open(&cold.join("checkpoint.lock"))?;
        sync_directory(&hot)?;
        let checkpoint = open_checkpoint(&cold)?;
        Ok(Self {
            checkpoint,
            staging: None,
            cold,
            log,
            _checkpoint_lock: checkpoint_lock,
        })
    }

    fn file(&mut self, region: Region) -> io::Result<&mut File> {
        match region {
            Region::Log => Ok(&mut self.log.0),
            Region::Checkpoint => self
                .checkpoint
                .as_mut()
                .ok_or(io::ErrorKind::NotFound.into()),
            Region::Staging => {
                if self.staging.is_none() {
                    self.staging = Some(writable(&self.cold.join("checkpoint.tmp"))?);
                }
                Ok(self.staging.as_mut().expect("staging opened"))
            }
        }
    }
}

fn check_file_entry(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular database file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn writable(path: &Path) -> io::Result<File> {
    check_file_entry(path)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn open_checkpoint(cold: &Path) -> io::Result<Option<File>> {
    let path = cold.join("checkpoint.sqr");
    check_file_entry(&path)?;
    match File::open(path) {
        Ok(file) if file.metadata()?.len() == 0 => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "published checkpoint is empty",
        )),
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) fn storage_error(error: io::Error) -> StorageError {
    StorageError(error.raw_os_error().unwrap_or(1) as u32)
}

impl Storage for FileStorage {
    fn len(&mut self, region: Region) -> Result<u64, StorageError> {
        if region == Region::Checkpoint && self.checkpoint.is_none() {
            return Ok(0);
        }
        self.file(region)
            .and_then(|file| file.metadata())
            .map(|metadata| metadata.len())
            .map_err(storage_error)
    }

    fn read_exact(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), StorageError> {
        let file = self.file(region).map_err(storage_error)?;
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(bytes))
            .map_err(storage_error)
    }

    fn write_all(&mut self, region: Region, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        let file = self.file(region).map_err(storage_error)?;
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.write_all(bytes))
            .map_err(storage_error)
    }

    fn truncate(&mut self, region: Region, len: u64) -> Result<(), StorageError> {
        self.file(region)
            .and_then(|file| file.set_len(len))
            .map_err(storage_error)
    }

    fn sync(&mut self, region: Region) -> Result<(), StorageError> {
        self.file(region)
            .and_then(|file| file.sync_all())
            .map_err(storage_error)
    }

    fn publish_checkpoint(&mut self) -> Result<(), StorageError> {
        self.staging = None;
        std::fs::rename(
            self.cold.join("checkpoint.tmp"),
            self.cold.join("checkpoint.sqr"),
        )
        .map_err(storage_error)?;
        self.checkpoint = None;
        self.checkpoint = open_checkpoint(&self.cold).map_err(storage_error)?;
        if self.checkpoint.is_none() {
            return Err(storage_error(io::ErrorKind::NotFound.into()));
        }
        sync_directory(&self.cold).map_err(storage_error)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::format;

    use super::*;

    #[test]
    fn closing_storage_releases_locks_with_duplicate_descriptors() -> io::Result<()> {
        let base = std::env::var_os("KRYLITE_TEST_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let root = base.join(format!("krylite-lock-release-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let hot = root.join("wal");
        let cold = root.join("checkpoint");
        let storage = FileStorage::open(&hot, &cold)?;
        let descriptors = (
            storage.log.0.try_clone()?,
            storage._checkpoint_lock.0.try_clone()?,
        );

        assert!(
            matches!(FileStorage::open(&hot, &cold), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        drop(storage);
        let reopened = FileStorage::open(&hot, &cold);

        drop(descriptors);
        drop(reopened?);
        std::fs::remove_dir_all(root)
    }
}
