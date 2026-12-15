use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use krylite::{Region, Storage, StorageError};

pub struct FileStorage {
    log: File,
    checkpoint: Option<File>,
    staging: Option<File>,
    cold: PathBuf,
    _checkpoint_lock: File,
}

impl FileStorage {
    pub fn open(hot: &Path, cold: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(hot)?;
        std::fs::create_dir_all(cold)?;
        let log = writable(&hot.join("database.wal"))?;
        log.try_lock()?;
        // The checkpoint inode is replaced on publication. A stable companion
        // lock also excludes a second WAL directory targeting this cold store.
        let checkpoint_lock = writable(&cold.join("checkpoint.lock"))?;
        checkpoint_lock.try_lock()?;
        sync_directory(hot)?;
        let checkpoint = open_checkpoint(cold)?;
        Ok(Self {
            log,
            checkpoint,
            staging: None,
            cold: cold.to_owned(),
            _checkpoint_lock: checkpoint_lock,
        })
    }

    fn file(&mut self, region: Region) -> io::Result<&mut File> {
        match region {
            Region::Log => Ok(&mut self.log),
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

fn writable(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn open_checkpoint(cold: &Path) -> io::Result<Option<File>> {
    match File::open(cold.join("checkpoint.sqr")) {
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

fn storage_error(error: io::Error) -> StorageError {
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
