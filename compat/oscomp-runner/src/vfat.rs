//! FAT volumes backed by a bounded block device region.

use alloc::{string::String, sync::Arc, vec::Vec};
use axerrno::{AxError, AxResult, LinuxError};
use axstd::sync::Mutex;
use fatfs::{IoBase, IoError, Read, Seek, SeekFrom, Write};

use crate::drivers::blockdev::DiskRegion;

#[derive(Debug)]
enum DiskError {
    Device(AxError),
    EndOfVolume,
}

impl IoError for DiskError {
    fn is_interrupted(&self) -> bool {
        false
    }

    fn new_unexpected_eof_error() -> Self {
        Self::EndOfVolume
    }

    fn new_write_zero_error() -> Self {
        Self::Device(AxError::ReadOnlyFilesystem)
    }
}

struct Storage {
    device: Arc<DiskRegion>,
    position: u64,
    length: u64,
    writable: bool,
    needs_flush: bool,
}

impl IoBase for Storage {
    type Error = DiskError;
}

impl Read for Storage {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let count = self
            .length
            .saturating_sub(self.position)
            .min(buf.len() as u64) as usize;
        let n = self
            .device
            .read_at(self.position, &mut buf[..count])
            .map_err(DiskError::Device)?;
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for Storage {
    fn seek(&mut self, from: SeekFrom) -> Result<u64, Self::Error> {
        let size = self.length;
        let position = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => size.checked_add_signed(delta),
        };
        self.position = position
            .filter(|&pos| pos <= size)
            .ok_or(DiskError::EndOfVolume)?;
        Ok(self.position)
    }
}

impl Write for Storage {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        if !self.writable {
            return Err(DiskError::Device(AxError::ReadOnlyFilesystem));
        }
        if self.position > self.length || buf.len() as u64 > self.length - self.position {
            return Err(DiskError::Device(LinuxError::ENOSPC.into()));
        }
        self.needs_flush |= !buf.is_empty();
        let count = self
            .device
            .write_fat_at(self.position, buf)
            .map_err(DiskError::Device)?;
        self.position += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        if self.needs_flush {
            self.device.flush_fat().map_err(DiskError::Device)?;
            self.needs_flush = false;
        }
        Ok(())
    }
}

fn as_fs_error(error: fatfs::Error<DiskError>) -> AxError {
    match error {
        fatfs::Error::Io(DiskError::Device(error)) => error,
        fatfs::Error::NotFound => AxError::NotFound,
        fatfs::Error::AlreadyExists => AxError::AlreadyExists,
        fatfs::Error::DirectoryIsNotEmpty => AxError::DirectoryNotEmpty,
        fatfs::Error::NotEnoughSpace => LinuxError::ENOSPC.into(),
        fatfs::Error::InvalidInput | fatfs::Error::UnsupportedFileNameCharacter => {
            AxError::InvalidInput
        }
        fatfs::Error::InvalidFileNameLength => LinuxError::ENAMETOOLONG.into(),
        _ => AxError::Io,
    }
}

fn pad_file(file: &mut impl Write<Error = fatfs::Error<DiskError>>, mut bytes: u64) -> AxResult {
    let zeroes = [0; 512];
    while bytes != 0 {
        let step = bytes.min(zeroes.len() as u64) as usize;
        file.write_all(&zeroes[..step]).map_err(as_fs_error)?;
        bytes -= step as u64;
    }
    Ok(())
}

struct MountClaim(Arc<DiskRegion>);

impl Drop for MountClaim {
    fn drop(&mut self) {
        self.0.release_fat_mount();
    }
}

/// The FAT library uses a shared disk cursor and interior mutability. All
/// operations on a volume run under one lock, including borrowed file handles.
pub struct Volume {
    fs: Mutex<fatfs::FileSystem<Storage>>,
    writable: bool,
    // Keep the claim until the filesystem and its buffered metadata have been dropped.
    claim: MountClaim,
}

impl Volume {
    pub fn mount(device: Arc<DiskRegion>, writable: bool) -> AxResult<Self> {
        device.claim_fat_mount(writable)?;
        let claim = MountClaim(device.clone());
        let mut boot = [0; 512];
        if device.read_at(0, &mut boot)? != boot.len() {
            return Err(AxError::InvalidInput);
        }
        let bytes_per_sector = u64::from(u16::from_le_bytes([boot[11], boot[12]]));
        let total16 = u64::from(u16::from_le_bytes([boot[19], boot[20]]));
        let sectors = if total16 == 0 {
            u64::from(u32::from_le_bytes(boot[32..36].try_into().unwrap()))
        } else {
            total16
        };
        let length = bytes_per_sector * sectors;
        if bytes_per_sector == 0 || sectors == 0 || length > device.size_bytes() {
            return Err(AxError::InvalidInput);
        }

        let storage = Storage {
            device,
            position: 0,
            length,
            writable,
            needs_flush: false,
        };
        let fs =
            fatfs::FileSystem::new(storage, fatfs::FsOptions::new()).map_err(|err| match err {
                fatfs::Error::Io(DiskError::Device(error)) => error,
                _ => AxError::InvalidInput,
            })?;
        Ok(Self {
            fs: Mutex::new(fs),
            writable,
            claim,
        })
    }

    pub fn source(&self) -> &'static str {
        self.claim.0.path()
    }

    pub fn stats(&self) -> AxResult<crate::memfs::FsStats> {
        let stats = self.fs.lock().stats().map_err(as_fs_error)?;
        Ok(crate::memfs::FsStats {
            magic: 0x4d44, // MSDOS_SUPER_MAGIC
            block_size: stats.cluster_size().into(),
            blocks: stats.total_clusters().into(),
            free: stats.free_clusters().into(),
            available: stats.free_clusters().into(),
            readonly: !self.writable,
            ..Default::default()
        })
    }

    pub fn writable(&self) -> bool {
        self.writable
    }

    pub fn sync(&self) -> AxResult {
        if self.writable {
            self.fs.lock().sync().map_err(as_fs_error)?;
        }
        Ok(())
    }

    pub fn prepare_unmount(&self) -> AxResult {
        if self.writable {
            self.fs.lock().prepare_unmount().map_err(as_fs_error)?;
        }
        Ok(())
    }

    pub fn create_file(&self, path: &str, exclusive: bool) -> AxResult {
        let fs = self.fs.lock();
        let root = fs.root_dir();
        if exclusive {
            match root.open_file(path) {
                Ok(_) => return Err(AxError::AlreadyExists),
                Err(fatfs::Error::NotFound) => {}
                Err(error) => return Err(as_fs_error(error)),
            }
        }
        root.create_file(path)
            .map_err(as_fs_error)?
            .flush()
            .map_err(as_fs_error)
    }

    pub fn create_dir(&self, path: &str) -> AxResult {
        let fs = self.fs.lock();
        fs.root_dir().create_dir(path).map_err(as_fs_error)?;
        fs.sync().map_err(as_fs_error)
    }

    pub fn read_at(&self, path: &str, offset: u64, count: usize) -> AxResult<Vec<u8>> {
        let fs = self.fs.lock();
        let mut file = fs.root_dir().open_file(path).map_err(as_fs_error)?;
        let size = file.seek(SeekFrom::End(0)).map_err(as_fs_error)?;
        let count = size.saturating_sub(offset).min(count as u64) as usize;
        let mut bytes = Vec::new();
        if count != 0 {
            bytes
                .try_reserve_exact(count)
                .map_err(|_| AxError::NoMemory)?;
            bytes.resize(count, 0);
            file.seek(SeekFrom::Start(offset)).map_err(as_fs_error)?;
            file.read_exact(&mut bytes).map_err(as_fs_error)?;
        }
        Ok(bytes)
    }

    pub fn write_at(&self, path: &str, offset: Option<u64>, data: &[u8]) -> AxResult<(usize, u64)> {
        let fs = self.fs.lock();
        let mut file = fs.root_dir().open_file(path).map_err(as_fs_error)?;
        let size = file.seek(SeekFrom::End(0)).map_err(as_fs_error)?;
        let offset = offset.unwrap_or(size);
        if data.is_empty() {
            return Ok((0, offset));
        }
        if offset > u32::MAX as u64 || (data.len() as u64) > u32::MAX as u64 - offset {
            return Err(LinuxError::EFBIG.into());
        }
        if offset > size {
            pad_file(&mut file, offset - size)?;
        } else if offset < size {
            file.seek(SeekFrom::Start(offset)).map_err(as_fs_error)?;
        }

        let mut done = 0;
        while done < data.len() {
            match file.write(&data[done..]) {
                Ok(0) if done == 0 => return Err(AxError::Io),
                Ok(0) => break,
                Ok(count) => done += count,
                Err(error) if done == 0 => return Err(as_fs_error(error)),
                Err(_) => break,
            }
        }
        file.flush().map_err(as_fs_error)?;
        Ok((done, offset + done as u64))
    }

    pub fn truncate(&self, path: &str, len: u64, check_growth: impl FnOnce(u64) -> AxResult) -> AxResult {
        let fs = self.fs.lock();
        let mut file = fs.root_dir().open_file(path).map_err(as_fs_error)?;
        let size = file.seek(SeekFrom::End(0)).map_err(as_fs_error)?;
        check_growth(size)?;
        if len > u32::MAX as u64 { return Err(LinuxError::EFBIG.into()); }
        if len > size {
            pad_file(&mut file, len - size)?;
        } else if len < size {
            file.seek(SeekFrom::Start(len)).map_err(as_fs_error)?;
            file.truncate().map_err(as_fs_error)?;
        }
        file.flush().map_err(as_fs_error)
    }

    pub fn metadata(&self, path: &str) -> Option<(bool, u64)> {
        let fs = self.fs.lock();
        let root = fs.root_dir();
        if path.is_empty() || root.open_dir(path).is_ok() {
            return Some((true, 512));
        }
        let mut file = root.open_file(path).ok()?;
        let size = file.seek(SeekFrom::End(0)).ok()?;
        Some((false, size))
    }

    pub fn read_all(&self, path: &str) -> Option<Vec<u8>> {
        let fs = self.fs.lock();
        let mut file = fs.root_dir().open_file(path).ok()?;
        let size = usize::try_from(file.seek(SeekFrom::End(0)).ok()?).ok()?;
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).ok()?;
        bytes.resize(size, 0);
        file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }

    pub fn list_dir(&self, path: &str) -> Option<Vec<(String, bool)>> {
        let fs = self.fs.lock();
        let root = fs.root_dir();
        let dir = if path.is_empty() {
            root
        } else {
            root.open_dir(path).ok()?
        };
        let mut children = Vec::new();
        for entry in dir.iter() {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if !matches!(name.as_str(), "." | "..") {
                children.push((name, entry.is_dir()));
            }
        }
        Some(children)
    }
}
