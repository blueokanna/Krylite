use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageError(pub u32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Region {
    Log,
    Checkpoint,
    Staging,
}

/// Exclusive access to a durable append log and an atomically replaceable checkpoint.
///
/// A successful `sync` makes preceding writes and length changes durable in that
/// region. A later append must preserve the already synced log prefix, including
/// during power loss. `publish_checkpoint` atomically replaces the checkpoint with the synced
/// staging region, and makes the replacement durable before returning success.
/// After interruption the checkpoint must be either the previous image or the
/// complete new image. Staging need not survive publication. An absent region has
/// length zero. Region handles, locking, and hardware erase policy belong to the adapter.
pub trait Storage {
    fn len(&mut self, region: Region) -> core::result::Result<u64, StorageError>;
    fn read_exact(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &mut [u8],
    ) -> core::result::Result<(), StorageError>;
    fn write_all(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &[u8],
    ) -> core::result::Result<(), StorageError>;
    fn truncate(&mut self, region: Region, len: u64) -> core::result::Result<(), StorageError>;
    fn sync(&mut self, region: Region) -> core::result::Result<(), StorageError>;
    fn publish_checkpoint(&mut self) -> core::result::Result<(), StorageError>;
}

/// Volatile storage for tests and databases whose lifetime is bounded by RAM.
#[derive(Clone, Default)]
pub struct MemoryStorage {
    log: Vec<u8>,
    checkpoint: Vec<u8>,
    staging: Vec<u8>,
}

impl MemoryStorage {
    fn region(&mut self, region: Region) -> &mut Vec<u8> {
        match region {
            Region::Log => &mut self.log,
            Region::Checkpoint => &mut self.checkpoint,
            Region::Staging => &mut self.staging,
        }
    }

    fn resize(region: &mut Vec<u8>, len: usize) -> core::result::Result<(), StorageError> {
        region
            .try_reserve(len.saturating_sub(region.len()))
            .map_err(|_| StorageError(1))?;
        region.resize(len, 0);
        Ok(())
    }
}

impl Storage for MemoryStorage {
    fn len(&mut self, region: Region) -> core::result::Result<u64, StorageError> {
        Ok(self.region(region).len() as u64)
    }

    fn read_exact(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &mut [u8],
    ) -> core::result::Result<(), StorageError> {
        let start = usize::try_from(offset).map_err(|_| StorageError(1))?;
        let end = start.checked_add(bytes.len()).ok_or(StorageError(1))?;
        bytes.copy_from_slice(self.region(region).get(start..end).ok_or(StorageError(1))?);
        Ok(())
    }

    fn write_all(
        &mut self,
        region: Region,
        offset: u64,
        bytes: &[u8],
    ) -> core::result::Result<(), StorageError> {
        let start = usize::try_from(offset).map_err(|_| StorageError(1))?;
        let end = start.checked_add(bytes.len()).ok_or(StorageError(1))?;
        let region = self.region(region);
        if end > region.len() {
            Self::resize(region, end)?;
        }
        region[start..end].copy_from_slice(bytes);
        Ok(())
    }

    fn truncate(&mut self, region: Region, len: u64) -> core::result::Result<(), StorageError> {
        let len = usize::try_from(len).map_err(|_| StorageError(1))?;
        Self::resize(self.region(region), len)
    }

    fn sync(&mut self, _region: Region) -> core::result::Result<(), StorageError> {
        Ok(())
    }

    fn publish_checkpoint(&mut self) -> core::result::Result<(), StorageError> {
        self.checkpoint = core::mem::take(&mut self.staging);
        Ok(())
    }
}
